use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use lance_namespace::error::NamespaceError;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::embedding::EmbedError;
use crate::schema::{SchemaError, SeriesRecord};

use super::*;

/// Computes an IVF partition count scaled to `sqrt(row_count)` within `[min_partitions, max_partitions]`.
pub fn compute_ivf_partitions(
    row_count: usize,
    min_partitions: usize,
    max_partitions: usize,
) -> usize {
    let min_p = min_partitions.max(1);
    let max_p = max_partitions.max(min_p);
    let sqrt_n = (row_count as f64).sqrt().round() as usize;
    sqrt_n.clamp(min_p, max_p)
}

/// Returns true once the frame table crosses `25,000` rows, where IVF_PQ beats IVF_FLAT.
pub fn should_use_ivf_pq(row_count: usize) -> bool {
    row_count >= IVF_PQ_MIN_ROWS
}

/// Computes `nprobes` for vector KNN queries based on indexed frame count.
pub fn compute_ivf_nprobes(row_count: usize) -> usize {
    if row_count > 50_000 {
        32
    } else if row_count > 10_000 {
        24
    } else {
        20
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("schema error: {0}")]
    Schema(#[from] SchemaError),
    #[error("lance error: {0}")]
    Lance(#[from] lance::Error),
    #[error("arrow error: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("embedding error: {0}")]
    Embed(#[from] EmbedError),
    #[error("invalid parameter: {0}")]
    InvalidInput(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("operation cancelled: {0}")]
    Cancelled(String),
    #[error("namespace error: {0}")]
    Namespace(String),
}

pub type ProgressCallback = Arc<dyn Fn(&str, usize, usize) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageRoot {
    Local(PathBuf),
    Remote(String),
}

impl StorageRoot {
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }

    pub fn local_path(&self) -> Option<&Path> {
        match self {
            Self::Local(p) => Some(p.as_path()),
            Self::Remote(_) => None,
        }
    }

    pub fn display_uri(&self) -> String {
        match self {
            Self::Local(p) => p.to_string_lossy().to_string(),
            Self::Remote(u) => u.clone(),
        }
    }

    pub fn series_uri(&self) -> String {
        self.table_uri(SERIES_TABLE)
    }

    pub fn frames_uri(&self) -> String {
        self.table_uri(FRAMES_TABLE)
    }

    fn table_uri(&self, table: &str) -> String {
        match self {
            Self::Local(p) => p.join("lance").join(table).to_string_lossy().to_string(),
            Self::Remote(base) => format!("{}/lance/{table}", base.trim_end_matches('/')),
        }
    }
}

/// Validates a tenant slug (`^[a-z0-9]([a-z0-9-]*[a-z0-9])?$`, 1..=63 chars) and returns
/// its normalized database identifier (`tenant_<slug_with_underscores>`).
pub fn normalize_tenant_database(tenant_slug: &str) -> Result<String, StoreError> {
    let trimmed = tenant_slug.trim();
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return Err(StoreError::InvalidInput(format!(
            "invalid tenant_slug {tenant_slug:?}: length must be 1..=63 characters"
        )));
    }
    let valid_edge = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let valid_inner = |b: u8| valid_edge(b) || b == b'-';
    if !valid_edge(bytes[0])
        || !valid_edge(bytes[bytes.len() - 1])
        || !bytes.iter().all(|&b| valid_inner(b))
    {
        return Err(StoreError::InvalidInput(format!(
            "invalid tenant_slug {tenant_slug:?}: expected lowercase alphanumeric with optional inner hyphens"
        )));
    }
    Ok(format!("tenant_{}", trimmed.replace('-', "_")))
}

/// Builds object-store configuration options and resolves the target storage scheme
/// (`s3` by default when `endpoint` is provided, otherwise `gs` unless `scheme_override` is set).
pub fn build_storage_options(
    endpoint: Option<&str>,
    region: Option<&str>,
    access_key: Option<&str>,
    secret_key: Option<&str>,
    scheme_override: Option<&str>,
) -> (String, HashMap<String, String>) {
    let mut storage_options = HashMap::new();
    if let Some(ep) = endpoint.map(str::trim).filter(|s| !s.is_empty()) {
        storage_options.insert("aws_endpoint".to_string(), ep.to_string());
        if ep.starts_with("http://") {
            storage_options.insert("aws_allow_http".to_string(), "true".to_string());
        }
        storage_options.insert(
            "aws_virtual_hosted_style_request".to_string(),
            "false".to_string(),
        );
    }
    if let Some(r) = region.map(str::trim).filter(|s| !s.is_empty()) {
        storage_options.insert("aws_region".to_string(), r.to_string());
    }
    if let Some(ak) = access_key.map(str::trim).filter(|s| !s.is_empty()) {
        storage_options.insert("aws_access_key_id".to_string(), ak.to_string());
    }
    if let Some(sk) = secret_key.map(str::trim).filter(|s| !s.is_empty()) {
        storage_options.insert("aws_secret_access_key".to_string(), sk.to_string());
    }

    let default_scheme = if storage_options.contains_key("aws_endpoint") {
        "s3"
    } else {
        "gs"
    };
    let scheme = scheme_override
        .map(|s| s.trim().trim_end_matches("://").to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_scheme.to_string());

    (scheme, storage_options)
}

/// Reads `STORAGE_ENDPOINT`, `STORAGE_REGION`, `STORAGE_ACCESS_KEY_ID`,
/// `STORAGE_SECRET_ACCESS_KEY`, and `STORAGE_SCHEME` from environment variables.
pub fn build_storage_options_from_env() -> (String, HashMap<String, String>) {
    let ep = std::env::var("STORAGE_ENDPOINT").ok();
    let region = std::env::var("STORAGE_REGION").ok();
    let ak = std::env::var("STORAGE_ACCESS_KEY_ID").ok();
    let sk = std::env::var("STORAGE_SECRET_ACCESS_KEY").ok();
    let scheme = std::env::var("STORAGE_SCHEME").ok();
    build_storage_options(
        ep.as_deref(),
        region.as_deref(),
        ak.as_deref(),
        sk.as_deref(),
        scheme.as_deref(),
    )
}

/// Translates logical `storage://...` URIs to `{storage_scheme}://...` (defaulting to `gs` when empty).
pub fn translate_storage_uri(raw_uri: &str, storage_scheme: &str) -> String {
    let trimmed = raw_uri.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("storage://") {
        let scheme = storage_scheme
            .trim()
            .trim_end_matches("://")
            .to_ascii_lowercase();
        let target_scheme = if scheme.is_empty() { "gs" } else { &scheme };
        format!("{target_scheme}://{rest}")
    } else {
        trimmed.to_string()
    }
}

/// Resolves a Lance warehouse root URI, translating `storage://` and ensuring a single `/lance` suffix.
pub fn resolve_warehouse_root(warehouse_uri: &str, storage_scheme: &str) -> String {
    let resolved = translate_storage_uri(warehouse_uri, storage_scheme);
    if resolved.ends_with("/lance") {
        resolved
    } else {
        format!("{resolved}/lance")
    }
}

/// Resolves `(store_root_uri, tenant_db)` under a Lance warehouse root.
pub fn resolve_warehouse_store_uri(
    warehouse_uri: &str,
    storage_scheme: &str,
    tenant_slug: Option<&str>,
) -> Result<(String, Option<String>), StoreError> {
    let root = resolve_warehouse_root(warehouse_uri, storage_scheme);
    if let Some(slug) = tenant_slug.map(str::trim).filter(|s| !s.is_empty()) {
        let tenant_db = normalize_tenant_database(slug)?;
        Ok((format!("{root}/{tenant_db}"), Some(tenant_db)))
    } else {
        Ok((root, None))
    }
}

pub(super) fn is_namespace_error(
    err: &lance::Error,
    pred: impl FnOnce(&NamespaceError) -> bool,
) -> bool {
    matches!(
        err,
        lance::Error::Namespace { source, .. }
            if source.downcast_ref::<NamespaceError>().is_some_and(pred)
    )
}

#[derive(Debug)]
pub(super) struct NamespaceRegistration {
    pub(super) warehouse_root: String,
    pub(super) namespace_id: Vec<String>,
    pub(super) series_rel_location: String,
    pub(super) frames_rel_location: String,
    pub(super) ns_created: AtomicBool,
    pub(super) series_registered: AtomicBool,
    pub(super) frames_registered: AtomicBool,
    pub(super) lock: Mutex<()>,
}

/// Parses a local directory path or Lance object-store URI (`s3://`, `gs://`, `az://`,
/// `shared-memory://`, `memory://`, `file://`), validating required cloud Cargo features.
pub fn parse_storage_root(input: &str) -> Result<StorageRoot, StoreError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidInput(
            "storage path or URI must not be empty".to_string(),
        ));
    }

    if let Some((raw_scheme, raw_rest)) = trimmed.split_once("://") {
        let scheme = raw_scheme.to_ascii_lowercase();
        if scheme.is_empty()
            || !scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return Err(StoreError::InvalidInput(format!(
                "invalid URI scheme: {raw_scheme}"
            )));
        }

        if scheme == "file" {
            let clean_path = raw_rest.trim();
            if clean_path.is_empty() {
                return Err(StoreError::InvalidInput(
                    "file:// URI must specify a filesystem path".to_string(),
                ));
            }
            return Ok(StorageRoot::Local(PathBuf::from(clean_path)));
        }

        match scheme.as_str() {
            "s3" | "s3a" => {
                #[cfg(not(feature = "cloud-s3"))]
                return Err(StoreError::InvalidInput(
                    "S3 URI requires rebuilding with --features cloud-s3 (or --features cloud)"
                        .to_string(),
                ));
            }
            "gs" | "gcs" => {
                #[cfg(not(feature = "cloud-gcs"))]
                return Err(StoreError::InvalidInput(
                    "GCS URI requires rebuilding with --features cloud-gcs (or --features cloud)"
                        .to_string(),
                ));
            }
            "az" | "abfs" | "abfss" => {
                #[cfg(not(feature = "cloud-azure"))]
                return Err(StoreError::InvalidInput(
                    "Azure URI requires rebuilding with --features cloud-azure".to_string(),
                ));
            }
            "shared-memory" | "memory" | "http" | "https" => {}
            _ => {
                return Err(StoreError::InvalidInput(format!(
                    "unsupported storage URI scheme: {scheme}"
                )));
            }
        }

        let rest_clean = raw_rest.trim().trim_end_matches('/');
        if rest_clean.is_empty() || rest_clean.starts_with('/') {
            return Err(StoreError::InvalidInput(format!(
                "{scheme}:// URI must include an authority/bucket name"
            )));
        }
        return Ok(StorageRoot::Remote(format!("{scheme}://{rest_clean}")));
    }

    Ok(StorageRoot::Local(PathBuf::from(trimmed)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    #[default]
    Hybrid,
    Bm25,
    Vector,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SeriesSummary {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub patient_id: String,
    pub patient_name: String,
    pub accession_number: String,
    pub study_date: String,
    pub study_description: String,
    pub modality: String,
    pub body_part_examined: String,
    pub series_number: i32,
    pub series_description: String,
    pub instance_count: i32,
    pub frame_count: i32,
    pub rows: i32,
    pub columns: i32,
    pub spacing_x_mm: f64,
    pub spacing_y_mm: f64,
    pub spacing_z_mm: f64,
    pub window_center_default: f64,
    pub window_width_default: f64,
    pub is_volumetric: bool,
    pub sr_text: String,
    #[serde(default)]
    pub cohort_tags: Vec<String>,
    pub thumbnail_url: Option<String>,
    pub score: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub institution_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub station_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_serial_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer_model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanner_software_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub convolution_kernel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconstruction_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice_thickness_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctdi_vol: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub referenced_series_uids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudySummary {
    pub study_instance_uid: String,
    pub patient_id: String,
    pub patient_name: String,
    pub accession_number: String,
    pub study_date: String,
    pub study_description: String,
    pub modalities: Vec<String>,
    pub max_score: Option<f32>,
    pub series: Vec<SeriesSummary>,
}

/// Instance-level summary aggregated across frames with zero pixel blob reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceSummary {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub sop_class_uid: String,
    pub instance_number: i32,
    pub number_of_frames: i32,
    pub rows: i32,
    pub columns: i32,
    pub transfer_syntax_uid: String,
    pub modality: String,
    pub series_number: i32,
    pub series_description: String,
    pub patient_id: String,
    pub patient_name: String,
    pub accession_number: String,
    pub study_date: String,
    pub study_description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameDescriptor {
    pub sop_instance_uid: String,
    pub sop_class_uid: String,
    pub instance_number: i32,
    pub frame_number: i32,
    pub slice_sort_index: i32,
    pub rows: i32,
    pub columns: i32,
    pub window_center: f64,
    pub window_width: f64,
    pub slice_location: f64,
    pub ipp_z: f64,
    pub transfer_syntax_uid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameBlobPayload {
    pub frame_number: i32,
    pub transfer_syntax_uid: String,
    pub rows: i32,
    pub columns: i32,
    pub samples_per_pixel: i32,
    pub bits_allocated: i32,
    pub blob_kind: String,
    pub total_blob_size: u64,
    pub bytes: Vec<u8>,
}

/// Resolved Lance row ID and pixel descriptor for streaming WADO-RS frame retrieval.
#[derive(Debug, Clone)]
pub struct ResolvedFrameHandle {
    pub frame_number: i32,
    pub row_id: u64,
    pub transfer_syntax_uid: String,
    pub rows: i32,
    pub columns: i32,
    pub samples_per_pixel: i32,
    pub bits_allocated: i32,
    pub pixel_representation: i32,
}

/// Resolved Lance instance handle grouping per-frame row IDs for WADO-RS Part-10 / DIMSE `C-GET`.
#[derive(Debug, Clone)]
pub struct ResolvedInstanceHandle {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub sop_class_uid: String,
    pub instance_number: i32,
    pub slice_sort_index: i32,
    pub rows: i32,
    pub columns: i32,
    pub samples_per_pixel: i32,
    pub bits_allocated: i32,
    pub dicom_json_header: String,
    pub frame_row_ids: Vec<(i32, u64)>,
}

#[derive(Debug, Clone)]
pub struct RenderedFrameBlob {
    pub frame_number: i32,
    pub rows: i32,
    pub columns: i32,
    pub samples_per_pixel: i32,
    pub bits_allocated: i32,
    pub pixel_representation: i32,
    pub photometric_interpretation: String,
    pub rescale_slope: f64,
    pub rescale_intercept: f64,
    pub window_center: f64,
    pub window_width: f64,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimilarFrameHit {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub frame_number: i32,
    pub slice_sort_index: i32,
    pub instance_number: i32,
    pub slice_location: f64,
    pub ipp_z: f64,
    pub modality: String,
    pub series_description: String,
    pub patient_name: String,
    pub similarity: f32,
    pub distance: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetStats {
    pub exists: bool,
    pub version: u64,
    pub row_count: usize,
    pub fragment_count: usize,
    pub storage_version: String,
    pub indexes: Vec<String>,
}

/// Snapshot metadata entry returned by `Dataset::versions()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetVersionInfo {
    pub version: u64,
    pub timestamp: String,
    pub metadata: BTreeMap<String, String>,
}

/// Available Lance snapshot versions for both lakehouse datasets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetVersionsReport {
    pub series_latest_version: u64,
    pub frames_latest_version: u64,
    pub series: Vec<DatasetVersionInfo>,
    pub frames: Vec<DatasetVersionInfo>,
}

/// Columnar frame metadata row for lakehouse cohort exports (zero pixel blob I/O).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameCohortRow {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub sop_class_uid: String,
    pub modality: String,
    pub patient_id: String,
    pub patient_name: String,
    pub study_date: String,
    pub series_description: String,
    pub instance_number: i32,
    pub frame_number: i32,
    pub slice_sort_index: i32,
    pub rows: i32,
    pub columns: i32,
    pub samples_per_pixel: i32,
    pub bits_allocated: i32,
    pub pixel_representation: i32,
    pub photometric_interpretation: String,
    pub transfer_syntax_uid: String,
    pub rescale_slope: f64,
    pub rescale_intercept: f64,
    pub window_center: f64,
    pub window_width: f64,
    pub slice_location: f64,
    pub slice_thickness: f64,
    pub pixel_spacing_row_mm: f64,
    pub pixel_spacing_col_mm: f64,
    pub ipp_x: f64,
    pub ipp_y: f64,
    pub ipp_z: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct EmbeddingProvenance {
    pub active_embedder: String,
    pub series_by_model: BTreeMap<String, usize>,
    pub frames_by_model: BTreeMap<String, usize>,
    pub stale_series_count: usize,
    pub stale_frames_count: usize,
}

#[derive(Debug, Clone, Default)]
pub struct SearchFilters<'a> {
    pub modality: Option<&'a str>,
    pub patient_id: Option<&'a str>,
    pub body_part: Option<&'a str>,
    pub study_date_from: Option<&'a str>,
    pub study_date_to: Option<&'a str>,
    pub tag: Option<&'a str>,
    pub manufacturer: Option<&'a str>,
    pub institution: Option<&'a str>,
    pub protocol: Option<&'a str>,
    pub kernel: Option<&'a str>,
    pub max_slice_thickness_mm: Option<f64>,
    pub max_ctdi_vol: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreStats {
    pub data_dir: String,
    pub storage_uri: String,
    pub embedder: String,
    pub cache_hits_series: u64,
    pub cache_hits_frames: u64,
    pub blob_v2_kind_sample: Option<String>,
    pub blob_v2_inline_threshold_bytes: usize,
    pub series_dataset: DatasetStats,
    pub frames_dataset: DatasetStats,
    pub embedding_provenance: EmbeddingProvenance,
    pub available_body_parts: Vec<String>,
    pub available_tags: Vec<String>,
    #[serde(default)]
    pub available_manufacturers: Vec<String>,
    #[serde(default)]
    pub available_institutions: Vec<String>,
    #[serde(default)]
    pub available_protocols: Vec<String>,
    #[serde(default)]
    pub available_kernels: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestReport {
    pub series_ingested: usize,
    pub frames_ingested: usize,
    pub study_uids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteStudyReport {
    pub study_instance_uid: String,
    pub series_deleted: u64,
    pub frames_deleted: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteSeriesReport {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub series_deleted: u64,
    pub frames_deleted: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceOptions {
    pub retain_versions: usize,
    pub delete_unverified: bool,
    pub materialize_deletions_threshold: f32,
}

impl Default for MaintenanceOptions {
    fn default() -> Self {
        Self {
            retain_versions: 1,
            delete_unverified: false,
            materialize_deletions_threshold: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetMaintenanceStats {
    pub exists: bool,
    pub version: u64,
    pub row_count: usize,
    pub fragment_count: usize,
    pub fragments_removed: usize,
    pub fragments_added: usize,
    pub files_removed: usize,
    pub files_added: usize,
    pub old_versions_removed: u64,
    pub bytes_removed: u64,
    pub data_files_removed: u64,
    pub deletion_files_removed: u64,
    pub index_files_removed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceReport {
    pub series: DatasetMaintenanceStats,
    pub frames: DatasetMaintenanceStats,
}

pub(super) type RowVecModelMap = HashMap<u64, (Vec<f32>, Option<String>)>;
pub(super) type SeriesReembedEntry = (u64, SeriesRecord, Option<Vec<f32>>, Option<String>);

/// Options for live in-place Lance embedding recomputation without rewriting `Blob V2` sidecars.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReembedOptions {
    pub study_uid: Option<String>,
    pub batch_size: usize,
    #[serde(default)]
    pub only_stale: bool,
}

impl Default for ReembedOptions {
    fn default() -> Self {
        Self {
            study_uid: None,
            batch_size: 32,
            only_stale: false,
        }
    }
}

/// Summary of an in-place embedding recomputation (`POST /api/maintenance/reembed`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReembedReport {
    pub embedder: String,
    pub study_uid: Option<String>,
    pub series_reembedded: usize,
    pub frames_reembedded: usize,
    pub series_skipped: usize,
    pub frames_skipped: usize,
    pub series_version: u64,
    pub frames_version: u64,
    pub duration_ms: u64,
}

/// Validates and normalizes `YYYYMMDD` or `YYYY-MM-DD` date strings to canonical `YYYYMMDD`.
pub fn validate_study_date_yyyymmdd(raw: &str, field: &str) -> Result<String, StoreError> {
    let trimmed = raw.trim();
    let canonical =
        if trimmed.len() == 10 && trimmed.as_bytes()[4] == b'-' && trimmed.as_bytes()[7] == b'-' {
            format!("{}{}{}", &trimmed[..4], &trimmed[5..7], &trimmed[8..10])
        } else {
            trimmed.to_string()
        };

    if canonical.len() != 8 || !canonical.bytes().all(|b| b.is_ascii_digit()) {
        return Err(StoreError::InvalidInput(format!(
            "invalid {field}: expected YYYYMMDD or YYYY-MM-DD"
        )));
    }

    let year: u16 = canonical[..4]
        .parse()
        .map_err(|_| StoreError::InvalidInput(format!("invalid {field} year")))?;
    let month: u8 = canonical[4..6]
        .parse()
        .map_err(|_| StoreError::InvalidInput(format!("invalid {field} month")))?;
    let day: u8 = canonical[6..8]
        .parse()
        .map_err(|_| StoreError::InvalidInput(format!("invalid {field} day")))?;
    if !(1900..=2999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(StoreError::InvalidInput(format!(
            "out-of-range {field}: {canonical}"
        )));
    }
    Ok(canonical)
}

pub fn validate_sql_literal(value: &str, field: &str) -> Result<String, StoreError> {
    if value.is_empty() || value.len() > 128 || value != value.trim() || value.contains("--") {
        return Err(StoreError::InvalidInput(format!("invalid {field}")));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'^' | b' '))
    {
        return Err(StoreError::InvalidInput(format!(
            "disallowed characters in {field}"
        )));
    }
    Ok(value.to_string())
}

pub const MAX_COHORT_TAGS_PER_SERIES: usize = 32;
pub const MAX_BULK_TAG_TARGETS: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SeriesKey {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkTagReport {
    pub series_matched: usize,
    pub series_updated: usize,
    pub series_missing: usize,
    pub series_version: u64,
    pub added_tags: Vec<String>,
    pub removed_tags: Vec<String>,
}

/// Applies normalized `remove_tags` then `add_tags` to existing tags, enforcing the per-series cap.
pub fn apply_cohort_tag_delta(
    existing: &[String],
    add_tags: &[String],
    remove_tags: &[String],
) -> Result<Vec<String>, StoreError> {
    let mut set: BTreeSet<String> = existing.iter().cloned().collect();
    for tag in remove_tags {
        set.remove(tag);
    }
    for tag in add_tags {
        set.insert(tag.clone());
    }
    if set.len() > MAX_COHORT_TAGS_PER_SERIES {
        return Err(StoreError::InvalidInput(format!(
            "series cannot have more than {MAX_COHORT_TAGS_PER_SERIES} cohort tags"
        )));
    }
    Ok(set.into_iter().collect())
}

/// Validates and normalizes a single cohort tag (`[a-z0-9][a-z0-9._-]{0,47}`).
pub fn validate_cohort_tag(raw: &str) -> Result<String, StoreError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 48 {
        return Err(StoreError::InvalidInput(
            "cohort tag must be between 1 and 48 characters".to_string(),
        ));
    }
    let bytes = trimmed.as_bytes();
    if !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(StoreError::InvalidInput(format!(
            "invalid cohort tag {raw:?}: allowed pattern is [a-z0-9][a-z0-9._-]{{0,47}}"
        )));
    }
    Ok(trimmed)
}

/// Validates, normalizes, deduplicates, and sorts a list of cohort tags (up to 32 per series).
pub fn normalize_cohort_tags(raw: &[String]) -> Result<Vec<String>, StoreError> {
    let mut set = BTreeSet::new();
    for item in raw {
        let normalized = validate_cohort_tag(item)?;
        set.insert(normalized);
        if set.len() > MAX_COHORT_TAGS_PER_SERIES {
            return Err(StoreError::InvalidInput(format!(
                "series cannot have more than {MAX_COHORT_TAGS_PER_SERIES} cohort tags"
            )));
        }
    }
    Ok(set.into_iter().collect())
}
