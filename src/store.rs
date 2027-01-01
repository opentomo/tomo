use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow_array::builder::{FixedSizeListBuilder, Float32Builder, StringBuilder};
use arrow_array::cast::AsArray;
use arrow_array::types::{Float32Type, Float64Type, Int32Type, Int64Type, UInt64Type};
use arrow_array::{Array, Float32Array, Float64Array, RecordBatch, RecordBatchIterator, StringArray};
use arrow_schema::{DataType, Field as ArrowField, Schema as ArrowSchema};
use futures::TryStreamExt;
use lance::dataset::builder::DatasetBuilder;
use lance::dataset::cleanup::CleanupPolicyBuilder;
use lance::dataset::optimize::{compact_files, CompactionOptions};
use lance::dataset::{
    BatchUDF, MergeInsertBuilder, NewColumnTransform, WhenMatched, WhenNotMatched, WriteMode,
    WriteParams,
};
use lance::index::vector::VectorIndexParams;
use lance::index::DatasetIndexExt;
use lance::io::{ObjectStoreParams, StorageOptionsAccessor};
use lance::Dataset;
use lance_core::datatypes::BlobKind;
use lance_core::ROW_ID;
use lance_file::version::LanceFileVersion;
use lance_index::optimize::OptimizeOptions;
use lance_index::scalar::{FullTextSearchQuery, InvertedIndexParams, ScalarIndexParams};
use lance_index::IndexType;
use lance_linalg::distance::MetricType;
use lance_namespace::error::NamespaceError;
use lance_namespace::models::{CreateNamespaceRequest, RegisterTableRequest};
use lance_namespace::LanceNamespace;
use lance_namespace_impls::DirectoryNamespaceBuilder;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock};

use crate::dicom_ingest::IngestedSeries;
use crate::embedding::{rrf_fuse, EmbedError, Embedder, LocalMultimodalEmbedder};
use crate::encapsulated_pdf::{EncapsulatedPdfSummary, ENCAPSULATED_PDF_SOP_CLASS_UID};
use crate::gsps::{parse_gsps_from_dicom_json, GspsSummary};
use crate::nifti::NiftiSliceInput;
use crate::part10::InstanceReconstructionInput;
use crate::rtstruct::RtStructSummary;
use crate::schema::{
    build_frames_batch, build_series_batch, decode_cohort_tags, decode_uid_list,
    encode_cohort_tags, FrameRecord, SchemaError, SeriesRecord, EMBEDDING_DIM,
};
use crate::seg::{parse_segmentation_from_dicom_json, SegmentationMetadata, SEGMENTATION_STORAGE_UID};

const SERIES_TABLE: &str = "dicom_series.lance";
const SERIES_TABLE_NAME: &str = "dicom_series";
const FRAMES_TABLE: &str = "dicom_frames.lance";
const FRAMES_TABLE_NAME: &str = "dicom_frames";
const FTS_INDEX_NAME: &str = "searchable_text_fts";
const SERIES_VEC_INDEX_NAME: &str = "series_embedding_ivf_flat";
const FRAMES_VEC_INDEX_NAME: &str = "frame_embedding_ivf_flat";
const IVF_MIN_ROWS: usize = 256;
const IVF_PQ_MIN_ROWS: usize = 25_000;
const IVF_PQ_SUB_VECTORS: usize = 48;
const IVF_PQ_BITS: u8 = 8;
const IVF_PQ_MAX_ITERS: usize = 50;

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

const SERIES_PROJECTION: &[&str] = &[
    "study_instance_uid",
    "series_instance_uid",
    "patient_id",
    "patient_name",
    "accession_number",
    "study_date",
    "study_description",
    "modality",
    "body_part_examined",
    "series_number",
    "series_description",
    "instance_count",
    "frame_count",
    "rows",
    "columns",
    "spacing_x_mm",
    "spacing_y_mm",
    "spacing_z_mm",
    "window_center_default",
    "window_width_default",
    "is_volumetric",
    "sr_text",
];

const OPTIONAL_SERIES_UTF8_COLS: &[&str] = &[
    "cohort_tags",
    "study_time",
    "institution_name",
    "station_name",
    "device_serial_number",
    "manufacturer",
    "manufacturer_model_name",
    "scanner_software_version",
    "protocol_name",
    "convolution_kernel",
    "reconstruction_method",
    "referenced_series_uids",
];

const OPTIONAL_SERIES_F64_COLS: &[&str] = &["slice_thickness_mm", "ctdi_vol"];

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

fn is_namespace_error(err: &lance::Error, pred: impl FnOnce(&NamespaceError) -> bool) -> bool {
    matches!(
        err,
        lance::Error::Namespace { source, .. }
            if source.downcast_ref::<NamespaceError>().is_some_and(pred)
    )
}

#[derive(Debug)]
struct NamespaceRegistration {
    warehouse_root: String,
    namespace_id: Vec<String>,
    series_rel_location: String,
    frames_rel_location: String,
    ns_created: AtomicBool,
    series_registered: AtomicBool,
    frames_registered: AtomicBool,
    lock: Mutex<()>,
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

type RowVecModelMap = HashMap<u64, (Vec<f32>, Option<String>)>;
type SeriesReembedEntry = (u64, SeriesRecord, Option<Vec<f32>>, Option<String>);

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
    let canonical = if trimmed.len() == 10
        && trimmed.as_bytes()[4] == b'-'
        && trimmed.as_bytes()[7] == b'-'
    {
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
    if value.is_empty()
        || value.len() > 128
        || value != value.trim()
        || value.contains("--")
    {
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

fn format_blob_kind(kind: BlobKind) -> &'static str {
    match kind {
        BlobKind::Inline => "Inline",
        BlobKind::Packed => "Packed",
        BlobKind::Dedicated => "Dedicated",
        BlobKind::External => "External",
        BlobKind::Managed => "Managed",
        BlobKind::ManagedWithBase => "ManagedWithBase",
    }
}

fn is_not_found(err: &lance::Error) -> bool {
    matches!(
        err,
        lance::Error::DatasetNotFound { .. } | lance::Error::NotFound { .. }
    )
}

#[derive(Clone)]
struct CachedDatasetHandle {
    dataset: Arc<Dataset>,
    checked_at: Instant,
}

impl CachedDatasetHandle {
    fn new(dataset: Arc<Dataset>) -> Self {
        Self {
            dataset,
            checked_at: Instant::now(),
        }
    }
}

pub struct DicomLanceStore {
    root: StorageRoot,
    embedder: Arc<dyn Embedder>,
    storage_options: HashMap<String, String>,
    direct_table_layout: bool,
    namespace_registration: Option<Arc<NamespaceRegistration>>,
    cache_ttl: Option<Duration>,
    write_lock: Arc<Mutex<()>>,
    series_cache: Arc<RwLock<Option<CachedDatasetHandle>>>,
    frames_cache: Arc<RwLock<Option<CachedDatasetHandle>>>,
    series_cache_hits: Arc<AtomicU64>,
    frames_cache_hits: Arc<AtomicU64>,
}

impl DicomLanceStore {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self::from_storage_root(StorageRoot::Local(root_dir.into()))
    }

    pub fn from_uri(uri: &str) -> Result<Self, StoreError> {
        Ok(Self::from_storage_root(parse_storage_root(uri)?))
    }

    pub fn from_storage_root(root: StorageRoot) -> Self {
        Self {
            root,
            embedder: Arc::new(LocalMultimodalEmbedder),
            storage_options: HashMap::new(),
            direct_table_layout: false,
            namespace_registration: None,
            cache_ttl: None,
            write_lock: Arc::new(Mutex::new(())),
            series_cache: Arc::new(RwLock::new(None)),
            frames_cache: Arc::new(RwLock::new(None)),
            series_cache_hits: Arc::new(AtomicU64::new(0)),
            frames_cache_hits: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn from_warehouse_uri(
        warehouse_uri: &str,
        storage_scheme: &str,
        tenant_slug: Option<&str>,
        storage_options: HashMap<String, String>,
        register_namespace: bool,
    ) -> Result<Self, StoreError> {
        let warehouse_root = resolve_warehouse_root(warehouse_uri, storage_scheme);
        let (store_root_uri, tenant_db) =
            resolve_warehouse_store_uri(warehouse_uri, storage_scheme, tenant_slug)?;
        let parsed_root = parse_storage_root(&store_root_uri)?;
        let mut store = Self::from_storage_root(parsed_root)
            .with_storage_options(storage_options)
            .with_direct_table_layout(true);
        if register_namespace {
            store = store.with_lance_namespace_registration(warehouse_root, tenant_db);
        }
        Ok(store)
    }

    pub fn with_embedder(mut self, embedder: Arc<dyn Embedder>) -> Self {
        self.embedder = embedder;
        self
    }

    /// Configures a manifest refresh TTL for cached Lance `Dataset` handles so
    /// read-only replicas automatically observe commits written by another process.
    pub fn with_cache_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.cache_ttl = ttl.filter(|d| !d.is_zero());
        self
    }

    pub fn with_storage_options(mut self, options: HashMap<String, String>) -> Self {
        self.storage_options = options;
        self
    }

    pub fn with_direct_table_layout(mut self, enabled: bool) -> Self {
        self.direct_table_layout = enabled;
        self
    }

    pub fn with_lance_namespace_registration(
        mut self,
        warehouse_root: impl Into<String>,
        tenant_db: Option<String>,
    ) -> Self {
        let (namespace_id, series_rel_location, frames_rel_location) = match tenant_db {
            Some(db) => (
                vec![db.clone()],
                format!("{db}/{SERIES_TABLE}"),
                format!("{db}/{FRAMES_TABLE}"),
            ),
            None => (
                Vec::new(),
                SERIES_TABLE.to_string(),
                FRAMES_TABLE.to_string(),
            ),
        };
        self.namespace_registration = Some(Arc::new(NamespaceRegistration {
            warehouse_root: warehouse_root.into(),
            namespace_id,
            series_rel_location,
            frames_rel_location,
            ns_created: AtomicBool::new(false),
            series_registered: AtomicBool::new(false),
            frames_registered: AtomicBool::new(false),
            lock: Mutex::new(()),
        }));
        self
    }

    pub fn local_root_dir(&self) -> Option<&Path> {
        self.root.local_path()
    }

    pub fn root_uri(&self) -> String {
        self.root.display_uri()
    }

    pub fn storage_root(&self) -> &StorageRoot {
        &self.root
    }

    pub fn embedder_name(&self) -> &'static str {
        self.embedder.name()
    }

    pub fn embedder(&self) -> &Arc<dyn Embedder> {
        &self.embedder
    }

    pub async fn invalidate_cache(&self) {
        *self.series_cache.write().await = None;
        *self.frames_cache.write().await = None;
    }

    pub fn cache_hits(&self) -> (u64, u64) {
        (
            self.series_cache_hits.load(Ordering::Relaxed),
            self.frames_cache_hits.load(Ordering::Relaxed),
        )
    }

    fn series_uri(&self) -> String {
        if self.direct_table_layout {
            match &self.root {
                StorageRoot::Local(p) => p.join(SERIES_TABLE).to_string_lossy().to_string(),
                StorageRoot::Remote(base) => {
                    format!("{}/{SERIES_TABLE}", base.trim_end_matches('/'))
                }
            }
        } else {
            self.root.series_uri()
        }
    }

    fn frames_uri(&self) -> String {
        if self.direct_table_layout {
            match &self.root {
                StorageRoot::Local(p) => p.join(FRAMES_TABLE).to_string_lossy().to_string(),
                StorageRoot::Remote(base) => {
                    format!("{}/{FRAMES_TABLE}", base.trim_end_matches('/'))
                }
            }
        } else {
            self.root.frames_uri()
        }
    }

    async fn open_opt(&self, uri: &str) -> Result<Option<Dataset>, StoreError> {
        let mut builder = DatasetBuilder::from_uri(uri);
        if !self.storage_options.is_empty() {
            builder = builder.with_storage_options(self.storage_options.clone());
        }
        match builder.load().await {
            Ok(ds) => Ok(Some(ds)),
            Err(err) if is_not_found(&err) => Ok(None),
            Err(err) => Err(StoreError::Lance(err)),
        }
    }

    async fn get_cached_dataset(
        &self,
        uri: &str,
        cache: &RwLock<Option<CachedDatasetHandle>>,
        hits: &AtomicU64,
    ) -> Result<Option<Arc<Dataset>>, StoreError> {
        let mut stale_version: Option<u64> = None;
        {
            let guard = cache.read().await;
            if let Some(entry) = guard.as_ref() {
                let fresh = self
                    .cache_ttl
                    .is_none_or(|ttl| entry.checked_at.elapsed() < ttl);
                if fresh {
                    hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(Some(Arc::clone(&entry.dataset)));
                }
                stale_version = Some(entry.dataset.version().version);
            }
        }

        let Some(ds) = self.open_opt(uri).await? else {
            if stale_version.is_some() {
                *cache.write().await = None;
            }
            return Ok(None);
        };
        let new_version = ds.version().version;
        let arc = Arc::new(ds);
        let mut guard = cache.write().await;
        if let Some(existing) = guard.as_mut() {
            if stale_version.is_none()
                && self
                    .cache_ttl
                    .is_none_or(|ttl| existing.checked_at.elapsed() < ttl)
            {
                return Ok(Some(Arc::clone(&existing.dataset)));
            }
            if existing.dataset.version().version == new_version {
                existing.checked_at = Instant::now();
                return Ok(Some(Arc::clone(&existing.dataset)));
            }
        }
        *guard = Some(CachedDatasetHandle::new(Arc::clone(&arc)));
        Ok(Some(arc))
    }

    async fn get_series_dataset(&self) -> Result<Option<Arc<Dataset>>, StoreError> {
        self.get_cached_dataset(&self.series_uri(), &self.series_cache, &self.series_cache_hits)
            .await
    }

    async fn get_frames_dataset(&self) -> Result<Option<Arc<Dataset>>, StoreError> {
        self.get_cached_dataset(&self.frames_uri(), &self.frames_cache, &self.frames_cache_hits)
            .await
    }

    /// Opens `dicom_series.lance` at an optional Lance time-travel snapshot version.
    pub async fn open_series_dataset_at(
        &self,
        version: Option<u64>,
    ) -> Result<Option<Arc<Dataset>>, StoreError> {
        let Some(base_ds) = self.get_series_dataset().await? else {
            if let Some(v) = version {
                return Err(StoreError::NotFound(format!(
                    "series dataset version {v} not found"
                )));
            }
            return Ok(None);
        };
        Self::checkout_dataset_version(&base_ds, version, "series")
            .await
            .map(Some)
    }

    /// Opens `dicom_frames.lance` at an optional Lance time-travel snapshot version.
    pub async fn open_frames_dataset_at(
        &self,
        version: Option<u64>,
    ) -> Result<Option<Arc<Dataset>>, StoreError> {
        let Some(base_ds) = self.get_frames_dataset().await? else {
            if let Some(v) = version {
                return Err(StoreError::NotFound(format!(
                    "frames dataset version {v} not found"
                )));
            }
            return Ok(None);
        };
        Self::checkout_dataset_version(&base_ds, version, "frames")
            .await
            .map(Some)
    }

    fn v2_2_write_params(&self, mode: WriteMode) -> WriteParams {
        let store_params = if self.storage_options.is_empty() {
            None
        } else {
            Some(ObjectStoreParams {
                storage_options_accessor: Some(Arc::new(
                    StorageOptionsAccessor::with_static_options(self.storage_options.clone()),
                )),
                ..Default::default()
            })
        };
        WriteParams {
            mode,
            data_storage_version: Some(LanceFileVersion::V2_2),
            store_params,
            ..Default::default()
        }
    }

    fn opt_utf8_cell(col: Option<&StringArray>, row: usize) -> Option<String> {
        col.and_then(|c| (!c.is_null(row)).then(|| c.value(row).to_string()))
    }

    fn opt_f64_cell(
        col: Option<&arrow_array::PrimitiveArray<Float64Type>>,
        row: usize,
    ) -> Option<f64> {
        col.and_then(|c| (!c.is_null(row)).then(|| c.value(row)))
    }

    async fn ensure_optional_column(
        ds: &mut Dataset,
        col_name: &str,
        data_type: DataType,
        anchor_column: &str,
    ) -> Result<(), StoreError> {
        if ds.schema().field(col_name).is_some() {
            return Ok(());
        }
        let field = ArrowField::new(col_name, data_type.clone(), true);
        let output_schema = Arc::new(ArrowSchema::new(vec![field]));
        let mapper_schema = Arc::clone(&output_schema);
        let udf = BatchUDF {
            mapper: Box::new(move |batch: &RecordBatch| {
                let col: Arc<dyn Array> = match &data_type {
                    DataType::Float64 => Arc::new(Float64Array::new_null(batch.num_rows())),
                    _ => Arc::new(StringArray::new_null(batch.num_rows())),
                };
                RecordBatch::try_new(Arc::clone(&mapper_schema), vec![col])
                    .map_err(lance::Error::from)
            }),
            output_schema,
            result_checkpoint: None,
        };
        ds.add_columns(
            NewColumnTransform::BatchUDF(udf),
            Some(vec![anchor_column.to_string()]),
            None,
        )
        .await?;
        Ok(())
    }

    async fn ensure_optional_utf8_column(
        ds: &mut Dataset,
        col_name: &str,
        anchor_column: &str,
    ) -> Result<(), StoreError> {
        Self::ensure_optional_column(ds, col_name, DataType::Utf8, anchor_column).await
    }

    async fn ensure_optional_float64_column(
        ds: &mut Dataset,
        col_name: &str,
        anchor_column: &str,
    ) -> Result<(), StoreError> {
        Self::ensure_optional_column(ds, col_name, DataType::Float64, anchor_column).await
    }

    fn series_projection_for(ds: &Dataset) -> Vec<&'static str> {
        let mut proj = SERIES_PROJECTION.to_vec();
        let schema = ds.schema();
        for &col in OPTIONAL_SERIES_UTF8_COLS
            .iter()
            .chain(OPTIONAL_SERIES_F64_COLS.iter())
        {
            if schema.field(col).is_some() {
                proj.push(col);
            }
        }
        proj
    }

    async fn upsert_dataset(
        &self,
        uri: &str,
        batch: RecordBatch,
        merge_keys: &[&str],
    ) -> Result<Dataset, StoreError> {
        let uri = uri.to_string();
        let series_uri = self.series_uri();
        let keys: Vec<String> = merge_keys.iter().map(|s| (*s).to_string()).collect();
        Box::pin(async move {
            match self.open_opt(&uri).await? {
                Some(mut dataset) => {
                    let anchor = keys.first().map(String::as_str).unwrap_or("study_instance_uid");
                    Self::ensure_optional_utf8_column(&mut dataset, "embedding_model", anchor)
                        .await?;
                    if uri == series_uri {
                        for &col in OPTIONAL_SERIES_UTF8_COLS {
                            Self::ensure_optional_utf8_column(&mut dataset, col, anchor).await?;
                        }
                        for &col in OPTIONAL_SERIES_F64_COLS {
                            Self::ensure_optional_float64_column(&mut dataset, col, anchor).await?;
                        }
                    }

                    let mut builder = MergeInsertBuilder::try_new(Arc::new(dataset), keys)?;
                    builder
                        .when_matched(WhenMatched::UpdateAll)
                        .when_not_matched(WhenNotMatched::InsertAll);
                    let job = builder.try_build()?;
                    let (updated, _) = job.execute_batches(vec![batch]).await?;
                    Ok((*updated).clone())
                }
                None => {
                    let schema = batch.schema();
                    let reader = RecordBatchIterator::new(vec![Ok(batch)].into_iter(), schema);
                    let ds = Dataset::write(
                        reader,
                        &uri,
                        Some(self.v2_2_write_params(WriteMode::Create)),
                    )
                    .await?;
                    Ok(ds)
                }
            }
        })
        .await
    }

    pub async fn ingest(&self, items: &[IngestedSeries]) -> Result<IngestReport, StoreError> {
        Box::pin(self.ingest_inner(items)).await
    }

    async fn ingest_inner(&self, items: &[IngestedSeries]) -> Result<IngestReport, StoreError> {
        if items.is_empty() {
            return Err(StoreError::InvalidInput("empty ingest batch".to_string()));
        }

        if let Some(local_root) = self.root.local_path() {
            let dir_to_create = if self.direct_table_layout {
                local_root.to_path_buf()
            } else {
                local_root.join("lance")
            };
            tokio::fs::create_dir_all(dir_to_create).await?;
        }

        let active_model = self.embedder.name().to_string();
        let mut series_records = Vec::with_capacity(items.len());
        let mut frame_records = Vec::new();
        for item in items {
            let mut frames = item.frames.clone();
            for frame in &mut frames {
                if frame.frame_embedding.is_none() && frame.rows > 0 && frame.columns > 0 {
                    let emb = self
                        .embedder
                        .embed_frame(frame, &item.series.searchable_text)
                        .await?;
                    frame.frame_embedding = Some(emb);
                    frame.embedding_model = Some(active_model.clone());
                }
            }
            let mut series = item.series.clone();
            if series.series_embedding.is_none() {
                let image_frames: Vec<_> = frames
                    .iter()
                    .filter(|f| f.rows > 0 && f.columns > 0)
                    .cloned()
                    .collect();
                let emb = self.embedder.embed_series(&series, &image_frames).await?;
                series.series_embedding = Some(emb);
                series.embedding_model = Some(active_model.clone());
            }
            if !series.cohort_tags.is_empty() {
                series.cohort_tags = normalize_cohort_tags(&series.cohort_tags)?;
            }
            series_records.push(series);
            frame_records.extend(frames);
        }

        let frames_batch = if !frame_records.is_empty() {
            Some(build_frames_batch(&frame_records)?)
        } else {
            None
        };

        let _guard = self.write_lock.lock().await;

        // Preserve existing cohort_tags on re-ingest unless caller explicitly provided tags,
        // and discover which ingested series already exist so new-series bulk ingests skip
        // scanning dicom_frames.lance altogether.
        let mut existing_series_keys: HashSet<(String, String)> = HashSet::new();
        if let Some(existing_ds) = self.open_opt(&self.series_uri()).await? {
            if existing_ds.count_rows(None).await? > 0 {
                let has_cohort_tags = existing_ds.schema().field("cohort_tags").is_some();
                let mut proj = vec!["study_instance_uid", "series_instance_uid"];
                if has_cohort_tags {
                    proj.push("cohort_tags");
                }
                let mut series_filter_literals = Vec::new();
                let mut seen_filter_series = HashSet::new();
                for rec in &series_records {
                    if seen_filter_series.insert(rec.series_instance_uid.clone()) {
                        let safe =
                            validate_sql_literal(&rec.series_instance_uid, "series_instance_uid")?;
                        series_filter_literals.push(format!("'{safe}'"));
                    }
                }
                if !series_filter_literals.is_empty() {
                    let mut tag_scan = existing_ds.scan();
                    tag_scan.project(&proj)?;
                    tag_scan.filter(&format!(
                        "series_instance_uid IN ({})",
                        series_filter_literals.join(", ")
                    ))?;
                    let batches: Vec<RecordBatch> =
                        tag_scan.try_into_stream().await?.try_collect().await?;
                    let mut existing_tags: HashMap<(String, String), Vec<String>> = HashMap::new();
                    for batch in &batches {
                        let studies = batch["study_instance_uid"].as_string::<i32>();
                        let series_uids = batch["series_instance_uid"].as_string::<i32>();
                        let tags_col = has_cohort_tags
                            .then(|| batch["cohort_tags"].as_string::<i32>());
                        for i in 0..batch.num_rows() {
                            let key = (
                                studies.value(i).to_string(),
                                series_uids.value(i).to_string(),
                            );
                            existing_series_keys.insert(key.clone());
                            if let Some(tags) = tags_col {
                                if !tags.is_null(i) {
                                    let decoded = decode_cohort_tags(Some(tags.value(i)));
                                    if !decoded.is_empty() {
                                        existing_tags.insert(key, decoded);
                                    }
                                }
                            }
                        }
                    }
                    for rec in &mut series_records {
                        if rec.cohort_tags.is_empty() {
                            if let Some(prev) = existing_tags.get(&(
                                rec.study_instance_uid.clone(),
                                rec.series_instance_uid.clone(),
                            )) {
                                rec.cohort_tags = prev.clone();
                            }
                        }
                    }
                }
            }
        }

        let frames_ds_opt = if let Some(batch) = frames_batch {
            let mut frames_ds = self
                .upsert_dataset(
                    &self.frames_uri(),
                    batch,
                    &[
                        "study_instance_uid",
                        "series_instance_uid",
                        "sop_instance_uid",
                        "frame_number",
                    ],
                )
                .await?;
            Self::ensure_frames_indexes(&mut frames_ds, false).await?;
            let arc_frames = Arc::new(frames_ds);
            *self.frames_cache.write().await = Some(CachedDatasetHandle::new(Arc::clone(&arc_frames)));
            Some(arc_frames)
        } else {
            self.open_opt(&self.frames_uri()).await?.map(Arc::new)
        };

        // Reconcile series frame counts ONLY for series that already existed (incremental
        // C-STORE / STOW-RS appends) or had duplicate items in this batch — zero overhead
        // for fresh bulk ingests.
        if let Some(frames_ds_ref) = frames_ds_opt.as_ref() {
            let mut rec_occurrences: HashMap<(String, String), usize> = HashMap::new();
            for rec in &series_records {
                *rec_occurrences
                    .entry((rec.study_instance_uid.clone(), rec.series_instance_uid.clone()))
                    .or_insert(0) += 1;
            }
            let mut reconcile_literals = Vec::new();
            let mut seen_reconcile = HashSet::new();
            for rec in &series_records {
                let key = (rec.study_instance_uid.clone(), rec.series_instance_uid.clone());
                let needs_reconcile = existing_series_keys.contains(&key)
                    || rec_occurrences.get(&key).copied().unwrap_or(0) > 1;
                if needs_reconcile && seen_reconcile.insert(rec.series_instance_uid.clone()) {
                    let safe =
                        validate_sql_literal(&rec.series_instance_uid, "series_instance_uid")?;
                    reconcile_literals.push(format!("'{safe}'"));
                }
            }
            if !reconcile_literals.is_empty() {
                let mut count_scan = frames_ds_ref.scan();
                count_scan.project(&["study_instance_uid", "series_instance_uid"])?;
                count_scan.filter(&format!(
                    "series_instance_uid IN ({})",
                    reconcile_literals.join(", ")
                ))?;
                let batches: Vec<RecordBatch> =
                    count_scan.try_into_stream().await?.try_collect().await?;
                let mut frame_counts: HashMap<(String, String), i32> = HashMap::new();
                for batch in &batches {
                    let studies = batch["study_instance_uid"].as_string::<i32>();
                    let series_uids = batch["series_instance_uid"].as_string::<i32>();
                    for i in 0..batch.num_rows() {
                        let key = (
                            studies.value(i).to_string(),
                            series_uids.value(i).to_string(),
                        );
                        let entry = frame_counts.entry(key).or_insert(0);
                        *entry = entry.saturating_add(1);
                    }
                }
                for rec in &mut series_records {
                    if let Some(&cnt) = frame_counts.get(&(
                        rec.study_instance_uid.clone(),
                        rec.series_instance_uid.clone(),
                    )) {
                        if cnt > 0 {
                            rec.frame_count = cnt;
                        }
                    }
                }
            }
        }

        let series_batch = build_series_batch(&series_records)?;

        let mut series_ds = self
            .upsert_dataset(
                &self.series_uri(),
                series_batch,
                &["study_instance_uid", "series_instance_uid"],
            )
            .await?;
        Self::ensure_series_indexes(&mut series_ds, false).await?;
        *self.series_cache.write().await = Some(CachedDatasetHandle::new(Arc::new(series_ds)));

        let mut study_set = HashSet::new();
        for s in &series_records {
            study_set.insert(s.study_instance_uid.clone());
        }
        let mut study_uids: Vec<String> = study_set.into_iter().collect();
        study_uids.sort();

        self.ensure_registered_in_namespace(true, !frame_records.is_empty())
            .await?;

        Ok(IngestReport {
            series_ingested: series_records.len(),
            frames_ingested: frame_records.len(),
            study_uids,
        })
    }

    async fn ensure_registered_in_namespace(
        &self,
        wrote_series: bool,
        wrote_frames: bool,
    ) -> Result<(), StoreError> {
        let Some(ref reg) = self.namespace_registration else {
            return Ok(());
        };
        let need_series = wrote_series && !reg.series_registered.load(Ordering::Relaxed);
        let need_frames = wrote_frames && !reg.frames_registered.load(Ordering::Relaxed);
        if !need_series && !need_frames {
            return Ok(());
        }

        let _reg_guard = reg.lock.lock().await;
        let need_series = wrote_series && !reg.series_registered.load(Ordering::Relaxed);
        let need_frames = wrote_frames && !reg.frames_registered.load(Ordering::Relaxed);
        if !need_series && !need_frames {
            return Ok(());
        }

        let mut ns_builder = DirectoryNamespaceBuilder::new(&reg.warehouse_root)
            .manifest_enabled(true)
            .dir_listing_enabled(true);
        if !self.storage_options.is_empty() {
            ns_builder = ns_builder.storage_options(self.storage_options.clone());
        }
        let ns = ns_builder
            .build()
            .await
            .map_err(|e| StoreError::Namespace(e.to_string()))?;

        if !reg.namespace_id.is_empty() && !reg.ns_created.load(Ordering::Relaxed) {
            let mut ns_req = CreateNamespaceRequest::new();
            ns_req.id = Some(reg.namespace_id.clone());
            ns_req.mode = Some("ExistOk".to_string());
            if let Err(err) = ns.create_namespace(ns_req).await {
                if !is_namespace_error(&err, |e| {
                    matches!(e, NamespaceError::NamespaceAlreadyExists { .. })
                }) {
                    return Err(StoreError::Namespace(err.to_string()));
                }
            }
            reg.ns_created.store(true, Ordering::Relaxed);
        }

        if need_series {
            let mut table_id = reg.namespace_id.clone();
            table_id.push(SERIES_TABLE_NAME.to_string());
            let mut req = RegisterTableRequest::new(reg.series_rel_location.clone());
            req.id = Some(table_id);
            if let Err(err) = ns.register_table(req).await {
                if !is_namespace_error(&err, |e| {
                    matches!(e, NamespaceError::TableAlreadyExists { .. })
                }) {
                    return Err(StoreError::Namespace(err.to_string()));
                }
            }
            reg.series_registered.store(true, Ordering::Relaxed);
        }

        if need_frames {
            let mut table_id = reg.namespace_id.clone();
            table_id.push(FRAMES_TABLE_NAME.to_string());
            let mut req = RegisterTableRequest::new(reg.frames_rel_location.clone());
            req.id = Some(table_id);
            if let Err(err) = ns.register_table(req).await {
                if !is_namespace_error(&err, |e| {
                    matches!(e, NamespaceError::TableAlreadyExists { .. })
                }) {
                    return Err(StoreError::Namespace(err.to_string()));
                }
            }
            reg.frames_registered.store(true, Ordering::Relaxed);
        }

        Ok(())
    }

    fn build_series_filter(
        filters: &SearchFilters<'_>,
    ) -> Result<Option<String>, StoreError> {
        let mut clauses = Vec::new();
        if let Some(m) = filters.modality.map(str::trim).filter(|s| !s.is_empty() && *s != "ALL") {
            let safe = validate_sql_literal(m, "modality")?;
            clauses.push(format!("modality = '{safe}'"));
        }
        if let Some(pid) = filters.patient_id.map(str::trim).filter(|s| !s.is_empty()) {
            let safe = validate_sql_literal(pid, "patient_id")?;
            clauses.push(format!("patient_id = '{safe}'"));
        }
        if let Some(bp) = filters.body_part.map(str::trim).filter(|s| !s.is_empty() && *s != "ALL") {
            let safe = validate_sql_literal(bp, "body_part")?.to_uppercase();
            clauses.push(format!("upper(body_part_examined) = '{safe}'"));
        }
        
        let from = filters.study_date_from.map(str::trim).filter(|s| !s.is_empty());
        let to = filters.study_date_to.map(str::trim).filter(|s| !s.is_empty());
        
        if from.is_some() || to.is_some() {
            clauses.push("study_date != ''".to_string());
        }
        
        if let (Some(f), Some(t)) = (from, to) {
            let safe_f = validate_study_date_yyyymmdd(f, "study_date_from")?;
            let safe_t = validate_study_date_yyyymmdd(t, "study_date_to")?;
            if safe_f > safe_t {
                return Err(StoreError::InvalidInput("study_date_from must be <= study_date_to".to_string()));
            }
            clauses.push(format!("study_date >= '{safe_f}'"));
            clauses.push(format!("study_date <= '{safe_t}'"));
        } else if let Some(f) = from {
            let safe_f = validate_study_date_yyyymmdd(f, "study_date_from")?;
            clauses.push(format!("study_date >= '{safe_f}'"));
        } else if let Some(t) = to {
            let safe_t = validate_study_date_yyyymmdd(t, "study_date_to")?;
            clauses.push(format!("study_date <= '{safe_t}'"));
        }
        if let Some(raw_tag) = filters.tag.map(str::trim).filter(|s| !s.is_empty()) {
            let safe_tag = validate_cohort_tag(raw_tag)?;
            clauses.push(format!("cohort_tags LIKE '%|{safe_tag}|%'"));
        }
        for (value, col, field) in [
            (filters.manufacturer, "manufacturer", "manufacturer"),
            (filters.institution, "institution_name", "institution"),
            (filters.protocol, "protocol_name", "protocol"),
            (filters.kernel, "convolution_kernel", "kernel"),
        ] {
            if let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("ALL")) {
                let safe = validate_sql_literal(raw, field)?.to_uppercase();
                clauses.push(format!("upper({col}) = '{safe}'"));
            }
        }
        if let Some(max_slice) = filters.max_slice_thickness_mm {
            if !max_slice.is_finite() || max_slice <= 0.0 {
                return Err(StoreError::InvalidInput(
                    "max_slice_thickness_mm must be a positive number".to_string(),
                ));
            }
            clauses.push(format!(
                "slice_thickness_mm IS NOT NULL AND slice_thickness_mm <= {max_slice}"
            ));
        }
        if let Some(max_ctdi) = filters.max_ctdi_vol {
            if !max_ctdi.is_finite() || max_ctdi <= 0.0 {
                return Err(StoreError::InvalidInput(
                    "max_ctdi_vol must be a positive number".to_string(),
                ));
            }
            clauses.push(format!(
                "ctdi_vol IS NOT NULL AND ctdi_vol <= {max_ctdi}"
            ));
        }

        if clauses.is_empty() {
            Ok(None)
        } else {
            Ok(Some(clauses.join(" AND ")))
        }
    }

    fn extract_series_rows(
        batches: &[RecordBatch],
        score_column: Option<&str>,
        is_cosine_distance: bool,
    ) -> Vec<SeriesSummary> {
        let mut flat = Vec::new();
        for batch in batches {
            let study_uids = batch["study_instance_uid"].as_string::<i32>();
            let series_uids = batch["series_instance_uid"].as_string::<i32>();
            let patient_ids = batch["patient_id"].as_string::<i32>();
            let patient_names = batch["patient_name"].as_string::<i32>();
            let accessions = batch["accession_number"].as_string::<i32>();
            let study_dates = batch["study_date"].as_string::<i32>();
            let study_descs = batch["study_description"].as_string::<i32>();
            let modalities = batch["modality"].as_string::<i32>();
            let body_parts = batch["body_part_examined"].as_string::<i32>();
            let series_nums = batch["series_number"].as_primitive::<Int32Type>();
            let series_descs = batch["series_description"].as_string::<i32>();
            let inst_counts = batch["instance_count"].as_primitive::<Int32Type>();
            let frame_counts = batch["frame_count"].as_primitive::<Int32Type>();
            let rows = batch["rows"].as_primitive::<Int32Type>();
            let cols = batch["columns"].as_primitive::<Int32Type>();
            let sp_xs = batch["spacing_x_mm"].as_primitive::<Float64Type>();
            let sp_ys = batch["spacing_y_mm"].as_primitive::<Float64Type>();
            let sp_zs = batch["spacing_z_mm"].as_primitive::<Float64Type>();
            let wcs = batch["window_center_default"].as_primitive::<Float64Type>();
            let wws = batch["window_width_default"].as_primitive::<Float64Type>();
            let is_vols = batch["is_volumetric"].as_boolean();
            let sr_texts = batch["sr_text"].as_string::<i32>();
            let tags_col = batch
                .column_by_name("cohort_tags")
                .map(|c| c.as_string::<i32>());
            let study_time_col = batch
                .column_by_name("study_time")
                .map(|c| c.as_string::<i32>());
            let institution_col = batch
                .column_by_name("institution_name")
                .map(|c| c.as_string::<i32>());
            let station_col = batch
                .column_by_name("station_name")
                .map(|c| c.as_string::<i32>());
            let serial_col = batch
                .column_by_name("device_serial_number")
                .map(|c| c.as_string::<i32>());
            let mfr_col = batch
                .column_by_name("manufacturer")
                .map(|c| c.as_string::<i32>());
            let model_col = batch
                .column_by_name("manufacturer_model_name")
                .map(|c| c.as_string::<i32>());
            let sw_col = batch
                .column_by_name("scanner_software_version")
                .map(|c| c.as_string::<i32>());
            let proto_col = batch
                .column_by_name("protocol_name")
                .map(|c| c.as_string::<i32>());
            let kernel_col = batch
                .column_by_name("convolution_kernel")
                .map(|c| c.as_string::<i32>());
            let recon_col = batch
                .column_by_name("reconstruction_method")
                .map(|c| c.as_string::<i32>());
            let thickness_col = batch
                .column_by_name("slice_thickness_mm")
                .map(|c| c.as_primitive::<Float64Type>());
            let ctdi_col = batch
                .column_by_name("ctdi_vol")
                .map(|c| c.as_primitive::<Float64Type>());
            let ref_uids_col = batch
                .column_by_name("referenced_series_uids")
                .map(|c| c.as_string::<i32>());
            let scores = score_column
                .and_then(|col| batch.column_by_name(col))
                .map(|c| c.as_primitive::<Float32Type>());

            for i in 0..batch.num_rows() {
                let fc = frame_counts.value(i);
                let study_uid = study_uids.value(i).to_string();
                let series_uid = series_uids.value(i).to_string();
                let thumbnail_url = if fc > 0 {
                    Some(format!("/api/series/{study_uid}/{series_uid}/thumbnail"))
                } else {
                    None
                };
                let cohort_tags = tags_col
                    .and_then(|col| (!col.is_null(i)).then(|| col.value(i)))
                    .map(|raw| decode_cohort_tags(Some(raw)))
                    .unwrap_or_default();
                let referenced_series_uids = ref_uids_col
                    .and_then(|col| (!col.is_null(i)).then(|| col.value(i)))
                    .map(|raw| decode_uid_list(Some(raw)))
                    .unwrap_or_default();
                let score = scores.map(|s| {
                    let raw = s.value(i);
                    if is_cosine_distance {
                        (1.0 - raw).clamp(-1.0, 1.0)
                    } else {
                        raw
                    }
                });
                flat.push(SeriesSummary {
                    study_instance_uid: study_uid,
                    series_instance_uid: series_uid,
                    patient_id: patient_ids.value(i).to_string(),
                    patient_name: patient_names.value(i).to_string(),
                    accession_number: accessions.value(i).to_string(),
                    study_date: study_dates.value(i).to_string(),
                    study_description: study_descs.value(i).to_string(),
                    modality: modalities.value(i).to_string(),
                    body_part_examined: body_parts.value(i).to_string(),
                    series_number: series_nums.value(i),
                    series_description: series_descs.value(i).to_string(),
                    instance_count: inst_counts.value(i),
                    frame_count: fc,
                    rows: rows.value(i),
                    columns: cols.value(i),
                    spacing_x_mm: sp_xs.value(i),
                    spacing_y_mm: sp_ys.value(i),
                    spacing_z_mm: sp_zs.value(i),
                    window_center_default: wcs.value(i),
                    window_width_default: wws.value(i),
                    is_volumetric: is_vols.value(i),
                    sr_text: sr_texts.value(i).to_string(),
                    cohort_tags,
                    thumbnail_url,
                    score,
                    study_time: Self::opt_utf8_cell(study_time_col, i),
                    institution_name: Self::opt_utf8_cell(institution_col, i),
                    station_name: Self::opt_utf8_cell(station_col, i),
                    device_serial_number: Self::opt_utf8_cell(serial_col, i),
                    manufacturer: Self::opt_utf8_cell(mfr_col, i),
                    manufacturer_model_name: Self::opt_utf8_cell(model_col, i),
                    scanner_software_version: Self::opt_utf8_cell(sw_col, i),
                    protocol_name: Self::opt_utf8_cell(proto_col, i),
                    convolution_kernel: Self::opt_utf8_cell(kernel_col, i),
                    reconstruction_method: Self::opt_utf8_cell(recon_col, i),
                    slice_thickness_mm: Self::opt_f64_cell(thickness_col, i),
                    ctdi_vol: Self::opt_f64_cell(ctdi_col, i),
                    referenced_series_uids,
                });
            }
        }
        flat
    }

    async fn scan_bm25_series(
        &self,
        dataset: &Dataset,
        query: &str,
        filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SeriesSummary>, StoreError> {
        let mut scanner = dataset.scan();
        let mut proj = Self::series_projection_for(dataset);
        proj.push("_score");
        scanner.project(&proj)?;
        scanner.disable_scoring_autoprojection();

        if let Some(clause) = filter {
            scanner.filter(clause)?;
            scanner.prefilter(true);
        }

        let fts = FullTextSearchQuery::new(query.to_string())
            .with_column("searchable_text".to_string())?
            .limit(Some(limit.max(1) as i64));
        scanner.full_text_search(fts)?;

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        Ok(Self::extract_series_rows(&batches, Some("_score"), false))
    }

    async fn scan_vector_series(
        &self,
        dataset: &Dataset,
        query: &str,
        filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SeriesSummary>, StoreError> {
        let q_vec = self.embedder.embed_text(query).await?;
        let q_arr = Float32Array::from(q_vec);

        let mut scanner = dataset.scan();
        let mut proj = Self::series_projection_for(dataset);
        proj.push("_distance");
        scanner.project(&proj)?;
        scanner.disable_scoring_autoprojection();

        if let Some(clause) = filter {
            scanner.filter(clause)?;
            scanner.prefilter(true);
        }

        scanner.nearest("series_embedding", &q_arr, limit.max(1))?;
        scanner.distance_metric(MetricType::Cosine);

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut hits = Self::extract_series_rows(&batches, Some("_distance"), true);
        hits.sort_by(|a, b| {
            b.score
                .unwrap_or(f32::NEG_INFINITY)
                .total_cmp(&a.score.unwrap_or(f32::NEG_INFINITY))
        });
        Ok(hits)
    }

    pub fn group_studies(series_rows: Vec<SeriesSummary>) -> Vec<StudySummary> {
        let mut by_study: BTreeMap<String, Vec<SeriesSummary>> = BTreeMap::new();
        for s in series_rows {
            by_study
                .entry(s.study_instance_uid.clone())
                .or_default()
                .push(s);
        }

        let mut studies: Vec<StudySummary> = by_study
            .into_iter()
            .map(|(study_uid, mut list)| {
                list.sort_by_key(|s| s.series_number);
                let first = &list[0];
                let mut mods = Vec::new();
                for s in &list {
                    if !mods.contains(&s.modality) {
                        mods.push(s.modality.clone());
                    }
                }
                let max_score = list
                    .iter()
                    .filter_map(|s| s.score)
                    .max_by(|a, b| a.total_cmp(b));
                StudySummary {
                    study_instance_uid: study_uid,
                    patient_id: first.patient_id.clone(),
                    patient_name: first.patient_name.clone(),
                    accession_number: first.accession_number.clone(),
                    study_date: first.study_date.clone(),
                    study_description: first.study_description.clone(),
                    modalities: mods,
                    max_score,
                    series: list,
                }
            })
            .collect();

        studies.sort_by(|a, b| {
            match (a.max_score, b.max_score) {
                (Some(sa), Some(sb)) => sb.total_cmp(&sa),
                _ => b.study_date.cmp(&a.study_date),
            }
            .then_with(|| a.study_instance_uid.cmp(&b.study_instance_uid))
        });

        studies
    }

    pub async fn search_series(
        &self,
        query: Option<&str>,
        modality: Option<&str>,
        patient_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<StudySummary>, StoreError> {
        self.search_series_with_mode(query, modality, patient_id, limit, SearchMode::Hybrid)
            .await
    }

    /// Looks up a single series summary row without fetching pixel payloads.
    pub async fn get_series_summary(
        &self,
        study_uid: &str,
        series_uid: &str,
    ) -> Result<Option<SeriesSummary>, StoreError> {
        let Some(dataset) = self.get_series_dataset().await? else {
            return Ok(None);
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_series = validate_sql_literal(series_uid, "series_instance_uid")?;

        let mut scanner = dataset.scan();
        scanner.project(&Self::series_projection_for(&dataset))?;
        scanner.filter(&format!(
            "study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_series}'"
        ))?;
        scanner.limit(Some(1), None)?;

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        Ok(Self::extract_series_rows(&batches, None, false)
            .into_iter()
            .next())
    }

    async fn checkout_dataset_version(
        dataset: &Arc<Dataset>,
        version: Option<u64>,
        label: &str,
    ) -> Result<Arc<Dataset>, StoreError> {
        match version {
            Some(v) => dataset
                .checkout_version(v)
                .await
                .map(Arc::new)
                .map_err(|_| StoreError::NotFound(format!("{label} dataset version {v} not found"))),
            None => Ok(Arc::clone(dataset)),
        }
    }

    async fn collect_versions(ds_opt: Option<&Arc<Dataset>>) -> Result<(u64, Vec<DatasetVersionInfo>), StoreError> {
        let Some(ds) = ds_opt else {
            return Ok((0, Vec::new()));
        };
        let latest = ds.version().version;
        let versions = ds
            .versions()
            .await?
            .into_iter()
            .map(|v| DatasetVersionInfo {
                version: v.version,
                timestamp: v.timestamp.to_rfc3339(),
                metadata: v.metadata,
            })
            .collect();
        Ok((latest, versions))
    }

    /// Lists all available Lance manifest versions across `dicom_series.lance` and `dicom_frames.lance`.
    pub async fn list_dataset_versions(&self) -> Result<DatasetVersionsReport, StoreError> {
        let series_ds = self.get_series_dataset().await?;
        let frames_ds = self.get_frames_dataset().await?;
        let (series_latest_version, series) = Self::collect_versions(series_ds.as_ref()).await?;
        let (frames_latest_version, frames) = Self::collect_versions(frames_ds.as_ref()).await?;
        Ok(DatasetVersionsReport {
            series_latest_version,
            frames_latest_version,
            series,
            frames,
        })
    }

    /// Scans `dicom_series.lance` rows with optional exact UID/modality/patient_id pushdown.
    pub async fn query_series_rows(
        &self,
        study_uid: Option<&str>,
        modality: Option<&str>,
        patient_id: Option<&str>,
    ) -> Result<Vec<SeriesSummary>, StoreError> {
        self.query_series_rows_at_version(None, study_uid, modality, patient_id)
            .await
            .map(|(_, rows)| rows)
    }

    /// Scans `dicom_series.lance` at an optional Lance time-travel snapshot version, returning `(resolved_version, rows)`.
    pub async fn query_series_rows_at_version(
        &self,
        version: Option<u64>,
        study_uid: Option<&str>,
        modality: Option<&str>,
        patient_id: Option<&str>,
    ) -> Result<(u64, Vec<SeriesSummary>), StoreError> {
        let Some(base_ds) = self.get_series_dataset().await? else {
            if let Some(v) = version {
                return Err(StoreError::NotFound(format!(
                    "series dataset version {v} not found"
                )));
            }
            return Ok((0, Vec::new()));
        };
        let dataset = Self::checkout_dataset_version(&base_ds, version, "series").await?;
        let resolved_version = dataset.version().version;
        if dataset.count_rows(None).await? == 0 {
            return Ok((resolved_version, Vec::new()));
        }

        let mut clauses = Vec::new();
        if let Some(st) = study_uid.map(str::trim).filter(|s| !s.is_empty()) {
            let safe = validate_sql_literal(st, "study_instance_uid")?;
            clauses.push(format!("study_instance_uid = '{safe}'"));
        }
        if let Some(m) = modality
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "ALL")
        {
            let safe = validate_sql_literal(m, "modality")?;
            clauses.push(format!("modality = '{safe}'"));
        }
        if let Some(pid) = patient_id.map(str::trim).filter(|s| !s.is_empty()) {
            let safe = validate_sql_literal(pid, "patient_id")?;
            clauses.push(format!("patient_id = '{safe}'"));
        }

        let mut scanner = dataset.scan();
        scanner.project(&Self::series_projection_for(&dataset))?;
        if !clauses.is_empty() {
            scanner.filter(&clauses.join(" AND "))?;
            scanner.prefilter(true);
        }
        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut rows = Self::extract_series_rows(&batches, None, false);
        rows.sort_by(|a, b| {
            a.study_instance_uid
                .cmp(&b.study_instance_uid)
                .then_with(|| a.series_number.cmp(&b.series_number))
                .then_with(|| a.series_instance_uid.cmp(&b.series_instance_uid))
        });
        Ok((resolved_version, rows))
    }

    /// Scans scalar metadata across `dicom_frames.lance` at an optional time-travel version with zero pixel I/O.
    pub async fn query_frame_cohort_at_version(
        &self,
        version: Option<u64>,
        study_uid: Option<&str>,
        series_uid: Option<&str>,
        modality: Option<&str>,
        limit: Option<usize>,
    ) -> Result<(u64, Vec<FrameCohortRow>), StoreError> {
        let Some(base_ds) = self.get_frames_dataset().await? else {
            if let Some(v) = version {
                return Err(StoreError::NotFound(format!(
                    "frames dataset version {v} not found"
                )));
            }
            return Ok((0, Vec::new()));
        };
        let frames_ds = Self::checkout_dataset_version(&base_ds, version, "frames").await?;
        let resolved_version = frames_ds.version().version;
        if frames_ds.count_rows(None).await? == 0 {
            return Ok((resolved_version, Vec::new()));
        }

        let mut clauses = Vec::new();
        if let Some(st) = study_uid.map(str::trim).filter(|s| !s.is_empty()) {
            let safe = validate_sql_literal(st, "study_instance_uid")?;
            clauses.push(format!("study_instance_uid = '{safe}'"));
        }
        if let Some(sr) = series_uid.map(str::trim).filter(|s| !s.is_empty()) {
            let safe = validate_sql_literal(sr, "series_instance_uid")?;
            clauses.push(format!("series_instance_uid = '{safe}'"));
        }

        let mut scanner = frames_ds.scan();
        scanner.project(&[
            "study_instance_uid",
            "series_instance_uid",
            "sop_instance_uid",
            "sop_class_uid",
            "instance_number",
            "frame_number",
            "slice_sort_index",
            "rows",
            "columns",
            "samples_per_pixel",
            "bits_allocated",
            "pixel_representation",
            "photometric_interpretation",
            "transfer_syntax_uid",
            "rescale_slope",
            "rescale_intercept",
            "window_center",
            "window_width",
            "slice_location",
            "slice_thickness",
            "pixel_spacing_row_mm",
            "pixel_spacing_col_mm",
            "ipp_x",
            "ipp_y",
            "ipp_z",
        ])?;
        if !clauses.is_empty() {
            scanner.filter(&clauses.join(" AND "))?;
            scanner.prefilter(true);
        }

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut rows = Vec::new();
        let mut seen_studies: HashSet<String> = HashSet::new();
        for batch in batches {
            let studies = batch["study_instance_uid"].as_string::<i32>();
            let series_col = batch["series_instance_uid"].as_string::<i32>();
            let sops = batch["sop_instance_uid"].as_string::<i32>();
            let classes = batch["sop_class_uid"].as_string::<i32>();
            let inst_nums = batch["instance_number"].as_primitive::<Int32Type>();
            let frame_nums = batch["frame_number"].as_primitive::<Int32Type>();
            let sort_idxs = batch["slice_sort_index"].as_primitive::<Int32Type>();
            let rows_col = batch["rows"].as_primitive::<Int32Type>();
            let cols_col = batch["columns"].as_primitive::<Int32Type>();
            let spp_col = batch["samples_per_pixel"].as_primitive::<Int32Type>();
            let bits_col = batch["bits_allocated"].as_primitive::<Int32Type>();
            let prep_col = batch["pixel_representation"].as_primitive::<Int32Type>();
            let photo_col = batch["photometric_interpretation"].as_string::<i32>();
            let ts_col = batch["transfer_syntax_uid"].as_string::<i32>();
            let slope_col = batch["rescale_slope"].as_primitive::<Float64Type>();
            let intercept_col = batch["rescale_intercept"].as_primitive::<Float64Type>();
            let wc_col = batch["window_center"].as_primitive::<Float64Type>();
            let ww_col = batch["window_width"].as_primitive::<Float64Type>();
            let loc_col = batch["slice_location"].as_primitive::<Float64Type>();
            let thick_col = batch["slice_thickness"].as_primitive::<Float64Type>();
            let psr_col = batch["pixel_spacing_row_mm"].as_primitive::<Float64Type>();
            let psc_col = batch["pixel_spacing_col_mm"].as_primitive::<Float64Type>();
            let ix_col = batch["ipp_x"].as_primitive::<Float64Type>();
            let iy_col = batch["ipp_y"].as_primitive::<Float64Type>();
            let iz_col = batch["ipp_z"].as_primitive::<Float64Type>();

            for i in 0..batch.num_rows() {
                let st = studies.value(i).to_string();
                seen_studies.insert(st.clone());
                rows.push(FrameCohortRow {
                    study_instance_uid: st,
                    series_instance_uid: series_col.value(i).to_string(),
                    sop_instance_uid: sops.value(i).to_string(),
                    sop_class_uid: classes.value(i).to_string(),
                    modality: String::new(),
                    patient_id: String::new(),
                    patient_name: String::new(),
                    study_date: String::new(),
                    series_description: String::new(),
                    instance_number: inst_nums.value(i),
                    frame_number: frame_nums.value(i),
                    slice_sort_index: sort_idxs.value(i),
                    rows: rows_col.value(i),
                    columns: cols_col.value(i),
                    samples_per_pixel: spp_col.value(i),
                    bits_allocated: bits_col.value(i),
                    pixel_representation: prep_col.value(i),
                    photometric_interpretation: photo_col.value(i).to_string(),
                    transfer_syntax_uid: ts_col.value(i).to_string(),
                    rescale_slope: slope_col.value(i),
                    rescale_intercept: intercept_col.value(i),
                    window_center: wc_col.value(i),
                    window_width: ww_col.value(i),
                    slice_location: loc_col.value(i),
                    slice_thickness: thick_col.value(i),
                    pixel_spacing_row_mm: psr_col.value(i),
                    pixel_spacing_col_mm: psc_col.value(i),
                    ipp_x: ix_col.value(i),
                    ipp_y: iy_col.value(i),
                    ipp_z: iz_col.value(i),
                });
            }
        }

        if let Some(series_ds) = self.get_series_dataset().await? {
            if !seen_studies.is_empty() {
                let in_list = seen_studies
                    .iter()
                    .filter_map(|uid| validate_sql_literal(uid, "study_instance_uid").ok())
                    .map(|safe| format!("'{safe}'"))
                    .collect::<Vec<_>>()
                    .join(",");
                let mut series_lookup: HashMap<(String, String), SeriesSummary> = HashMap::new();
                if !in_list.is_empty() {
                    let mut s_scan = series_ds.scan();
                    s_scan.project(&Self::series_projection_for(&series_ds))?;
                    s_scan.filter(&format!("study_instance_uid IN ({in_list})"))?;
                    let s_batches: Vec<RecordBatch> =
                        s_scan.try_into_stream().await?.try_collect().await?;
                    for row in Self::extract_series_rows(&s_batches, None, false) {
                        series_lookup.insert(
                            (row.study_instance_uid.clone(), row.series_instance_uid.clone()),
                            row,
                        );
                    }
                }
                for r in &mut rows {
                    if let Some(ser) = series_lookup
                        .get(&(r.study_instance_uid.clone(), r.series_instance_uid.clone()))
                    {
                        r.modality = ser.modality.clone();
                        r.patient_id = ser.patient_id.clone();
                        r.patient_name = ser.patient_name.clone();
                        r.study_date = ser.study_date.clone();
                        r.series_description = ser.series_description.clone();
                    }
                }
            }
        }

        if let Some(mod_filter) = modality
            .map(str::trim)
            .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("ALL"))
        {
            rows.retain(|r| r.modality.eq_ignore_ascii_case(mod_filter));
        }

        rows.sort_by(|a, b| {
            a.study_instance_uid
                .cmp(&b.study_instance_uid)
                .then_with(|| a.series_instance_uid.cmp(&b.series_instance_uid))
                .then_with(|| a.slice_sort_index.cmp(&b.slice_sort_index))
                .then_with(|| a.frame_number.cmp(&b.frame_number))
        });

        if let Some(lim) = limit {
            rows.truncate(lim.clamp(1, 100_000));
        }

        Ok((resolved_version, rows))
    }

    /// Queries DICOM instances across `dicom_frames.lance` with zero pixel blob I/O.
    pub async fn query_instances(
        &self,
        study_uid: Option<&str>,
        series_uid: Option<&str>,
        sop_uid: Option<&str>,
        sop_class_uid: Option<&str>,
        instance_number: Option<i32>,
    ) -> Result<Vec<InstanceSummary>, StoreError> {
        let Some(frames_ds) = self.get_frames_dataset().await? else {
            return Ok(Vec::new());
        };
        if frames_ds.count_rows(None).await? == 0 {
            return Ok(Vec::new());
        }

        let mut clauses = Vec::new();
        if let Some(st) = study_uid.map(str::trim).filter(|s| !s.is_empty()) {
            let safe = validate_sql_literal(st, "study_instance_uid")?;
            clauses.push(format!("study_instance_uid = '{safe}'"));
        }
        if let Some(sr) = series_uid.map(str::trim).filter(|s| !s.is_empty()) {
            let safe = validate_sql_literal(sr, "series_instance_uid")?;
            clauses.push(format!("series_instance_uid = '{safe}'"));
        }
        if let Some(sp) = sop_uid.map(str::trim).filter(|s| !s.is_empty()) {
            let safe = validate_sql_literal(sp, "sop_instance_uid")?;
            clauses.push(format!("sop_instance_uid = '{safe}'"));
        }
        if let Some(sc) = sop_class_uid.map(str::trim).filter(|s| !s.is_empty()) {
            let safe = validate_sql_literal(sc, "sop_class_uid")?;
            clauses.push(format!("sop_class_uid = '{safe}'"));
        }
        if let Some(inst) = instance_number {
            clauses.push(format!("instance_number = {inst}"));
        }

        let mut scanner = frames_ds.scan();
        scanner.project(&[
            "study_instance_uid",
            "series_instance_uid",
            "sop_instance_uid",
            "sop_class_uid",
            "instance_number",
            "rows",
            "columns",
            "transfer_syntax_uid",
        ])?;
        if !clauses.is_empty() {
            scanner.filter(&clauses.join(" AND "))?;
            scanner.prefilter(true);
        }

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut grouped: BTreeMap<(String, String, String), InstanceSummary> = BTreeMap::new();
        let mut seen_studies: HashSet<String> = HashSet::new();

        for batch in batches {
            let studies = batch["study_instance_uid"].as_string::<i32>();
            let series = batch["series_instance_uid"].as_string::<i32>();
            let sops = batch["sop_instance_uid"].as_string::<i32>();
            let classes = batch["sop_class_uid"].as_string::<i32>();
            let inst_nums = batch["instance_number"].as_primitive::<Int32Type>();
            let rows_col = batch["rows"].as_primitive::<Int32Type>();
            let cols_col = batch["columns"].as_primitive::<Int32Type>();
            let tses = batch["transfer_syntax_uid"].as_string::<i32>();

            for i in 0..batch.num_rows() {
                let st = studies.value(i).to_string();
                let sr = series.value(i).to_string();
                let sp = sops.value(i).to_string();
                seen_studies.insert(st.clone());

                let key = (st.clone(), sr.clone(), sp.clone());
                grouped
                    .entry(key)
                    .and_modify(|existing| {
                        existing.number_of_frames += 1;
                    })
                    .or_insert_with(|| InstanceSummary {
                        study_instance_uid: st,
                        series_instance_uid: sr,
                        sop_instance_uid: sp,
                        sop_class_uid: classes.value(i).to_string(),
                        instance_number: inst_nums.value(i),
                        number_of_frames: 1,
                        rows: rows_col.value(i),
                        columns: cols_col.value(i),
                        transfer_syntax_uid: tses.value(i).to_string(),
                        modality: String::new(),
                        series_number: 0,
                        series_description: String::new(),
                        patient_id: String::new(),
                        patient_name: String::new(),
                        accession_number: String::new(),
                        study_date: String::new(),
                        study_description: String::new(),
                    });
            }
        }

        if grouped.is_empty() {
            return Ok(Vec::new());
        }

        let mut series_lookup: HashMap<(String, String), SeriesSummary> = HashMap::new();
        if let Some(series_ds) = self.get_series_dataset().await? {
            let in_list = seen_studies
                .iter()
                .filter_map(|uid| validate_sql_literal(uid, "study_instance_uid").ok())
                .map(|safe| format!("'{safe}'"))
                .collect::<Vec<_>>()
                .join(",");
            let mut s_scan = series_ds.scan();
            s_scan.project(&Self::series_projection_for(&series_ds))?;
            if !in_list.is_empty() {
                s_scan.filter(&format!("study_instance_uid IN ({in_list})"))?;
            }
            let s_batches: Vec<RecordBatch> = s_scan.try_into_stream().await?.try_collect().await?;
            for row in Self::extract_series_rows(&s_batches, None, false) {
                series_lookup.insert(
                    (row.study_instance_uid.clone(), row.series_instance_uid.clone()),
                    row,
                );
            }
        }

        let mut out: Vec<InstanceSummary> = grouped
            .into_values()
            .map(|mut inst| {
                if let Some(ser) = series_lookup.get(&(
                    inst.study_instance_uid.clone(),
                    inst.series_instance_uid.clone(),
                )) {
                    inst.modality = ser.modality.clone();
                    inst.series_number = ser.series_number;
                    inst.series_description = ser.series_description.clone();
                    inst.patient_id = ser.patient_id.clone();
                    inst.patient_name = ser.patient_name.clone();
                    inst.accession_number = ser.accession_number.clone();
                    inst.study_date = ser.study_date.clone();
                    inst.study_description = ser.study_description.clone();
                }
                inst
            })
            .collect();

        out.sort_by(|a, b| {
            a.study_instance_uid
                .cmp(&b.study_instance_uid)
                .then_with(|| a.series_number.cmp(&b.series_number))
                .then_with(|| a.instance_number.cmp(&b.instance_number))
                .then_with(|| a.sop_instance_uid.cmp(&b.sop_instance_uid))
        });

        Ok(out)
    }

    /// Checks whether the given `SOPInstanceUID`s exist in `dicom_frames.lance` with zero pixel I/O.
    /// Returns a map of `sop_instance_uid -> sop_class_uid` for every committed instance found.
    pub async fn find_committed_sops(
        &self,
        sop_instance_uids: &[String],
    ) -> Result<HashMap<String, String>, StoreError> {
        let mut seen = HashSet::new();
        let mut unique_uids = Vec::new();
        for raw in sop_instance_uids {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                unique_uids.push(trimmed.to_string());
            }
        }
        if unique_uids.is_empty() {
            return Ok(HashMap::new());
        }

        let Some(frames_ds) = self.get_frames_dataset().await? else {
            return Ok(HashMap::new());
        };
        if frames_ds.count_rows(None).await? == 0 {
            return Ok(HashMap::new());
        }

        let mut found = HashMap::new();
        for chunk in unique_uids.chunks(256) {
            let mut quoted = Vec::with_capacity(chunk.len());
            for uid in chunk {
                let safe = validate_sql_literal(uid, "sop_instance_uid")?;
                quoted.push(format!("'{safe}'"));
            }
            let filter = format!("sop_instance_uid IN ({})", quoted.join(", "));
            let mut scanner = frames_ds.scan();
            scanner.project(&["sop_instance_uid", "sop_class_uid"])?;
            scanner.filter(&filter)?;
            scanner.prefilter(true);

            let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
            for batch in batches {
                let sops = batch["sop_instance_uid"].as_string::<i32>();
                let classes = batch["sop_class_uid"].as_string::<i32>();
                for i in 0..batch.num_rows() {
                    found
                        .entry(sops.value(i).to_string())
                        .or_insert_with(|| classes.value(i).to_string());
                }
            }
        }

        Ok(found)
    }

    pub async fn search_series_with_mode(
        &self,
        query: Option<&str>,
        modality: Option<&str>,
        patient_id: Option<&str>,
        limit: usize,
        mode: SearchMode,
    ) -> Result<Vec<StudySummary>, StoreError> {
        self.search_series_with_filters(query, &SearchFilters {
            modality,
            patient_id,
            ..Default::default()
        }, limit, mode).await
    }
    
    pub async fn search_series_with_filters(
        &self,
        query: Option<&str>,
        filters: &SearchFilters<'_>,
        limit: usize,
        mode: SearchMode,
    ) -> Result<Vec<StudySummary>, StoreError> {
        Box::pin(self.search_series_with_filters_inner(query, filters, limit, mode)).await
    }

    async fn search_series_with_filters_inner(
        &self,
        query: Option<&str>,
        filters: &SearchFilters<'_>,
        limit: usize,
        mode: SearchMode,
    ) -> Result<Vec<StudySummary>, StoreError> {
        let Some(dataset) = self.get_series_dataset().await? else {
            return Ok(Vec::new());
        };
        if dataset.count_rows(None).await? == 0 {
            return Ok(Vec::new());
        }

        let filter = Self::build_series_filter(filters)?;
        if filters
            .tag
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
            && dataset.schema().field("cohort_tags").is_none()
        {
            return Ok(Vec::new());
        }
        let schema = dataset.schema();
        for (active, col) in [
            (
                filters
                    .manufacturer
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("ALL")),
                "manufacturer",
            ),
            (
                filters
                    .institution
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("ALL")),
                "institution_name",
            ),
            (
                filters
                    .protocol
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("ALL")),
                "protocol_name",
            ),
            (
                filters
                    .kernel
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("ALL")),
                "convolution_kernel",
            ),
            (filters.max_slice_thickness_mm.is_some(), "slice_thickness_mm"),
            (filters.max_ctdi_vol.is_some(), "ctdi_vol"),
        ] {
            if active && schema.field(col).is_none() {
                return Ok(Vec::new());
            }
        }
        let limit_clamped = limit.max(1);
        let clean_query = query.map(str::trim).filter(|s| !s.is_empty());

        let flat = match (clean_query, mode) {
            (None, _) => {
                let mut scanner = dataset.scan();
                scanner.project(&Self::series_projection_for(&dataset))?;
                if let Some(clause) = filter.as_deref() {
                    scanner.filter(clause)?;
                    scanner.prefilter(true);
                }
                scanner.limit(Some(limit_clamped as i64), None)?;
                let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
                Self::extract_series_rows(&batches, None, false)
            }
            (Some(q), SearchMode::Bm25) => {
                self.scan_bm25_series(&dataset, q, filter.as_deref(), limit_clamped)
                    .await?
            }
            (Some(q), SearchMode::Vector) => {
                let hits = self
                    .scan_vector_series(&dataset, q, filter.as_deref(), limit_clamped)
                    .await?;
                hits.into_iter()
                    .filter(|s| s.score.unwrap_or(0.0) >= 0.10)
                    .collect()
            }
            (Some(q), SearchMode::Hybrid) => {
                let candidate_k = (limit_clamped * 2).max(16);
                let bm25_hits = self
                    .scan_bm25_series(&dataset, q, filter.as_deref(), candidate_k)
                    .await?;
                let vec_min_sim = if bm25_hits.is_empty() { 0.10 } else { 0.14 };
                let vec_hits: Vec<SeriesSummary> = self
                    .scan_vector_series(&dataset, q, filter.as_deref(), candidate_k)
                    .await?
                    .into_iter()
                    .filter(|s| s.score.unwrap_or(0.0) >= vec_min_sim)
                    .collect();

                let mut by_uid: HashMap<String, SeriesSummary> = HashMap::new();
                let mut bm25_ids = Vec::with_capacity(bm25_hits.len());
                for hit in bm25_hits {
                    bm25_ids.push(hit.series_instance_uid.clone());
                    by_uid.entry(hit.series_instance_uid.clone()).or_insert(hit);
                }
                let mut vec_ids = Vec::with_capacity(vec_hits.len());
                for hit in vec_hits {
                    vec_ids.push(hit.series_instance_uid.clone());
                    by_uid.entry(hit.series_instance_uid.clone()).or_insert(hit);
                }

                let fused = rrf_fuse(&bm25_ids, &vec_ids, 60.0);
                let mut merged = Vec::with_capacity(fused.len().min(limit_clamped));
                for (uid, score) in fused.into_iter().take(limit_clamped) {
                    if let Some(mut summary) = by_uid.remove(&uid) {
                        summary.score = Some(score);
                        merged.push(summary);
                    }
                }
                merged
            }
        };

        Ok(Self::group_studies(flat))
    }

    pub async fn get_series_thumbnail(
        &self,
        study_uid: &str,
        series_uid: &str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(dataset) = self.get_series_dataset().await? else {
            return Ok(None);
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_series = validate_sql_literal(series_uid, "series_instance_uid")?;

        let mut scanner = dataset.scan();
        scanner.project(&["thumbnail_png"])?;
        scanner.filter(&format!(
            "study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_series}'"
        ))?;
        scanner.limit(Some(1), None)?;

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        for batch in batches {
            let thumbs = batch["thumbnail_png"].as_binary::<i32>();
            if batch.num_rows() > 0 && !thumbs.is_null(0) {
                return Ok(Some(thumbs.value(0).to_vec()));
            }
        }
        Ok(None)
    }

    /// Returns PS3.18 WADO-RS metadata JSON objects for every SOP instance in a study
    /// with zero `pixel_frame_blob` I/O.
    fn inject_wado_bulkdata_uri(
        val: &mut serde_json::Value,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
        rows: i32,
        bits_allocated: i32,
    ) {
        if rows <= 0 {
            return;
        }
        if let Some(obj) = val.as_object_mut() {
            let vr = if bits_allocated > 8 { "OW" } else { "OB" };
            obj.insert(
                "7FE00010".to_string(),
                serde_json::json!({
                    "vr": vr,
                    "BulkDataURI": format!(
                        "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/bulkdata/7FE00010"
                    ),
                }),
            );
        }
    }

    pub async fn get_study_wado_metadata(
        &self,
        study_uid: &str,
    ) -> Result<Vec<serde_json::Value>, StoreError> {
        let Some(dataset) = self.get_frames_dataset().await? else {
            return Ok(Vec::new());
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;

        let mut scanner = dataset.scan();
        // Deliberately project ONLY scalar/JSON metadata columns — zero pixel_frame_blob I/O.
        scanner.project(&[
            "series_instance_uid",
            "sop_instance_uid",
            "frame_number",
            "slice_sort_index",
            "rows",
            "bits_allocated",
            "dicom_json_header",
        ])?;
        scanner.filter(&format!("study_instance_uid = '{safe_study}'"))?;

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut rows: Vec<(String, i32, i32, String, i32, i32, String)> = Vec::new();
        for batch in batches {
            let series_uids = batch["series_instance_uid"].as_string::<i32>();
            let sops = batch["sop_instance_uid"].as_string::<i32>();
            let frames = batch["frame_number"].as_primitive::<Int32Type>();
            let sorts = batch["slice_sort_index"].as_primitive::<Int32Type>();
            let rows_col = batch["rows"].as_primitive::<Int32Type>();
            let bits_col = batch["bits_allocated"].as_primitive::<Int32Type>();
            let jsons = batch["dicom_json_header"].as_string::<i32>();
            for i in 0..batch.num_rows() {
                rows.push((
                    series_uids.value(i).to_string(),
                    sops_sort_key(sorts.value(i)),
                    frames.value(i),
                    sops.value(i).to_string(),
                    rows_col.value(i),
                    bits_col.value(i),
                    jsons.value(i).to_string(),
                ));
            }
        }

        rows.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.3.cmp(&b.3))
        });
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (series_uid, _, _, sop, img_rows, bits_allocated, json_str) in rows {
            if seen.insert((series_uid.clone(), sop.clone())) {
                let mut val: serde_json::Value = serde_json::from_str(&json_str)?;
                Self::inject_wado_bulkdata_uri(
                    &mut val,
                    study_uid,
                    &series_uid,
                    &sop,
                    img_rows,
                    bits_allocated,
                );
                out.push(val);
            }
        }
        Ok(out)
    }

    pub async fn get_series_wado_metadata(
        &self,
        study_uid: &str,
        series_uid: &str,
    ) -> Result<Vec<serde_json::Value>, StoreError> {
        let Some(dataset) = self.get_frames_dataset().await? else {
            return Ok(Vec::new());
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_series = validate_sql_literal(series_uid, "series_instance_uid")?;

        let mut scanner = dataset.scan();
        // Deliberately project ONLY scalar/JSON metadata columns — zero pixel_frame_blob I/O.
        scanner.project(&[
            "sop_instance_uid",
            "frame_number",
            "slice_sort_index",
            "rows",
            "bits_allocated",
            "dicom_json_header",
        ])?;
        scanner.filter(&format!(
            "study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_series}'"
        ))?;

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut rows: Vec<(i32, i32, String, i32, i32, String)> = Vec::new();
        for batch in batches {
            let sops = batch["sop_instance_uid"].as_string::<i32>();
            let frames = batch["frame_number"].as_primitive::<Int32Type>();
            let sorts = batch["slice_sort_index"].as_primitive::<Int32Type>();
            let rows_col = batch["rows"].as_primitive::<Int32Type>();
            let bits_col = batch["bits_allocated"].as_primitive::<Int32Type>();
            let jsons = batch["dicom_json_header"].as_string::<i32>();
            for i in 0..batch.num_rows() {
                rows.push((
                    sops_sort_key(sorts.value(i)),
                    frames.value(i),
                    sops.value(i).to_string(),
                    rows_col.value(i),
                    bits_col.value(i),
                    jsons.value(i).to_string(),
                ));
            }
        }

        rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (_, _, sop, img_rows, bits_allocated, json_str) in rows {
            if seen.insert(sop.clone()) {
                let mut val: serde_json::Value = serde_json::from_str(&json_str)?;
                Self::inject_wado_bulkdata_uri(
                    &mut val,
                    study_uid,
                    series_uid,
                    &sop,
                    img_rows,
                    bits_allocated,
                );
                out.push(val);
            }
        }
        Ok(out)
    }

    /// Returns the single-element PS3.18 WADO-RS metadata JSON array for a SOP instance
    /// with zero `pixel_frame_blob` I/O.
    pub async fn get_instance_wado_metadata(
        &self,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
    ) -> Result<Vec<serde_json::Value>, StoreError> {
        let Some(dataset) = self.get_frames_dataset().await? else {
            return Ok(Vec::new());
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_series = validate_sql_literal(series_uid, "series_instance_uid")?;
        let safe_sop = validate_sql_literal(sop_uid, "sop_instance_uid")?;

        let mut scanner = dataset.scan();
        // Deliberately project ONLY scalar/JSON metadata columns — zero pixel_frame_blob I/O.
        scanner.project(&["frame_number", "rows", "bits_allocated", "dicom_json_header"])?;
        scanner.filter(&format!(
            "study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_series}' AND sop_instance_uid = '{safe_sop}'"
        ))?;

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut best: Option<(i32, i32, i32, String)> = None;
        for batch in batches {
            let frames = batch["frame_number"].as_primitive::<Int32Type>();
            let rows_col = batch["rows"].as_primitive::<Int32Type>();
            let bits_col = batch["bits_allocated"].as_primitive::<Int32Type>();
            let jsons = batch["dicom_json_header"].as_string::<i32>();
            for i in 0..batch.num_rows() {
                let frame_no = frames.value(i);
                let replace = best.as_ref().is_none_or(|(prev, _, _, _)| frame_no < *prev);
                if replace {
                    best = Some((
                        frame_no,
                        rows_col.value(i),
                        bits_col.value(i),
                        jsons.value(i).to_string(),
                    ));
                }
            }
        }
        match best {
            Some((_, img_rows, bits_allocated, json_str)) => {
                let mut val: serde_json::Value = serde_json::from_str(&json_str)?;
                Self::inject_wado_bulkdata_uri(
                    &mut val,
                    study_uid,
                    series_uid,
                    sop_uid,
                    img_rows,
                    bits_allocated,
                );
                Ok(vec![val])
            }
            None => Ok(Vec::new()),
        }
    }

    pub async fn get_series_frame_descriptors(
        &self,
        study_uid: &str,
        series_uid: &str,
    ) -> Result<Vec<FrameDescriptor>, StoreError> {
        let Some(dataset) = self.get_frames_dataset().await? else {
            return Ok(Vec::new());
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_series = validate_sql_literal(series_uid, "series_instance_uid")?;

        let mut scanner = dataset.scan();
        scanner.project(&[
            "sop_instance_uid",
            "sop_class_uid",
            "instance_number",
            "frame_number",
            "slice_sort_index",
            "rows",
            "columns",
            "window_center",
            "window_width",
            "slice_location",
            "ipp_z",
            "transfer_syntax_uid",
        ])?;
        scanner.filter(&format!(
            "study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_series}'"
        ))?;

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut out = Vec::new();
        for batch in batches {
            let sops = batch["sop_instance_uid"].as_string::<i32>();
            let classes = batch["sop_class_uid"].as_string::<i32>();
            let inst_nums = batch["instance_number"].as_primitive::<Int32Type>();
            let frame_nums = batch["frame_number"].as_primitive::<Int32Type>();
            let sort_idxs = batch["slice_sort_index"].as_primitive::<Int32Type>();
            let rows = batch["rows"].as_primitive::<Int32Type>();
            let cols = batch["columns"].as_primitive::<Int32Type>();
            let wcs = batch["window_center"].as_primitive::<Float64Type>();
            let wws = batch["window_width"].as_primitive::<Float64Type>();
            let locs = batch["slice_location"].as_primitive::<Float64Type>();
            let ipp_zs = batch["ipp_z"].as_primitive::<Float64Type>();
            let tses = batch["transfer_syntax_uid"].as_string::<i32>();

            for i in 0..batch.num_rows() {
                out.push(FrameDescriptor {
                    sop_instance_uid: sops.value(i).to_string(),
                    sop_class_uid: classes.value(i).to_string(),
                    instance_number: inst_nums.value(i),
                    frame_number: frame_nums.value(i),
                    slice_sort_index: sort_idxs.value(i),
                    rows: rows.value(i),
                    columns: cols.value(i),
                    window_center: wcs.value(i),
                    window_width: wws.value(i),
                    slice_location: locs.value(i),
                    ipp_z: ipp_zs.value(i),
                    transfer_syntax_uid: tses.value(i).to_string(),
                });
            }
        }

        out.sort_by(|a, b| {
            a.slice_sort_index
                .cmp(&b.slice_sort_index)
                .then_with(|| a.frame_number.cmp(&b.frame_number))
        });
        Ok(out)
    }

    async fn read_unique_frame_blobs(
        dataset: &Arc<Dataset>,
        sop_label: &str,
        unique_row_ids: &[u64],
        byte_range: Option<&Range<u64>>,
    ) -> Result<HashMap<u64, (String, u64, Vec<u8>)>, StoreError> {
        let blobs = dataset.take_blobs(unique_row_ids, "pixel_frame_blob").await?;
        let mut cached_payloads: HashMap<u64, (String, u64, Vec<u8>)> = HashMap::new();
        for (&rid, blob_opt) in unique_row_ids.iter().zip(blobs) {
            let blob = blob_opt.ok_or_else(|| {
                StoreError::NotFound(format!("null pixel blob for {sop_label} row {rid}"))
            })?;
            let total_blob_size = blob.size();
            let blob_kind = format_blob_kind(blob.kind()).to_string();
            let bytes = match byte_range {
                Some(r) => {
                    let clamped_end = r.end.min(total_blob_size);
                    if r.start >= clamped_end {
                        Vec::new()
                    } else {
                        blob.read_range(r.start..clamped_end).await?.to_vec()
                    }
                }
                None => blob.read().await?.to_vec(),
            };
            cached_payloads.insert(rid, (blob_kind, total_blob_size, bytes));
        }
        Ok(cached_payloads)
    }

    /// Resolves frame row IDs and pixel metadata without reading any pixel blob payloads.
    pub async fn resolve_frame_handles(
        &self,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
        frame_numbers: &[i32],
    ) -> Result<(Arc<Dataset>, Vec<ResolvedFrameHandle>), StoreError> {
        let Some(dataset) = self.get_frames_dataset().await? else {
            return Err(StoreError::NotFound("frames dataset does not exist".to_string()));
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_series = validate_sql_literal(series_uid, "series_instance_uid")?;
        let safe_sop = validate_sql_literal(sop_uid, "sop_instance_uid")?;

        if frame_numbers.is_empty() {
            return Err(StoreError::InvalidInput("empty frame list".to_string()));
        }
        let mut unique_frames = Vec::new();
        let mut seen_frames = HashSet::new();
        for &n in frame_numbers {
            if seen_frames.insert(n) {
                unique_frames.push(n);
            }
        }
        let in_list = unique_frames
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");

        let mut scanner = dataset.scan();
        scanner.project(&[
            "frame_number",
            "transfer_syntax_uid",
            "rows",
            "columns",
            "samples_per_pixel",
            "bits_allocated",
            "pixel_representation",
        ])?;
        scanner.with_row_id();
        scanner.filter(&format!(
            "study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_series}' AND sop_instance_uid = '{safe_sop}' AND frame_number IN ({in_list})"
        ))?;

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut by_frame: HashMap<i32, ResolvedFrameHandle> = HashMap::new();
        for batch in batches {
            let row_ids = batch[ROW_ID].as_primitive::<UInt64Type>();
            let fnums = batch["frame_number"].as_primitive::<Int32Type>();
            let tses = batch["transfer_syntax_uid"].as_string::<i32>();
            let rows_col = batch["rows"].as_primitive::<Int32Type>();
            let cols_col = batch["columns"].as_primitive::<Int32Type>();
            let spp_col = batch["samples_per_pixel"].as_primitive::<Int32Type>();
            let bits_col = batch["bits_allocated"].as_primitive::<Int32Type>();
            let rep_col = batch["pixel_representation"].as_primitive::<Int32Type>();
            for i in 0..batch.num_rows() {
                let fnum = fnums.value(i);
                by_frame.insert(
                    fnum,
                    ResolvedFrameHandle {
                        frame_number: fnum,
                        row_id: row_ids.value(i),
                        transfer_syntax_uid: tses.value(i).to_string(),
                        rows: rows_col.value(i),
                        columns: cols_col.value(i),
                        samples_per_pixel: spp_col.value(i),
                        bits_allocated: bits_col.value(i),
                        pixel_representation: rep_col.value(i),
                    },
                );
            }
        }

        let mut handles = Vec::with_capacity(frame_numbers.len());
        for &fnum in frame_numbers {
            let handle = by_frame.get(&fnum).cloned().ok_or_else(|| {
                StoreError::NotFound(format!("frame {fnum} not found for {sop_uid}"))
            })?;
            handles.push(handle);
        }

        Ok((dataset, handles))
    }

    /// Reads raw pixel byte buffers for a chunk of resolved frame handles in order.
    pub async fn read_resolved_frame_chunk(
        dataset: &Arc<Dataset>,
        sop_label: &str,
        handles: &[ResolvedFrameHandle],
        byte_range: Option<&Range<u64>>,
    ) -> Result<Vec<Vec<u8>>, StoreError> {
        let mut unique_row_ids = Vec::with_capacity(handles.len());
        let mut counts: HashMap<u64, usize> = HashMap::with_capacity(handles.len());
        for h in handles {
            let cnt = counts.entry(h.row_id).or_insert(0);
            if *cnt == 0 {
                unique_row_ids.push(h.row_id);
            }
            *cnt += 1;
        }

        let mut cached_payloads =
            Self::read_unique_frame_blobs(dataset, sop_label, &unique_row_ids, byte_range).await?;

        let mut out = Vec::with_capacity(handles.len());
        for h in handles {
            let rem = counts.get_mut(&h.row_id).expect("row id count exists");
            *rem -= 1;
            let bytes = if *rem == 0 {
                cached_payloads
                    .remove(&h.row_id)
                    .ok_or_else(|| {
                        StoreError::NotFound(format!("missing blob cache for row {}", h.row_id))
                    })?
                    .2
            } else {
                cached_payloads
                    .get(&h.row_id)
                    .ok_or_else(|| {
                        StoreError::NotFound(format!("missing blob cache for row {}", h.row_id))
                    })?
                    .2
                    .clone()
            };
            out.push(bytes);
        }

        Ok(out)
    }

    /// Resolves instance metadata and ordered frame row IDs for streaming WADO-RS Part-10 retrieve and DIMSE `C-GET`.
    pub async fn resolve_instance_handles(
        &self,
        study_uid: &str,
        series_uid: Option<&str>,
        sop_uid: Option<&str>,
    ) -> Result<(Arc<Dataset>, Vec<ResolvedInstanceHandle>), StoreError> {
        let Some(dataset) = self.get_frames_dataset().await? else {
            return Err(StoreError::NotFound(
                "frames dataset does not exist".to_string(),
            ));
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let mut clauses = vec![format!("study_instance_uid = '{safe_study}'")];
        if let Some(series) = series_uid.map(str::trim).filter(|s| !s.is_empty()) {
            let safe_series = validate_sql_literal(series, "series_instance_uid")?;
            clauses.push(format!("series_instance_uid = '{safe_series}'"));
        }
        if let Some(sop) = sop_uid.map(str::trim).filter(|s| !s.is_empty()) {
            let safe_sop = validate_sql_literal(sop, "sop_instance_uid")?;
            clauses.push(format!("sop_instance_uid = '{safe_sop}'"));
        }

        let mut scanner = dataset.scan();
        scanner.project(&[
            "study_instance_uid",
            "series_instance_uid",
            "sop_instance_uid",
            "sop_class_uid",
            "instance_number",
            "frame_number",
            "slice_sort_index",
            "rows",
            "columns",
            "samples_per_pixel",
            "bits_allocated",
            "dicom_json_header",
        ])?;
        scanner.with_row_id();
        scanner.filter(&clauses.join(" AND "))?;
        scanner.prefilter(true);

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut grouped: BTreeMap<(String, String), ResolvedInstanceHandle> = BTreeMap::new();

        for batch in batches {
            let row_ids = batch[ROW_ID].as_primitive::<UInt64Type>();
            let studies = batch["study_instance_uid"].as_string::<i32>();
            let series_col = batch["series_instance_uid"].as_string::<i32>();
            let sops = batch["sop_instance_uid"].as_string::<i32>();
            let classes = batch["sop_class_uid"].as_string::<i32>();
            let inst_nums = batch["instance_number"].as_primitive::<Int32Type>();
            let frame_nums = batch["frame_number"].as_primitive::<Int32Type>();
            let sort_idxs = batch["slice_sort_index"].as_primitive::<Int32Type>();
            let rows_col = batch["rows"].as_primitive::<Int32Type>();
            let cols_col = batch["columns"].as_primitive::<Int32Type>();
            let spp_col = batch["samples_per_pixel"].as_primitive::<Int32Type>();
            let bits_col = batch["bits_allocated"].as_primitive::<Int32Type>();
            let jsons = batch["dicom_json_header"].as_string::<i32>();

            for i in 0..batch.num_rows() {
                let st = studies.value(i).to_string();
                let sr = series_col.value(i).to_string();
                let sp = sops.value(i).to_string();
                let rid = row_ids.value(i);
                let fnum = frame_nums.value(i);
                let sort_idx = sort_idxs.value(i);

                grouped
                    .entry((sr.clone(), sp.clone()))
                    .and_modify(|inst| {
                        inst.slice_sort_index = inst.slice_sort_index.min(sort_idx);
                        inst.frame_row_ids.push((fnum, rid));
                    })
                    .or_insert_with(|| ResolvedInstanceHandle {
                        study_instance_uid: st,
                        series_instance_uid: sr,
                        sop_instance_uid: sp,
                        sop_class_uid: classes.value(i).to_string(),
                        instance_number: inst_nums.value(i),
                        slice_sort_index: sort_idx,
                        rows: rows_col.value(i),
                        columns: cols_col.value(i),
                        samples_per_pixel: spp_col.value(i),
                        bits_allocated: bits_col.value(i),
                        dicom_json_header: jsons.value(i).to_string(),
                        frame_row_ids: vec![(fnum, rid)],
                    });
            }
        }

        if grouped.is_empty() {
            return Err(StoreError::NotFound(format!(
                "no stored instances found for study {study_uid}"
            )));
        }

        let mut handles: Vec<ResolvedInstanceHandle> = grouped.into_values().collect();
        for inst in &mut handles {
            inst.frame_row_ids.sort_by_key(|&(fnum, _)| fnum);
        }
        handles.sort_by(|a, b| {
            a.series_instance_uid
                .cmp(&b.series_instance_uid)
                .then_with(|| a.slice_sort_index.cmp(&b.slice_sort_index))
                .then_with(|| a.instance_number.cmp(&b.instance_number))
                .then_with(|| a.sop_instance_uid.cmp(&b.sop_instance_uid))
        });

        Ok((dataset, handles))
    }

    /// Reads an instance's decoded frames from Lance Blob V2 in frame order for Part-10 / `C-STORE` reconstruction.
    pub async fn read_resolved_instance(
        dataset: &Arc<Dataset>,
        handle: &ResolvedInstanceHandle,
    ) -> Result<InstanceReconstructionInput, StoreError> {
        let mut unique_row_ids = Vec::with_capacity(handle.frame_row_ids.len());
        let mut seen = HashSet::with_capacity(handle.frame_row_ids.len());
        for &(_, rid) in &handle.frame_row_ids {
            if seen.insert(rid) {
                unique_row_ids.push(rid);
            }
        }
        let mut blobs = Self::read_unique_frame_blobs(
            dataset,
            &handle.sop_instance_uid,
            &unique_row_ids,
            None,
        )
        .await?;

        let mut frames = Vec::with_capacity(handle.frame_row_ids.len());
        let mut counts: HashMap<u64, usize> = HashMap::with_capacity(unique_row_ids.len());
        for &(_, rid) in &handle.frame_row_ids {
            *counts.entry(rid).or_insert(0) += 1;
        }
        for &(_, rid) in &handle.frame_row_ids {
            let rem = counts.get_mut(&rid).expect("row count exists");
            *rem -= 1;
            let bytes = if *rem == 0 {
                blobs
                    .remove(&rid)
                    .ok_or_else(|| StoreError::NotFound(format!("missing blob for row {rid}")))?
                    .2
            } else {
                blobs
                    .get(&rid)
                    .ok_or_else(|| StoreError::NotFound(format!("missing blob for row {rid}")))?
                    .2
                    .clone()
            };
            frames.push(bytes);
        }

        Ok(InstanceReconstructionInput {
            sop_class_uid: handle.sop_class_uid.clone(),
            sop_instance_uid: handle.sop_instance_uid.clone(),
            dicom_json_header: handle.dicom_json_header.clone(),
            rows: handle.rows,
            columns: handle.columns,
            samples_per_pixel: handle.samples_per_pixel,
            bits_allocated: handle.bits_allocated,
            frames,
        })
    }

    pub async fn read_frame_blobs(
        &self,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
        frame_numbers: &[i32],
        byte_range: Option<Range<u64>>,
    ) -> Result<Vec<FrameBlobPayload>, StoreError> {
        let (dataset, handles) = self
            .resolve_frame_handles(study_uid, series_uid, sop_uid, frame_numbers)
            .await?;

        let mut unique_row_ids = Vec::with_capacity(handles.len());
        let mut counts: HashMap<u64, usize> = HashMap::with_capacity(handles.len());
        for h in &handles {
            let cnt = counts.entry(h.row_id).or_insert(0);
            if *cnt == 0 {
                unique_row_ids.push(h.row_id);
            }
            *cnt += 1;
        }

        let mut cached_payloads = Self::read_unique_frame_blobs(
            &dataset,
            sop_uid,
            &unique_row_ids,
            byte_range.as_ref(),
        )
        .await?;

        let mut results = Vec::with_capacity(handles.len());
        for h in handles {
            let rem = counts.get_mut(&h.row_id).expect("row id count exists");
            *rem -= 1;
            let (blob_kind, total_blob_size, bytes) = if *rem == 0 {
                cached_payloads.remove(&h.row_id).ok_or_else(|| {
                    StoreError::NotFound(format!("missing blob cache for row {}", h.row_id))
                })?
            } else {
                cached_payloads
                    .get(&h.row_id)
                    .cloned()
                    .ok_or_else(|| {
                        StoreError::NotFound(format!("missing blob cache for row {}", h.row_id))
                    })?
            };
            results.push(FrameBlobPayload {
                frame_number: h.frame_number,
                transfer_syntax_uid: h.transfer_syntax_uid,
                rows: h.rows,
                columns: h.columns,
                samples_per_pixel: h.samples_per_pixel,
                bits_allocated: h.bits_allocated,
                blob_kind,
                total_blob_size,
                bytes,
            });
        }

        Ok(results)
    }

    pub async fn read_frames_for_render(
        &self,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
        frame_numbers: &[i32],
    ) -> Result<Vec<RenderedFrameBlob>, StoreError> {
        let Some(dataset) = self.get_frames_dataset().await? else {
            return Err(StoreError::NotFound("frames dataset does not exist".to_string()));
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_series = validate_sql_literal(series_uid, "series_instance_uid")?;
        let safe_sop = validate_sql_literal(sop_uid, "sop_instance_uid")?;

        if frame_numbers.is_empty() {
            return Err(StoreError::InvalidInput("empty frame list".to_string()));
        }
        let mut unique_frames = Vec::new();
        let mut seen_frames = HashSet::new();
        for &n in frame_numbers {
            if seen_frames.insert(n) {
                unique_frames.push(n);
            }
        }
        let in_list = unique_frames
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");

        let mut scanner = dataset.scan();
        scanner.project(&[
            "frame_number",
            "rows",
            "columns",
            "samples_per_pixel",
            "bits_allocated",
            "pixel_representation",
            "photometric_interpretation",
            "rescale_slope",
            "rescale_intercept",
            "window_center",
            "window_width",
        ])?;
        scanner.with_row_id();
        scanner.filter(&format!(
            "study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_series}' AND sop_instance_uid = '{safe_sop}' AND frame_number IN ({in_list})"
        ))?;

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut by_frame: HashMap<i32, (u64, RenderedFrameBlob)> = HashMap::new();
        for batch in batches {
            let row_ids = batch[ROW_ID].as_primitive::<UInt64Type>();
            let fnums = batch["frame_number"].as_primitive::<Int32Type>();
            let rows_col = batch["rows"].as_primitive::<Int32Type>();
            let cols_col = batch["columns"].as_primitive::<Int32Type>();
            let spp_col = batch["samples_per_pixel"].as_primitive::<Int32Type>();
            let bits_col = batch["bits_allocated"].as_primitive::<Int32Type>();
            let rep_col = batch["pixel_representation"].as_primitive::<Int32Type>();
            let photo_col = batch["photometric_interpretation"].as_string::<i32>();
            let slope_col = batch["rescale_slope"].as_primitive::<Float64Type>();
            let int_col = batch["rescale_intercept"].as_primitive::<Float64Type>();
            let wc_col = batch["window_center"].as_primitive::<Float64Type>();
            let ww_col = batch["window_width"].as_primitive::<Float64Type>();
            for i in 0..batch.num_rows() {
                let fnum = fnums.value(i);
                by_frame.insert(
                    fnum,
                    (
                        row_ids.value(i),
                        RenderedFrameBlob {
                            frame_number: fnum,
                            rows: rows_col.value(i),
                            columns: cols_col.value(i),
                            samples_per_pixel: spp_col.value(i),
                            bits_allocated: bits_col.value(i),
                            pixel_representation: rep_col.value(i),
                            photometric_interpretation: photo_col.value(i).to_string(),
                            rescale_slope: slope_col.value(i),
                            rescale_intercept: int_col.value(i),
                            window_center: wc_col.value(i),
                            window_width: ww_col.value(i),
                            bytes: Vec::new(),
                        },
                    ),
                );
            }
        }

        let mut requested = Vec::with_capacity(frame_numbers.len());
        let mut unique_row_ids = Vec::new();
        let mut seen_rids = HashSet::new();
        for &fnum in frame_numbers {
            let (rid, meta) = by_frame
                .get(&fnum)
                .ok_or_else(|| StoreError::NotFound(format!("frame {fnum} not found for {sop_uid}")))?;
            requested.push((*rid, meta.clone()));
            if seen_rids.insert(*rid) {
                unique_row_ids.push(*rid);
            }
        }

        let cached_payloads =
            Self::read_unique_frame_blobs(&dataset, sop_uid, &unique_row_ids, None).await?;

        let mut results = Vec::with_capacity(requested.len());
        for (rid, mut meta) in requested {
            let (_, _, bytes) = cached_payloads
                .get(&rid)
                .ok_or_else(|| StoreError::NotFound(format!("missing blob cache for row {rid}")))?;
            meta.bytes = bytes.clone();
            results.push(meta);
        }

        Ok(results)
    }

    /// Loads ordered grayscale slices and pixel buffers for NIfTI-1 volume export or SEG alignment.
    pub async fn read_series_volume_for_nifti(
        &self,
        study_uid: &str,
        series_uid: &str,
    ) -> Result<(SeriesSummary, Vec<NiftiSliceInput>), StoreError> {
        let series = self
            .get_series_summary(study_uid, series_uid)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("series not found: {study_uid}/{series_uid}")))?;

        if series.modality.eq_ignore_ascii_case("SR") || series.frame_count <= 0 {
            return Err(StoreError::InvalidInput(format!(
                "series {series_uid} (modality {}) has no volumetric pixel frames",
                series.modality
            )));
        }

        let Some(dataset) = self.get_frames_dataset().await? else {
            return Err(StoreError::NotFound("frames dataset does not exist".to_string()));
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_series = validate_sql_literal(series_uid, "series_instance_uid")?;

        let mut scanner = dataset.scan();
        scanner.project(&[
            "sop_instance_uid",
            "sop_class_uid",
            "instance_number",
            "frame_number",
            "slice_sort_index",
            "rows",
            "columns",
            "samples_per_pixel",
            "bits_allocated",
            "pixel_representation",
            "rescale_slope",
            "rescale_intercept",
            "pixel_spacing_row_mm",
            "pixel_spacing_col_mm",
            "slice_thickness",
            "ipp_x",
            "ipp_y",
            "ipp_z",
            "iop",
        ])?;
        scanner.with_row_id();
        scanner.filter(&format!(
            "study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_series}'"
        ))?;

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        let mut items: Vec<(i32, i32, i32, u64, NiftiSliceInput)> = Vec::new();
        for batch in batches {
            let row_ids = batch[ROW_ID].as_primitive::<UInt64Type>();
            let sops = batch["sop_instance_uid"].as_string::<i32>();
            let classes = batch["sop_class_uid"].as_string::<i32>();
            let inst_nums = batch["instance_number"].as_primitive::<Int32Type>();
            let frame_nums = batch["frame_number"].as_primitive::<Int32Type>();
            let sort_idxs = batch["slice_sort_index"].as_primitive::<Int32Type>();
            let rows_col = batch["rows"].as_primitive::<Int32Type>();
            let cols_col = batch["columns"].as_primitive::<Int32Type>();
            let spp_col = batch["samples_per_pixel"].as_primitive::<Int32Type>();
            let bits_col = batch["bits_allocated"].as_primitive::<Int32Type>();
            let rep_col = batch["pixel_representation"].as_primitive::<Int32Type>();
            let slope_col = batch["rescale_slope"].as_primitive::<Float64Type>();
            let inter_col = batch["rescale_intercept"].as_primitive::<Float64Type>();
            let ps_r_col = batch["pixel_spacing_row_mm"].as_primitive::<Float64Type>();
            let ps_c_col = batch["pixel_spacing_col_mm"].as_primitive::<Float64Type>();
            let sthick_col = batch["slice_thickness"].as_primitive::<Float64Type>();
            let ix_col = batch["ipp_x"].as_primitive::<Float64Type>();
            let iy_col = batch["ipp_y"].as_primitive::<Float64Type>();
            let iz_col = batch["ipp_z"].as_primitive::<Float64Type>();
            let iop_col = batch["iop"].as_fixed_size_list();

            for i in 0..batch.num_rows() {
                let mut iop = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
                let list_val = iop_col.value(i);
                let floats = list_val.as_primitive::<Float64Type>();
                if floats.len() >= 6 {
                    for (k, slot) in iop.iter_mut().enumerate() {
                        *slot = floats.value(k);
                    }
                }
                items.push((
                    sort_idxs.value(i),
                    inst_nums.value(i),
                    frame_nums.value(i),
                    row_ids.value(i),
                    NiftiSliceInput {
                        sop_instance_uid: sops.value(i).to_string(),
                        sop_class_uid: classes.value(i).to_string(),
                        rows: rows_col.value(i),
                        columns: cols_col.value(i),
                        samples_per_pixel: spp_col.value(i),
                        bits_allocated: bits_col.value(i),
                        pixel_representation: rep_col.value(i),
                        rescale_slope: slope_col.value(i),
                        rescale_intercept: inter_col.value(i),
                        pixel_spacing_row_mm: ps_r_col.value(i),
                        pixel_spacing_col_mm: ps_c_col.value(i),
                        slice_thickness: sthick_col.value(i),
                        ipp: [ix_col.value(i), iy_col.value(i), iz_col.value(i)],
                        iop,
                        bytes: Vec::new(),
                    },
                ));
            }
        }

        if items.is_empty() {
            return Err(StoreError::NotFound(format!(
                "no frames stored for series {series_uid}"
            )));
        }

        items.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        let mut unique_row_ids = Vec::with_capacity(items.len());
        let mut seen = HashSet::with_capacity(items.len());
        for (_, _, _, rid, _) in &items {
            if seen.insert(*rid) {
                unique_row_ids.push(*rid);
            }
        }
        let payloads = Self::read_unique_frame_blobs(&dataset, &series.series_instance_uid, &unique_row_ids, None).await?;
        let mut slices = Vec::with_capacity(items.len());
        for (_, _, _, rid, mut meta) in items {
            let (_, _, bytes) = payloads
                .get(&rid)
                .ok_or_else(|| StoreError::NotFound(format!("missing blob payload for row {rid}")))?;
            meta.bytes = bytes.clone();
            slices.push(meta);
        }

        Ok((series, slices))
    }

    pub async fn read_series_middle_frame_for_render(
        &self,
        study_uid: &str,
        series_uid: &str,
    ) -> Result<RenderedFrameBlob, StoreError> {
        let descriptors = self.get_series_frame_descriptors(study_uid, series_uid).await?;
        if descriptors.is_empty() {
            return Err(StoreError::NotFound(format!(
                "no renderable frames found for series {study_uid}/{series_uid}"
            )));
        }
        let mid = &descriptors[descriptors.len() / 2];
        let mut frames = self
            .read_frames_for_render(study_uid, series_uid, &mid.sop_instance_uid, &[mid.frame_number])
            .await?;
        frames.pop().ok_or_else(|| {
            StoreError::NotFound(format!(
                "missing middle frame blob for series {study_uid}/{series_uid}"
            ))
        })
    }

    /// Selects a deterministic representative series in `study_uid` (non-`SEG` preferred,
    /// lowest `series_number`, lexicographical `series_instance_uid`) and reads its middle frame.
    pub async fn read_study_representative_frame_for_render(
        &self,
        study_uid: &str,
    ) -> Result<RenderedFrameBlob, StoreError> {
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let Some(series_ds) = self.get_series_dataset().await? else {
            return Err(StoreError::NotFound(format!(
                "no renderable series found for study {safe_study}"
            )));
        };

        let mut scan = series_ds.scan();
        scan.project(&[
            "series_instance_uid",
            "modality",
            "frame_count",
            "series_number",
        ])?;
        scan.filter(&format!("study_instance_uid = '{safe_study}' AND frame_count > 0"))?;
        let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;

        let mut candidates: Vec<(bool, i32, String)> = Vec::new();
        for batch in &batches {
            let suids = batch["series_instance_uid"].as_string::<i32>();
            let modalities = batch["modality"].as_string::<i32>();
            let ser_nums = batch["series_number"].as_primitive::<Int32Type>();
            for i in 0..batch.num_rows() {
                let is_seg = modalities.value(i).trim().eq_ignore_ascii_case("SEG");
                candidates.push((is_seg, ser_nums.value(i), suids.value(i).to_string()));
            }
        }
        candidates.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        let Some((_, _, chosen_series_uid)) = candidates.into_iter().next() else {
            return Err(StoreError::NotFound(format!(
                "no renderable series found for study {safe_study}"
            )));
        };
        self.read_series_middle_frame_for_render(&safe_study, &chosen_series_uid)
            .await
    }

    pub async fn get_series_segmentations(
        &self,
        study_uid: &str,
        referenced_series_uid: &str,
    ) -> Result<Vec<SegmentationMetadata>, StoreError> {
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_ref_series = validate_sql_literal(referenced_series_uid, "series_instance_uid")?;

        let Some(series_ds) = self.get_series_dataset().await? else {
            return Ok(Vec::new());
        };
        let Some(frames_ds) = self.get_frames_dataset().await? else {
            return Ok(Vec::new());
        };

        let mut s_scan = series_ds.scan();
        s_scan.project(&["series_instance_uid", "series_description", "rows", "columns"])?;
        s_scan.filter(&format!(
            "study_instance_uid = '{safe_study}' AND modality = 'SEG'"
        ))?;
        let s_batches: Vec<RecordBatch> = s_scan.try_into_stream().await?.try_collect().await?;

        let mut seg_series = Vec::new();
        for batch in s_batches {
            let suids = batch["series_instance_uid"].as_string::<i32>();
            let descs = batch["series_description"].as_string::<i32>();
            let rows_col = batch["rows"].as_primitive::<Int32Type>();
            let cols_col = batch["columns"].as_primitive::<Int32Type>();
            for i in 0..batch.num_rows() {
                seg_series.push((
                    suids.value(i).to_string(),
                    descs.value(i).to_string(),
                    rows_col.value(i),
                    cols_col.value(i),
                ));
            }
        }
        if seg_series.is_empty() {
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        for (seg_series_uid, series_desc, fallback_rows, fallback_cols) in seg_series {
            let safe_seg_series = validate_sql_literal(&seg_series_uid, "series_instance_uid")?;
            let mut f_scan = frames_ds.scan();
            f_scan.project(&["sop_instance_uid", "dicom_json_header", "rows", "columns"])?;
            f_scan.filter(&format!(
                "study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_seg_series}'"
            ))?;
            let f_batches: Vec<RecordBatch> = f_scan.try_into_stream().await?.try_collect().await?;

            let mut seen_sops = HashSet::new();
            for fb in f_batches {
                let sops = fb["sop_instance_uid"].as_string::<i32>();
                let jsons = fb["dicom_json_header"].as_string::<i32>();
                let f_rows = fb["rows"].as_primitive::<Int32Type>();
                let f_cols = fb["columns"].as_primitive::<Int32Type>();
                for i in 0..fb.num_rows() {
                    let sop_uid = sops.value(i).to_string();
                    if !seen_sops.insert(sop_uid.clone()) {
                        continue;
                    }
                    let json_val: serde_json::Value = serde_json::from_str(jsons.value(i))?;
                    let rows = if f_rows.value(i) > 0 {
                        f_rows.value(i)
                    } else {
                        fallback_rows
                    };
                    let cols = if f_cols.value(i) > 0 {
                        f_cols.value(i)
                    } else {
                        fallback_cols
                    };
                    if let Some(parsed) = parse_segmentation_from_dicom_json(
                        &seg_series_uid,
                        &sop_uid,
                        &series_desc,
                        rows,
                        cols,
                        &json_val,
                    ) {
                        let matches_series = parsed
                            .referenced_series_uid
                            .as_deref()
                            .is_none_or(|r| r == safe_ref_series);
                        if matches_series {
                            out.push(parsed);
                        }
                    }
                }
            }
        }

        out.sort_by(|a, b| {
            a.seg_series_instance_uid
                .cmp(&b.seg_series_instance_uid)
                .then_with(|| a.seg_sop_instance_uid.cmp(&b.seg_sop_instance_uid))
        });
        Ok(out)
    }

    pub async fn get_series_presentation_states(
        &self,
        study_uid: &str,
        referenced_series_uid: &str,
    ) -> Result<Vec<GspsSummary>, StoreError> {
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_ref_series = validate_sql_literal(referenced_series_uid, "series_instance_uid")?;

        let Some(series_ds) = self.get_series_dataset().await? else {
            return Ok(Vec::new());
        };

        let mut s_scan = series_ds.scan();
        s_scan.project(&["series_instance_uid", "series_description", "sr_text"])?;
        s_scan.filter(&format!(
            "study_instance_uid = '{safe_study}' AND modality = 'PR'"
        ))?;
        let s_batches: Vec<RecordBatch> = s_scan.try_into_stream().await?.try_collect().await?;

        let mut out = Vec::new();
        for batch in s_batches {
            let suids = batch["series_instance_uid"].as_string::<i32>();
            let descs = batch["series_description"].as_string::<i32>();
            let sr_texts = batch["sr_text"].as_string::<i32>();
            for i in 0..batch.num_rows() {
                let pr_series_uid = suids.value(i).to_string();
                let series_desc = descs.value(i).to_string();
                let raw_text = sr_texts.value(i);
                for part in raw_text.split("\n---\n") {
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let parsed = serde_json::from_str::<GspsSummary>(trimmed).ok().or_else(|| {
                        serde_json::from_str::<serde_json::Value>(trimmed)
                            .ok()
                            .and_then(|v| {
                                parse_gsps_from_dicom_json(
                                    &pr_series_uid,
                                    &pr_series_uid,
                                    &safe_study,
                                    &series_desc,
                                    &v,
                                )
                            })
                    });
                    if let Some(summary) = parsed {
                        let matches_series = summary
                            .referenced_series_uid
                            .as_deref()
                            .is_none_or(|r| r == safe_ref_series);
                        if matches_series {
                            out.push(summary);
                        }
                    }
                }
            }
        }

        out.sort_by(|a, b| {
            a.pr_series_instance_uid
                .cmp(&b.pr_series_instance_uid)
                .then_with(|| a.pr_sop_instance_uid.cmp(&b.pr_sop_instance_uid))
        });
        Ok(out)
    }

    pub async fn get_series_rtstructs(
        &self,
        study_uid: &str,
        referenced_series_uid: &str,
    ) -> Result<Vec<RtStructSummary>, StoreError> {
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_ref_series = validate_sql_literal(referenced_series_uid, "series_instance_uid")?;

        let Some(series_ds) = self.get_series_dataset().await? else {
            return Ok(Vec::new());
        };

        let mut s_scan = series_ds.scan();
        s_scan.project(&["series_instance_uid", "sr_text"])?;
        s_scan.filter(&format!(
            "study_instance_uid = '{safe_study}' AND modality = 'RTSTRUCT'"
        ))?;
        let s_batches: Vec<RecordBatch> = s_scan.try_into_stream().await?.try_collect().await?;

        let mut out = Vec::new();
        for batch in s_batches {
            let sr_texts = batch["sr_text"].as_string::<i32>();
            for i in 0..batch.num_rows() {
                let raw_text = sr_texts.value(i);
                for part in raw_text.split("\n---\n") {
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(summary) = serde_json::from_str::<RtStructSummary>(trimmed) {
                        let matches_series = summary.referenced_series_uids.is_empty()
                            || summary
                                .referenced_series_uids
                                .contains(&safe_ref_series);
                        if matches_series {
                            out.push(summary);
                        }
                    }
                }
            }
        }

        out.sort_by(|a, b| {
            a.rt_series_instance_uid
                .cmp(&b.rt_series_instance_uid)
                .then_with(|| a.rt_sop_instance_uid.cmp(&b.rt_sop_instance_uid))
        });
        Ok(out)
    }

    pub async fn get_study_documents(
        &self,
        study_uid: &str,
    ) -> Result<Vec<EncapsulatedPdfSummary>, StoreError> {
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let Some(series_ds) = self.get_series_dataset().await? else {
            return Ok(Vec::new());
        };

        let mut s_scan = series_ds.scan();
        s_scan.project(&["series_instance_uid", "sr_text"])?;
        s_scan.filter(&format!(
            "study_instance_uid = '{safe_study}' AND modality = 'DOC'"
        ))?;
        let s_batches: Vec<RecordBatch> = s_scan.try_into_stream().await?.try_collect().await?;

        let mut out = Vec::new();
        for batch in s_batches {
            let sr_texts = batch["sr_text"].as_string::<i32>();
            for i in 0..batch.num_rows() {
                let raw_text = sr_texts.value(i);
                for part in raw_text.split("\n---\n") {
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(summary) = serde_json::from_str::<EncapsulatedPdfSummary>(trimmed) {
                        out.push(summary);
                    }
                }
            }
        }

        out.sort_by(|a, b| {
            a.series_instance_uid
                .cmp(&b.series_instance_uid)
                .then_with(|| a.sop_instance_uid.cmp(&b.sop_instance_uid))
        });
        Ok(out)
    }

    pub async fn get_encapsulated_pdf_bytes(
        &self,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
    ) -> Result<Option<(Vec<u8>, String)>, StoreError> {
        let (dataset, handles) = match self
            .resolve_instance_handles(study_uid, Some(series_uid), Some(sop_uid))
            .await
        {
            Ok(res) => res,
            Err(StoreError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(handle) = handles
            .into_iter()
            .find(|h| h.sop_class_uid == ENCAPSULATED_PDF_SOP_CLASS_UID)
        else {
            return Ok(None);
        };
        let reconstructed = Self::read_resolved_instance(&dataset, &handle).await?;
        let Some(bytes) = reconstructed.frames.into_iter().next().filter(|b| !b.is_empty()) else {
            return Ok(None);
        };
        let title = serde_json::from_str::<serde_json::Value>(&handle.dicom_json_header)
            .ok()
            .and_then(|v| {
                v.get("00420010")
                    .and_then(|e| e.get("Value"))
                    .and_then(|a| a.as_array())
                    .and_then(|a| a.first())
                    .and_then(|s| s.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| sop_uid.to_string());
        Ok(Some((bytes, title)))
    }

    pub async fn search_frames_by_vector(
        &self,
        query_vec: Vec<f32>,
        modality: Option<&str>,
        limit: usize,
        exclude_seg: bool,
        exclude_frame: Option<(&str, &str, &str, i32)>,
    ) -> Result<Vec<SimilarFrameHit>, StoreError> {
        let Some(frames_ds) = self.get_frames_dataset().await? else {
            return Err(StoreError::NotFound("frames dataset does not exist".to_string()));
        };

        let limit_clamped = limit.clamp(1, 50);
        let k_fetch = limit_clamped + if exclude_frame.is_some() { 1 } else { 0 };

        let total_frame_rows = frames_ds.count_rows(None).await?;
        if total_frame_rows == 0 {
            return Ok(Vec::new());
        }

        let mut knn_scan = frames_ds.scan();
        knn_scan.project(&[
            "study_instance_uid",
            "series_instance_uid",
            "sop_instance_uid",
            "frame_number",
            "slice_sort_index",
            "instance_number",
            "slice_location",
            "ipp_z",
            "_distance",
        ])?;
        knn_scan.disable_scoring_autoprojection();

        let mut filters = Vec::new();
        if exclude_seg {
            filters.push(format!("sop_class_uid != '{SEGMENTATION_STORAGE_UID}'"));
        }

        if let Some(m) = modality.map(str::trim).filter(|s| !s.is_empty() && *s != "ALL") {
            let safe_modality = validate_sql_literal(m, "modality")?;
            let Some(series_ds) = self.get_series_dataset().await? else {
                return Ok(Vec::new());
            };
            let mut mod_scan = series_ds.scan();
            mod_scan.project(&["series_instance_uid"])?;
            mod_scan.filter(&format!("modality = '{safe_modality}'"))?;
            let mod_batches: Vec<RecordBatch> =
                mod_scan.try_into_stream().await?.try_collect().await?;
            let mut valid_series = HashSet::new();
            for b in mod_batches {
                let col = b["series_instance_uid"].as_string::<i32>();
                for i in 0..b.num_rows() {
                    if let Ok(safe) = validate_sql_literal(col.value(i), "series_instance_uid") {
                        valid_series.insert(safe);
                    }
                }
            }
            if valid_series.is_empty() {
                return Ok(Vec::new());
            }
            let in_list = valid_series
                .into_iter()
                .map(|s| format!("'{s}'"))
                .collect::<Vec<_>>()
                .join(",");
            filters.push(format!("series_instance_uid IN ({in_list})"));
        }
        
        if !filters.is_empty() {
            knn_scan.filter(&filters.join(" AND "))?;
            knn_scan.prefilter(true);
        }
        
        let q_arr = Float32Array::from(query_vec);
        knn_scan.nearest("frame_embedding", &q_arr, k_fetch)?;
        knn_scan.distance_metric(MetricType::Cosine);
        knn_scan.nprobes(compute_ivf_nprobes(total_frame_rows));
        if should_use_ivf_pq(total_frame_rows) {
            knn_scan.refine(2);
        }

        let batches: Vec<RecordBatch> = knn_scan.try_into_stream().await?.try_collect().await?;

        let mut needed_studies: Vec<String> = Vec::new();
        let mut seen_studies: HashSet<String> = HashSet::new();
        for batch in &batches {
            let studies = batch["study_instance_uid"].as_string::<i32>();
            for i in 0..batch.num_rows() {
                let st = studies.value(i);
                if seen_studies.insert(st.to_string()) {
                    needed_studies.push(st.to_string());
                }
            }
        }

        let mut series_meta: HashMap<(String, String), (String, String, String)> = HashMap::new();
        if !needed_studies.is_empty() {
            if let Some(series_ds) = self.get_series_dataset().await? {
                let in_list = needed_studies
                    .iter()
                    .filter_map(|uid| validate_sql_literal(uid, "study_instance_uid").ok())
                    .map(|safe| format!("'{safe}'"))
                    .collect::<Vec<_>>()
                    .join(",");
                let mut meta_scan = series_ds.scan();
                meta_scan.project(&[
                    "study_instance_uid",
                    "series_instance_uid",
                    "modality",
                    "series_description",
                    "patient_name",
                ])?;
                if !in_list.is_empty() {
                    meta_scan.filter(&format!("study_instance_uid IN ({in_list})"))?;
                }
                let meta_batches: Vec<RecordBatch> =
                    meta_scan.try_into_stream().await?.try_collect().await?;
                for mb in meta_batches {
                    let m_studies = mb["study_instance_uid"].as_string::<i32>();
                    let m_series = mb["series_instance_uid"].as_string::<i32>();
                    let m_mods = mb["modality"].as_string::<i32>();
                    let m_descs = mb["series_description"].as_string::<i32>();
                    let m_pats = mb["patient_name"].as_string::<i32>();
                    for i in 0..mb.num_rows() {
                        series_meta.insert(
                            (m_studies.value(i).to_string(), m_series.value(i).to_string()),
                            (
                                m_mods.value(i).to_string(),
                                m_descs.value(i).to_string(),
                                m_pats.value(i).to_string(),
                            ),
                        );
                    }
                }
            }
        }

        let mut hits = Vec::new();
        for batch in batches {
            let studies = batch["study_instance_uid"].as_string::<i32>();
            let series = batch["series_instance_uid"].as_string::<i32>();
            let sops = batch["sop_instance_uid"].as_string::<i32>();
            let fnums = batch["frame_number"].as_primitive::<Int32Type>();
            let sort_idxs = batch["slice_sort_index"].as_primitive::<Int32Type>();
            let inst_nums = batch["instance_number"].as_primitive::<Int32Type>();
            let slice_locs = batch["slice_location"].as_primitive::<Float64Type>();
            let ipp_zs = batch["ipp_z"].as_primitive::<Float64Type>();
            let dists = batch["_distance"].as_primitive::<Float32Type>();

            for i in 0..batch.num_rows() {
                let st = studies.value(i);
                let sr = series.value(i);
                let sp = sops.value(i);
                let fn_i = fnums.value(i);

                if let Some((est, esr, esp, efn)) = exclude_frame {
                    if st == est && sr == esr && sp == esp && fn_i == efn {
                        continue;
                    }
                }

                let distance = dists.value(i);
                let similarity = (1.0 - distance).clamp(-1.0, 1.0);
                let (modality, series_description, patient_name) = series_meta
                    .get(&(st.to_string(), sr.to_string()))
                    .cloned()
                    .unwrap_or_else(|| ("OT".to_string(), "Series".to_string(), String::new()));

                hits.push(SimilarFrameHit {
                    study_instance_uid: st.to_string(),
                    series_instance_uid: sr.to_string(),
                    sop_instance_uid: sp.to_string(),
                    frame_number: fn_i,
                    slice_sort_index: sort_idxs.value(i),
                    instance_number: inst_nums.value(i),
                    slice_location: slice_locs.value(i),
                    ipp_z: ipp_zs.value(i),
                    modality,
                    series_description,
                    patient_name,
                    similarity,
                    distance,
                });
            }
        }

        hits.sort_by(|a, b| a.distance.total_cmp(&b.distance));
        hits.truncate(limit_clamped);
        Ok(hits)
    }

    pub async fn search_similar_by_image(
        &self,
        frame: &FrameRecord,
        text_hint: &str,
        modality: Option<&str>,
        limit: usize,
        include_seg: bool,
    ) -> Result<Vec<SimilarFrameHit>, StoreError> {
        let Some(frames_ds) = self.get_frames_dataset().await? else {
            return Ok(Vec::new());
        };
        if frames_ds.count_rows(None).await? == 0 {
            return Ok(Vec::new());
        }
        let query_vec = self.embedder.embed_frame(frame, text_hint).await?;
        self.search_frames_by_vector(query_vec, modality, limit, !include_seg, None)
            .await
    }

    pub async fn find_similar_frames(
        &self,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
        frame_number: i32,
        limit: usize,
        exclude_self: bool,
    ) -> Result<Vec<SimilarFrameHit>, StoreError> {
        let Some(frames_ds) = self.get_frames_dataset().await? else {
            return Err(StoreError::NotFound("frames dataset does not exist".to_string()));
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_series = validate_sql_literal(series_uid, "series_instance_uid")?;
        let safe_sop = validate_sql_literal(sop_uid, "sop_instance_uid")?;
        if frame_number < 1 {
            return Err(StoreError::InvalidInput(format!(
                "invalid frame_number {frame_number}"
            )));
        }

        let mut q_scan = frames_ds.scan();
        q_scan.project(&["frame_embedding", "sop_class_uid"])?;
        q_scan.filter(&format!(
            "study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_series}' AND sop_instance_uid = '{safe_sop}' AND frame_number = {frame_number}"
        ))?;
        q_scan.limit(Some(1), None)?;

        let q_batches: Vec<RecordBatch> = q_scan.try_into_stream().await?.try_collect().await?;
        let mut query_vec: Option<Vec<f32>> = None;
        let mut query_sop_class = String::new();
        for batch in q_batches {
            if batch.num_rows() > 0 {
                let fsl = batch["frame_embedding"].as_fixed_size_list();
                if fsl.is_null(0) {
                    return Err(StoreError::NotFound(format!(
                        "frame embedding missing for {sop_uid} frame {frame_number}"
                    )));
                }
                let arr = fsl.value(0);
                let floats = arr.as_primitive::<Float32Type>();
                query_vec = Some(floats.values().to_vec());
                query_sop_class = batch["sop_class_uid"].as_string::<i32>().value(0).to_string();
                break;
            }
        }
        let query_vec = query_vec.ok_or_else(|| {
            StoreError::NotFound(format!("frame {frame_number} not found for {sop_uid}"))
        })?;

        let exclude = if exclude_self {
            Some((study_uid, series_uid, sop_uid, frame_number))
        } else {
            None
        };
        let exclude_seg = query_sop_class != SEGMENTATION_STORAGE_UID;
        self.search_frames_by_vector(query_vec, None, limit, exclude_seg, exclude).await
    }

    async fn dataset_stats(ds_opt: Option<&Arc<Dataset>>) -> Result<DatasetStats, StoreError> {
        let Some(ds) = ds_opt else {
            return Ok(DatasetStats {
                exists: false,
                version: 0,
                row_count: 0,
                fragment_count: 0,
                storage_version: "none".to_string(),
                indexes: Vec::new(),
            });
        };

        let version = ds.version().version;
        let row_count = ds.count_rows(None).await?;
        let fragment_count = ds.get_fragments().len();
        let storage_version = ds
            .manifest()
            .data_storage_format
            .version
            .to_string();
        let indices = ds.load_indices().await?;
        let indexes = indices.iter().map(|idx| idx.name.clone()).collect();

        Ok(DatasetStats {
            exists: true,
            version,
            row_count,
            fragment_count,
            storage_version,
            indexes,
        })
    }

    pub async fn get_stats(&self) -> Result<StoreStats, StoreError> {
        Box::pin(self.get_stats_inner()).await
    }

    async fn get_stats_inner(&self) -> Result<StoreStats, StoreError> {
        let series_ds = self.get_series_dataset().await?;
        let frames_ds = self.get_frames_dataset().await?;

        let series_dataset = Self::dataset_stats(series_ds.as_ref()).await?;
        let frames_dataset = Self::dataset_stats(frames_ds.as_ref()).await?;

        let series_by_model = Self::collect_model_counts(series_ds.as_ref()).await?;
        let frames_by_model = Self::collect_model_counts(frames_ds.as_ref()).await?;
        
        let active_embedder = self.embedder.name().to_string();
        let mut stale_series_count = 0;
        for (model, count) in &series_by_model {
            if model != &active_embedder {
                stale_series_count += count;
            }
        }
        let mut stale_frames_count = 0;
        for (model, count) in &frames_by_model {
            if model != &active_embedder {
                stale_frames_count += count;
            }
        }
        let embedding_provenance = EmbeddingProvenance {
            active_embedder: active_embedder.clone(),
            series_by_model,
            frames_by_model,
            stale_series_count,
            stale_frames_count,
        };

        let mut available_body_parts = Vec::new();
        let mut available_tags = Vec::new();
        let mut available_manufacturers = Vec::new();
        let mut available_institutions = Vec::new();
        let mut available_protocols = Vec::new();
        let mut available_kernels = Vec::new();
        if let Some(ds) = &series_ds {
            if ds.count_rows(None).await? > 0 {
                let schema = ds.schema();
                let facet_cols: Vec<&str> = [
                    "body_part_examined",
                    "cohort_tags",
                    "manufacturer",
                    "institution_name",
                    "protocol_name",
                    "convolution_kernel",
                ]
                .into_iter()
                .filter(|col| schema.field(col).is_some())
                .collect();
                if !facet_cols.is_empty() {
                    let mut bp_set = BTreeSet::new();
                    let mut tag_set = BTreeSet::new();
                    let mut mfr_set = BTreeSet::new();
                    let mut inst_set = BTreeSet::new();
                    let mut proto_set = BTreeSet::new();
                    let mut kernel_set = BTreeSet::new();
                    let mut scan = ds.scan();
                    scan.project(&facet_cols)?;
                    let mut stream = scan.try_into_stream().await?;
                    while let Some(batch) = stream.try_next().await? {
                        let rows = batch.num_rows();
                        if let Some(col) = batch.column_by_name("body_part_examined") {
                            let arr = col.as_string::<i32>();
                            for i in 0..rows {
                                if !arr.is_null(i) {
                                    let bp = arr.value(i).trim().to_uppercase();
                                    if !bp.is_empty() {
                                        bp_set.insert(bp);
                                    }
                                }
                            }
                        }
                        if let Some(col) = batch.column_by_name("cohort_tags") {
                            let arr = col.as_string::<i32>();
                            for i in 0..rows {
                                if !arr.is_null(i) {
                                    for tag in decode_cohort_tags(Some(arr.value(i))) {
                                        tag_set.insert(tag);
                                    }
                                }
                            }
                        }
                        for (col_name, target) in [
                            ("manufacturer", &mut mfr_set),
                            ("institution_name", &mut inst_set),
                            ("protocol_name", &mut proto_set),
                            ("convolution_kernel", &mut kernel_set),
                        ] {
                            if let Some(col) = batch.column_by_name(col_name) {
                                let arr = col.as_string::<i32>();
                                for i in 0..rows {
                                    if !arr.is_null(i) {
                                        let v = arr.value(i).trim();
                                        if !v.is_empty() {
                                            target.insert(v.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    available_body_parts = bp_set.into_iter().collect();
                    available_tags = tag_set.into_iter().collect();
                    available_manufacturers = mfr_set.into_iter().collect();
                    available_institutions = inst_set.into_iter().collect();
                    available_protocols = proto_set.into_iter().collect();
                    available_kernels = kernel_set.into_iter().collect();
                }
            }
        }

        let blob_v2_kind_sample = if frames_dataset.exists && frames_dataset.row_count > 0 {
            if let Some(ds_arc) = frames_ds {
                let blobs = ds_arc
                    .take_blobs_by_indices(&[0], "pixel_frame_blob")
                    .await?;
                blobs
                    .into_iter()
                    .next()
                    .flatten()
                    .map(|b| format_blob_kind(b.kind()).to_string())
            } else {
                None
            }
        } else {
            None
        };

        let storage_uri = self.root.display_uri();
        let (cache_hits_series, cache_hits_frames) = self.cache_hits();

        Ok(StoreStats {
            data_dir: storage_uri.clone(),
            storage_uri,
            embedder: self.embedder.name().to_string(),
            cache_hits_series,
            cache_hits_frames,
            blob_v2_kind_sample,
            blob_v2_inline_threshold_bytes: 4096,
            series_dataset,
            frames_dataset,
            embedding_provenance,
            available_body_parts,
            available_tags,
            available_manufacturers,
            available_institutions,
            available_protocols,
            available_kernels,
        })
    }

    async fn collect_model_counts(ds_opt: Option<&Arc<Dataset>>) -> Result<BTreeMap<String, usize>, StoreError> {
        let Some(ds) = ds_opt else {
            return Ok(BTreeMap::new());
        };
        let row_count = ds.count_rows(None).await?;
        if row_count == 0 {
            return Ok(BTreeMap::new());
        }
        if ds.schema().field("embedding_model").is_none() {
            let mut map = BTreeMap::new();
            map.insert("unknown".to_string(), row_count);
            return Ok(map);
        }

        let mut map: BTreeMap<String, usize> = BTreeMap::new();
        let mut scan = ds.scan();
        scan.project(&["embedding_model"])?;
        let mut stream = scan.try_into_stream().await?;
        while let Some(batch) = stream.try_next().await? {
            let col = batch["embedding_model"].as_string::<i32>();
            for i in 0..batch.num_rows() {
                if col.is_null(i) {
                    *map.entry("unknown".to_string()).or_insert(0) += 1;
                } else {
                    let val = col.value(i).trim();
                    if val.is_empty() {
                        *map.entry("unknown".to_string()).or_insert(0) += 1;
                    } else {
                        *map.entry(val.to_string()).or_insert(0) += 1;
                    }
                }
            }
        }
        Ok(map)
    }

    async fn ensure_series_indexes(
        series_ds: &mut Dataset,
        force_rebuild: bool,
    ) -> Result<(), StoreError> {
        let series_rows = series_ds.count_rows(None).await?;
        if series_rows == 0 {
            return Ok(());
        }

        let existing: HashSet<String> = series_ds
            .load_indices()
            .await?
            .iter()
            .map(|idx| idx.name.clone())
            .collect();
        let has_base = existing.contains(FTS_INDEX_NAME)
            && existing.contains("series_study_uid_btree")
            && existing.contains("series_modality_btree");
        let needs_vec = series_rows >= IVF_MIN_ROWS;
        let has_vec = existing.contains(SERIES_VEC_INDEX_NAME);

        if !force_rebuild && has_base && (!needs_vec || has_vec) {
            match series_ds.optimize_indices(&OptimizeOptions::append()).await {
                Ok(()) => return Ok(()),
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "incremental series optimize_indices failed; falling back to full rebuild"
                    );
                }
            }
        }

        series_ds
            .create_index(
                &["searchable_text"],
                IndexType::Inverted,
                Some(FTS_INDEX_NAME.to_string()),
                &InvertedIndexParams::default().with_position(true),
                true,
            )
            .await?;
        series_ds
            .create_index(
                &["study_instance_uid"],
                IndexType::BTree,
                Some("series_study_uid_btree".to_string()),
                &ScalarIndexParams::default(),
                true,
            )
            .await?;
        series_ds
            .create_index(
                &["modality"],
                IndexType::BTree,
                Some("series_modality_btree".to_string()),
                &ScalarIndexParams::default(),
                true,
            )
            .await?;

        if needs_vec {
            let partitions = compute_ivf_partitions(series_rows, 1, 64);
            let vec_params = VectorIndexParams::ivf_flat(partitions, MetricType::Cosine);
            series_ds
                .create_index(
                    &["series_embedding"],
                    IndexType::Vector,
                    Some(SERIES_VEC_INDEX_NAME.to_string()),
                    &vec_params,
                    true,
                )
                .await?;
        }
        Ok(())
    }

    async fn ensure_frames_indexes(
        frames_ds: &mut Dataset,
        force_rebuild: bool,
    ) -> Result<(), StoreError> {
        let frame_rows = frames_ds.count_rows(None).await?;
        if frame_rows == 0 {
            return Ok(());
        }

        let existing: HashSet<String> = frames_ds
            .load_indices()
            .await?
            .iter()
            .map(|idx| idx.name.clone())
            .collect();
        let has_scalar = existing.contains("frames_study_uid_btree")
            && existing.contains("frames_series_uid_btree")
            && existing.contains("frames_sop_uid_btree");
        let needs_vec = frame_rows >= IVF_MIN_ROWS;
        let has_vec = existing.contains(FRAMES_VEC_INDEX_NAME);
        let wants_pq = should_use_ivf_pq(frame_rows);

        let vec_ready = if !needs_vec {
            true
        } else if !has_vec {
            false
        } else if wants_pq {
            frames_ds
                .index_statistics(FRAMES_VEC_INDEX_NAME)
                .await
                .map(|stats| stats.contains("IVF_PQ"))
                .unwrap_or(false)
        } else {
            true
        };

        if !force_rebuild && has_scalar && vec_ready {
            match frames_ds.optimize_indices(&OptimizeOptions::append()).await {
                Ok(()) => return Ok(()),
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "incremental frames optimize_indices failed; falling back to full rebuild"
                    );
                }
            }
        }

        frames_ds
            .create_index(
                &["study_instance_uid"],
                IndexType::BTree,
                Some("frames_study_uid_btree".to_string()),
                &ScalarIndexParams::default(),
                true,
            )
            .await?;
        frames_ds
            .create_index(
                &["series_instance_uid"],
                IndexType::BTree,
                Some("frames_series_uid_btree".to_string()),
                &ScalarIndexParams::default(),
                true,
            )
            .await?;
        frames_ds
            .create_index(
                &["sop_instance_uid"],
                IndexType::BTree,
                Some("frames_sop_uid_btree".to_string()),
                &ScalarIndexParams::default(),
                true,
            )
            .await?;

        if needs_vec {
            let partitions = compute_ivf_partitions(frame_rows, 4, 256);
            let vec_params = if wants_pq {
                VectorIndexParams::ivf_pq(
                    partitions,
                    IVF_PQ_BITS,
                    IVF_PQ_SUB_VECTORS,
                    MetricType::Cosine,
                    IVF_PQ_MAX_ITERS,
                )
            } else {
                VectorIndexParams::ivf_flat(partitions, MetricType::Cosine)
            };
            frames_ds
                .create_index(
                    &["frame_embedding"],
                    IndexType::Vector,
                    Some(FRAMES_VEC_INDEX_NAME.to_string()),
                    &vec_params,
                    true,
                )
                .await?;
        }
        Ok(())
    }

    async fn read_cohort_tags_map(
        ds: &Dataset,
    ) -> Result<HashMap<(String, String), Option<String>>, StoreError> {
        let mut scan = ds.scan();
        scan.project(&["study_instance_uid", "series_instance_uid", "cohort_tags"])?;
        let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
        let mut by_key: HashMap<(String, String), Option<String>> = HashMap::new();
        for batch in &batches {
            let studies = batch["study_instance_uid"].as_string::<i32>();
            let series_uids = batch["series_instance_uid"].as_string::<i32>();
            let tags_col = batch["cohort_tags"].as_string::<i32>();
            for i in 0..batch.num_rows() {
                let val = if tags_col.is_null(i) {
                    None
                } else {
                    let trimmed = tags_col.value(i).trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                };
                by_key.insert(
                    (studies.value(i).to_string(), series_uids.value(i).to_string()),
                    val,
                );
            }
        }
        Ok(by_key)
    }

    async fn rewrite_cohort_tags_column(
        ds: &mut Dataset,
        by_key: HashMap<(String, String), Option<String>>,
    ) -> Result<(), StoreError> {
        ds.drop_columns(&["cohort_tags"]).await?;
        let field = ArrowField::new("cohort_tags", DataType::Utf8, true);
        let output_schema = Arc::new(ArrowSchema::new(vec![field]));
        let mapper_schema = Arc::clone(&output_schema);
        let map_arc = Arc::new(by_key);
        let udf = BatchUDF {
            mapper: Box::new(move |batch: &RecordBatch| {
                let studies = batch["study_instance_uid"].as_string::<i32>();
                let series_uids = batch["series_instance_uid"].as_string::<i32>();
                let mut builder = StringBuilder::new();
                for idx in 0..batch.num_rows() {
                    let k = (
                        studies.value(idx).to_string(),
                        series_uids.value(idx).to_string(),
                    );
                    match map_arc.get(&k).and_then(|v| v.as_deref()) {
                        Some(encoded_val) => builder.append_value(encoded_val),
                        None => builder.append_null(),
                    }
                }
                RecordBatch::try_new(Arc::clone(&mapper_schema), vec![Arc::new(builder.finish())])
                    .map_err(lance::Error::from)
            }),
            output_schema,
            result_checkpoint: None,
        };
        ds.add_columns(
            NewColumnTransform::BatchUDF(udf),
            Some(vec![
                "study_instance_uid".to_string(),
                "series_instance_uid".to_string(),
            ]),
            None,
        )
        .await?;
        Ok(())
    }

    /// Updates persistent cohort tags on a single series without rewriting pixel blobs or embeddings.
    pub async fn update_series_tags(
        &self,
        study_uid: &str,
        series_uid: &str,
        raw_tags: &[String],
    ) -> Result<Vec<String>, StoreError> {
        let study_uid = study_uid.to_string();
        let series_uid = series_uid.to_string();
        let raw_tags = raw_tags.to_vec();
        Box::pin(self.update_series_tags_inner(&study_uid, &series_uid, &raw_tags)).await
    }

    async fn update_series_tags_inner(
        &self,
        study_uid: &str,
        series_uid: &str,
        raw_tags: &[String],
    ) -> Result<Vec<String>, StoreError> {
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_series = validate_sql_literal(series_uid, "series_instance_uid")?;
        let normalized = normalize_cohort_tags(raw_tags)?;

        let _guard = self.write_lock.lock().await;

        let Some(mut ds) = self.open_opt(&self.series_uri()).await? else {
            return Err(StoreError::NotFound(format!(
                "series not found: {safe_study}/{safe_series}"
            )));
        };

        Self::ensure_optional_utf8_column(&mut ds, "cohort_tags", "study_instance_uid").await?;
        let mut by_key = Self::read_cohort_tags_map(&ds).await?;

        let target_key = (safe_study.clone(), safe_series.clone());
        if !by_key.contains_key(&target_key) {
            return Err(StoreError::NotFound(format!(
                "series not found: {safe_study}/{safe_series}"
            )));
        }

        let encoded = encode_cohort_tags(&normalized);
        by_key.insert(
            target_key,
            if encoded.is_empty() {
                None
            } else {
                Some(encoded)
            },
        );

        Self::rewrite_cohort_tags_column(&mut ds, by_key).await?;

        *self.series_cache.write().await = Some(CachedDatasetHandle::new(Arc::new(ds)));
        Ok(normalized)
    }

    /// Atomically adds and/or removes normalized cohort tags across multiple series in one column rewrite.
    pub async fn bulk_update_series_tags(
        &self,
        targets: &[SeriesKey],
        raw_add_tags: &[String],
        raw_remove_tags: &[String],
    ) -> Result<BulkTagReport, StoreError> {
        let targets = targets.to_vec();
        let raw_add_tags = raw_add_tags.to_vec();
        let raw_remove_tags = raw_remove_tags.to_vec();
        Box::pin(self.bulk_update_series_tags_inner(&targets, &raw_add_tags, &raw_remove_tags))
            .await
    }

    async fn bulk_update_series_tags_inner(
        &self,
        targets: &[SeriesKey],
        raw_add_tags: &[String],
        raw_remove_tags: &[String],
    ) -> Result<BulkTagReport, StoreError> {
        if targets.is_empty() {
            return Err(StoreError::InvalidInput(
                "series list must not be empty".to_string(),
            ));
        }
        if targets.len() > MAX_BULK_TAG_TARGETS {
            return Err(StoreError::InvalidInput(format!(
                "cannot bulk-tag more than {MAX_BULK_TAG_TARGETS} series in one request"
            )));
        }

        let mut unique_targets = BTreeSet::new();
        for target in targets {
            let safe_study =
                validate_sql_literal(&target.study_instance_uid, "study_instance_uid")?;
            let safe_series =
                validate_sql_literal(&target.series_instance_uid, "series_instance_uid")?;
            unique_targets.insert((safe_study, safe_series));
        }

        let add_tags = normalize_cohort_tags(raw_add_tags)?;
        let remove_tags = normalize_cohort_tags(raw_remove_tags)?;
        if add_tags.is_empty() && remove_tags.is_empty() {
            return Err(StoreError::InvalidInput(
                "provide at least one tag in add_tags or remove_tags".to_string(),
            ));
        }
        let overlaps: Vec<String> = add_tags
            .iter()
            .filter(|tag| remove_tags.contains(*tag))
            .cloned()
            .collect();
        if !overlaps.is_empty() {
            return Err(StoreError::InvalidInput(format!(
                "add_tags and remove_tags must not overlap: {}",
                overlaps.join(", ")
            )));
        }

        let _guard = self.write_lock.lock().await;

        let Some(mut ds) = self.open_opt(&self.series_uri()).await? else {
            return Ok(BulkTagReport {
                series_matched: 0,
                series_updated: 0,
                series_missing: unique_targets.len(),
                series_version: 0,
                added_tags: add_tags,
                removed_tags: remove_tags,
            });
        };

        Self::ensure_optional_utf8_column(&mut ds, "cohort_tags", "study_instance_uid").await?;
        let mut by_key = Self::read_cohort_tags_map(&ds).await?;

        let mut series_matched = 0usize;
        let mut series_updated = 0usize;
        let mut series_missing = 0usize;

        for key in unique_targets {
            let Some(existing_opt) = by_key.get(&key).cloned() else {
                series_missing += 1;
                continue;
            };
            series_matched += 1;
            let existing_tags = decode_cohort_tags(existing_opt.as_deref());
            let updated_tags = apply_cohort_tag_delta(&existing_tags, &add_tags, &remove_tags)?;
            let encoded = encode_cohort_tags(&updated_tags);
            let new_opt = if encoded.is_empty() {
                None
            } else {
                Some(encoded)
            };
            if new_opt != existing_opt {
                by_key.insert(key, new_opt);
                series_updated += 1;
            }
        }

        if series_updated > 0 {
            Self::rewrite_cohort_tags_column(&mut ds, by_key).await?;
        }

        let series_version = ds.version().version;
        *self.series_cache.write().await = Some(CachedDatasetHandle::new(Arc::new(ds)));

        Ok(BulkTagReport {
            series_matched,
            series_updated,
            series_missing,
            series_version,
            added_tags: add_tags,
            removed_tags: remove_tags,
        })
    }

    /// Deletes all series and frame rows belonging to a study across both Lance datasets.
    pub async fn delete_study(&self, study_uid: &str) -> Result<DeleteStudyReport, StoreError> {
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let predicate = format!("study_instance_uid = '{safe_study}'");

        let _guard = self.write_lock.lock().await;

        let Some(mut series_ds) = self.open_opt(&self.series_uri()).await? else {
            return Err(StoreError::NotFound(format!(
                "study not found: {safe_study}"
            )));
        };

        let series_del = series_ds.delete(&predicate).await?;
        if series_del.num_deleted_rows == 0 {
            return Err(StoreError::NotFound(format!(
                "study not found: {safe_study}"
            )));
        }
        *self.series_cache.write().await = Some(CachedDatasetHandle::new(Arc::new(series_ds)));

        let mut frames_deleted = 0;
        if let Some(mut frames_ds) = self.open_opt(&self.frames_uri()).await? {
            let frames_del = frames_ds.delete(&predicate).await?;
            frames_deleted = frames_del.num_deleted_rows;
            *self.frames_cache.write().await = Some(CachedDatasetHandle::new(Arc::new(frames_ds)));
        }

        Ok(DeleteStudyReport {
            study_instance_uid: safe_study,
            series_deleted: series_del.num_deleted_rows,
            frames_deleted,
        })
    }

    /// Deletes a single DICOM series and all of its frame rows across both Lance datasets.
    pub async fn delete_series(
        &self,
        study_uid: &str,
        series_uid: &str,
    ) -> Result<DeleteSeriesReport, StoreError> {
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let safe_series = validate_sql_literal(series_uid, "series_instance_uid")?;
        let predicate =
            format!("study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_series}'");

        let _guard = self.write_lock.lock().await;

        let Some(mut series_ds) = self.open_opt(&self.series_uri()).await? else {
            return Err(StoreError::NotFound(format!(
                "series not found: {safe_series}"
            )));
        };

        let series_del = series_ds.delete(&predicate).await?;
        let mut frames_deleted = 0;
        if let Some(mut frames_ds) = self.open_opt(&self.frames_uri()).await? {
            let frames_del = frames_ds.delete(&predicate).await?;
            frames_deleted = frames_del.num_deleted_rows;
            if frames_deleted > 0 {
                *self.frames_cache.write().await = Some(CachedDatasetHandle::new(Arc::new(frames_ds)));
            }
        }

        if series_del.num_deleted_rows == 0 && frames_deleted == 0 {
            return Err(StoreError::NotFound(format!(
                "series not found: {safe_series}"
            )));
        }
        if series_del.num_deleted_rows > 0 {
            *self.series_cache.write().await = Some(CachedDatasetHandle::new(Arc::new(series_ds)));
        }

        Ok(DeleteSeriesReport {
            study_instance_uid: safe_study,
            series_instance_uid: safe_series,
            series_deleted: series_del.num_deleted_rows,
            frames_deleted,
        })
    }

    async fn maintain_dataset(
        &self,
        uri: &str,
        cache: &RwLock<Option<CachedDatasetHandle>>,
        is_series: bool,
        opts: &MaintenanceOptions,
    ) -> Result<DatasetMaintenanceStats, StoreError> {
        let Some(mut ds) = self.open_opt(uri).await? else {
            return Ok(DatasetMaintenanceStats {
                exists: false,
                version: 0,
                row_count: 0,
                fragment_count: 0,
                fragments_removed: 0,
                fragments_added: 0,
                files_removed: 0,
                files_added: 0,
                old_versions_removed: 0,
                bytes_removed: 0,
                data_files_removed: 0,
                deletion_files_removed: 0,
                index_files_removed: 0,
            });
        };

        let compact_opts = CompactionOptions {
            materialize_deletions: true,
            materialize_deletions_threshold: opts.materialize_deletions_threshold.clamp(0.0, 1.0),
            ..CompactionOptions::default()
        };
        let compaction = compact_files(&mut ds, compact_opts, None).await?;
        if compaction.fragments_removed > 0 {
            if is_series {
                Self::ensure_series_indexes(&mut ds, true).await?;
            } else {
                Self::ensure_frames_indexes(&mut ds, true).await?;
            }
        }

        let policy = CleanupPolicyBuilder::default()
            .retain_n_versions(&ds, opts.retain_versions.max(1))
            .await?
            .delete_unverified(opts.delete_unverified)
            .error_if_tagged_old_versions(false)
            .build();
        let cleanup = ds.cleanup_with_policy(policy).await?;

        let version = ds.version().version;
        let row_count = ds.count_rows(None).await?;
        let fragment_count = ds.get_fragments().len();
        *cache.write().await = Some(CachedDatasetHandle::new(Arc::new(ds)));

        Ok(DatasetMaintenanceStats {
            exists: true,
            version,
            row_count,
            fragment_count,
            fragments_removed: compaction.fragments_removed,
            fragments_added: compaction.fragments_added,
            files_removed: compaction.files_removed,
            files_added: compaction.files_added,
            old_versions_removed: cleanup.old_versions,
            bytes_removed: cleanup.bytes_removed,
            data_files_removed: cleanup.data_files_removed,
            deletion_files_removed: cleanup.deletion_files_removed,
            index_files_removed: cleanup.index_files_removed,
        })
    }

    fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
        cancel.is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    fn emit_progress(progress: Option<&ProgressCallback>, phase: &str, completed: usize, total: usize) {
        if let Some(cb) = progress {
            cb(phase, completed, total);
        }
    }

    /// Compacts deleted/fragmented Lance files and prunes old versions/unreferenced Blob V2 files.
    pub async fn compact_and_cleanup(
        &self,
        opts: &MaintenanceOptions,
    ) -> Result<MaintenanceReport, StoreError> {
        self.compact_and_cleanup_with_progress(opts, None, None)
            .await
    }

    pub async fn compact_and_cleanup_with_progress(
        &self,
        opts: &MaintenanceOptions,
        progress: Option<ProgressCallback>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<MaintenanceReport, StoreError> {
        if Self::is_cancelled(cancel.as_ref()) {
            return Err(StoreError::Cancelled("compaction cancelled before start".to_string()));
        }
        let _guard = self.write_lock.lock().await;
        if Self::is_cancelled(cancel.as_ref()) {
            return Err(StoreError::Cancelled("compaction cancelled".to_string()));
        }
        Self::emit_progress(progress.as_ref(), "compacting_series", 0, 2);
        let series = self
            .maintain_dataset(&self.series_uri(), &self.series_cache, true, opts)
            .await?;
        if Self::is_cancelled(cancel.as_ref()) {
            return Err(StoreError::Cancelled("compaction cancelled before frames".to_string()));
        }
        Self::emit_progress(progress.as_ref(), "compacting_frames", 1, 2);
        let frames = self
            .maintain_dataset(&self.frames_uri(), &self.frames_cache, false, opts)
            .await?;
        Self::emit_progress(progress.as_ref(), "completed", 2, 2);
        Ok(MaintenanceReport { series, frames })
    }

    async fn replace_embedding_and_model_columns(
        ds: &mut Dataset,
        column_name: &str,
        anchor_column: &str,
        embeddings_by_rowid: Arc<RowVecModelMap>,
    ) -> Result<(), StoreError> {
        let mut drop_cols = Vec::new();
        if ds.schema().field(column_name).is_some() {
            drop_cols.push(column_name);
        }
        if ds.schema().field("embedding_model").is_some() {
            drop_cols.push("embedding_model");
        }
        if !drop_cols.is_empty() {
            ds.drop_columns(&drop_cols).await?;
        }

        let field_vec = ArrowField::new(
            column_name,
            DataType::FixedSizeList(
                Arc::new(ArrowField::new("item", DataType::Float32, true)),
                EMBEDDING_DIM,
            ),
            true,
        );
        let field_model = ArrowField::new("embedding_model", DataType::Utf8, true);
        let output_schema = Arc::new(ArrowSchema::new(vec![field_vec, field_model]));
        let lookup = Arc::clone(&embeddings_by_rowid);
        let mapper_schema = Arc::clone(&output_schema);

        let udf = BatchUDF {
            mapper: Box::new(move |batch: &RecordBatch| {
                let row_ids = batch[ROW_ID].as_primitive::<UInt64Type>();
                let mut vec_builder = FixedSizeListBuilder::new(Float32Builder::new(), EMBEDDING_DIM);
                let mut model_builder = StringBuilder::new();

                for idx in 0..row_ids.len() {
                    let rid = row_ids.value(idx);
                    if let Some((vec, model_opt)) = lookup.get(&rid) {
                        if vec.len() == EMBEDDING_DIM as usize {
                            for &val in vec {
                                vec_builder.values().append_value(val);
                            }
                            vec_builder.append(true);
                        } else {
                            for _ in 0..EMBEDDING_DIM {
                                vec_builder.values().append_null();
                            }
                            vec_builder.append(false);
                        }
                        match model_opt {
                            Some(m) => model_builder.append_value(m),
                            None => model_builder.append_null(),
                        }
                    } else {
                        for _ in 0..EMBEDDING_DIM {
                            vec_builder.values().append_null();
                        }
                        vec_builder.append(false);
                        model_builder.append_null();
                    }
                }
                let arr_vec: Arc<dyn Array> = Arc::new(vec_builder.finish());
                let arr_model: Arc<dyn Array> = Arc::new(model_builder.finish());
                RecordBatch::try_new(Arc::clone(&mapper_schema), vec![arr_vec, arr_model])
                    .map_err(lance::Error::from)
            }),
            output_schema,
            result_checkpoint: None,
        };
        ds.add_columns(
            NewColumnTransform::BatchUDF(udf),
            Some(vec![anchor_column.to_string(), ROW_ID.to_string()]),
            None,
        )
        .await?;
        Ok(())
    }

    fn extract_fixed_f32_row(col: Option<&Arc<dyn Array>>, row_idx: usize) -> Option<Vec<f32>> {
        let arr = col?.as_fixed_size_list_opt()?;
        if !arr.is_valid(row_idx) {
            return None;
        }
        let inner = arr.value(row_idx);
        let f32s = inner.as_primitive_opt::<Float32Type>()?;
        Some(f32s.values().to_vec())
    }

    fn extract_iop_row(col: Option<&Arc<dyn Array>>, row_idx: usize) -> [f64; 6] {
        let mut out = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let Some(fsl) = col.and_then(|c| c.as_fixed_size_list_opt()) else {
            return out;
        };
        if !fsl.is_valid(row_idx) {
            return out;
        }
        let inner = fsl.value(row_idx);
        if let Some(vals) = inner.as_primitive_opt::<Float64Type>() {
            for (dst, &src) in out.iter_mut().zip(vals.values().iter()) {
                *dst = src;
            }
        }
        out
    }

    /// Recomputes `frame_embedding` and `series_embedding` in place using the active `Embedder`
    /// without rewriting out-of-line `Blob V2` (`pixel_frame_blob`) sidecar files.
    pub async fn reembed_datasets(
        &self,
        opts: &ReembedOptions,
    ) -> Result<ReembedReport, StoreError> {
        self.reembed_datasets_with_progress(opts, None, None).await
    }

    pub async fn reembed_datasets_with_progress(
        &self,
        opts: &ReembedOptions,
        progress: Option<ProgressCallback>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<ReembedReport, StoreError> {
        Box::pin(self.reembed_datasets_inner(opts, progress, cancel)).await
    }

    async fn reembed_datasets_inner(
        &self,
        opts: &ReembedOptions,
        progress: Option<ProgressCallback>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<ReembedReport, StoreError> {
        let check_cancel = || -> Result<(), StoreError> {
            if Self::is_cancelled(cancel.as_ref()) {
                Err(StoreError::Cancelled("re-embedding cancelled".to_string()))
            } else {
                Ok(())
            }
        };
        check_cancel()?;
        Self::emit_progress(progress.as_ref(), "scanning_datasets", 0, 0);

        let started = std::time::Instant::now();
        let target_study = match opts.study_uid.as_deref().map(str::trim).filter(|s| !s.is_empty())
        {
            Some(raw) => Some(validate_sql_literal(raw, "study_instance_uid")?),
            None => None,
        };
        let batch_size = opts.batch_size.clamp(1, 256);

        let _guard = self.write_lock.lock().await;

        let Some(mut series_ds) = self.open_opt(&self.series_uri()).await? else {
            if let Some(st) = target_study {
                return Err(StoreError::NotFound(format!("study not found: {st}")));
            }
            return Ok(ReembedReport {
                embedder: self.embedder.name().to_string(),
                study_uid: None,
                series_reembedded: 0,
                frames_reembedded: 0,
                series_skipped: 0,
                frames_skipped: 0,
                series_version: 0,
                frames_version: 0,
                duration_ms: started.elapsed().as_millis() as u64,
            });
        };

        let series_rows_total = series_ds.count_rows(None).await?;
        if series_rows_total == 0 {
            if let Some(st) = target_study {
                return Err(StoreError::NotFound(format!("study not found: {st}")));
            }
            return Ok(ReembedReport {
                embedder: self.embedder.name().to_string(),
                study_uid: None,
                series_reembedded: 0,
                frames_reembedded: 0,
                series_skipped: 0,
                frames_skipped: 0,
                series_version: series_ds.version().version,
                frames_version: 0,
                duration_ms: started.elapsed().as_millis() as u64,
            });
        }

        let has_series_emb = series_ds.schema().field("series_embedding").is_some();
        let has_series_model = series_ds.schema().field("embedding_model").is_some();
        let mut s_proj = vec![
            "study_instance_uid",
            "series_instance_uid",
            "patient_id",
            "patient_name",
            "accession_number",
            "study_date",
            "study_description",
            "modality",
            "body_part_examined",
            "series_number",
            "series_description",
            "instance_count",
            "frame_count",
            "rows",
            "columns",
            "spacing_x_mm",
            "spacing_y_mm",
            "spacing_z_mm",
            "window_center_default",
            "window_width_default",
            "is_volumetric",
            "sr_text",
            "searchable_text",
            "updated_at_micros",
        ];
        if has_series_emb {
            s_proj.push("series_embedding");
        }
        if has_series_model {
            s_proj.push("embedding_model");
        }
        let mut s_scan = series_ds.scan();
        s_scan.with_row_id();
        s_scan.project(&s_proj)?;
        let s_batches: Vec<RecordBatch> = s_scan.try_into_stream().await?.try_collect().await?;

        let mut series_entries: Vec<SeriesReembedEntry> = Vec::new();
        let mut series_text_map: HashMap<(String, String), String> = HashMap::new();
        let mut target_series_count = 0usize;
        let mut series_skipped = 0usize;
        let mut frames_skipped = 0usize;
        let active_model = self.embedder.name().to_string();

        for batch in &s_batches {
            let rids = batch[ROW_ID].as_primitive::<UInt64Type>();
            let studies = batch["study_instance_uid"].as_string::<i32>();
            let series_uids = batch["series_instance_uid"].as_string::<i32>();
            let patient_ids = batch["patient_id"].as_string::<i32>();
            let patient_names = batch["patient_name"].as_string::<i32>();
            let accessions = batch["accession_number"].as_string::<i32>();
            let study_dates = batch["study_date"].as_string::<i32>();
            let study_descs = batch["study_description"].as_string::<i32>();
            let modalities = batch["modality"].as_string::<i32>();
            let body_parts = batch["body_part_examined"].as_string::<i32>();
            let series_nums = batch["series_number"].as_primitive::<Int32Type>();
            let series_descs = batch["series_description"].as_string::<i32>();
            let inst_counts = batch["instance_count"].as_primitive::<Int32Type>();
            let frame_counts = batch["frame_count"].as_primitive::<Int32Type>();
            let rows_col = batch["rows"].as_primitive::<Int32Type>();
            let cols_col = batch["columns"].as_primitive::<Int32Type>();
            let sp_xs = batch["spacing_x_mm"].as_primitive::<Float64Type>();
            let sp_ys = batch["spacing_y_mm"].as_primitive::<Float64Type>();
            let sp_zs = batch["spacing_z_mm"].as_primitive::<Float64Type>();
            let wcs = batch["window_center_default"].as_primitive::<Float64Type>();
            let wws = batch["window_width_default"].as_primitive::<Float64Type>();
            let is_vols = batch["is_volumetric"].as_boolean();
            let sr_texts = batch["sr_text"].as_string::<i32>();
            let search_texts = batch["searchable_text"].as_string::<i32>();
            let updated_ats = batch["updated_at_micros"].as_primitive::<Int64Type>();
            let emb_col = batch.column_by_name("series_embedding");
            let model_col = batch.column_by_name("embedding_model");

            for i in 0..batch.num_rows() {
                let st = studies.value(i).to_string();
                let sr = series_uids.value(i).to_string();
                let searchable = search_texts.value(i).to_string();
                if target_study.as_deref().is_none_or(|t| t == st) {
                    target_series_count += 1;
                }
                series_text_map.insert((st.clone(), sr.clone()), searchable.clone());
                let existing_emb = Self::extract_fixed_f32_row(emb_col, i);
                
                let existing_model = model_col.and_then(|c| {
                    let s = c.as_string::<i32>();
                    if s.is_null(i) {
                        None
                    } else {
                        Some(s.value(i).to_string())
                    }
                });
                
                let rec = SeriesRecord {
                    study_instance_uid: st,
                    series_instance_uid: sr,
                    patient_id: patient_ids.value(i).to_string(),
                    patient_name: patient_names.value(i).to_string(),
                    accession_number: accessions.value(i).to_string(),
                    study_date: study_dates.value(i).to_string(),
                    study_description: study_descs.value(i).to_string(),
                    modality: modalities.value(i).to_string(),
                    body_part_examined: body_parts.value(i).to_string(),
                    series_number: series_nums.value(i),
                    series_description: series_descs.value(i).to_string(),
                    instance_count: inst_counts.value(i),
                    frame_count: frame_counts.value(i),
                    rows: rows_col.value(i),
                    columns: cols_col.value(i),
                    spacing_x_mm: sp_xs.value(i),
                    spacing_y_mm: sp_ys.value(i),
                    spacing_z_mm: sp_zs.value(i),
                    window_center_default: wcs.value(i),
                    window_width_default: wws.value(i),
                    is_volumetric: is_vols.value(i),
                    sr_text: sr_texts.value(i).to_string(),
                    searchable_text: searchable,
                    embedding_model: None,
                    cohort_tags: Vec::new(),
                    series_embedding: None,
                    thumbnail_png: None,
                    updated_at_micros: updated_ats.value(i),
                    ..Default::default()
                };
                series_entries.push((rids.value(i), rec, existing_emb, existing_model));
            }
        }

        if let Some(st) = target_study.as_deref() {
            if target_series_count == 0 {
                return Err(StoreError::NotFound(format!("study not found: {st}")));
            }
        }

        let mut frames_reembedded = 0usize;
        let mut frames_version = 0u64;
        let mut sampled_frames_by_series: HashMap<(String, String), Vec<FrameRecord>> =
            HashMap::new();
        let mut target_counts_by_series: HashMap<(String, String), usize> = HashMap::new();

        let mut total_work = 0usize;
        let mut target_series_to_embed = 0usize;
        for (_, rec, _, existing_model) in &series_entries {
            if target_study
                .as_deref()
                .is_none_or(|t| t == rec.study_instance_uid)
                && (!opts.only_stale || existing_model.as_deref() != Some(&active_model))
            {
                target_series_to_embed += 1;
            }
        }

        if let Some(frames_ds) = self.open_opt(&self.frames_uri()).await? {
            if frames_ds.count_rows(None).await? > 0 {
                let has_frame_emb = frames_ds.schema().field("frame_embedding").is_some();
                let has_frame_model = frames_ds.schema().field("embedding_model").is_some();
                let mut f_proj = vec![
                    "study_instance_uid",
                    "series_instance_uid",
                    "sop_instance_uid",
                    "sop_class_uid",
                    "instance_number",
                    "frame_number",
                    "slice_sort_index",
                    "rows",
                    "columns",
                    "samples_per_pixel",
                    "bits_allocated",
                    "bits_stored",
                    "high_bit",
                    "pixel_representation",
                    "photometric_interpretation",
                    "transfer_syntax_uid",
                    "rescale_slope",
                    "rescale_intercept",
                    "window_center",
                    "window_width",
                    "slice_location",
                    "slice_thickness",
                    "pixel_spacing_row_mm",
                    "pixel_spacing_col_mm",
                    "ipp_x",
                    "ipp_y",
                    "ipp_z",
                    "iop",
                ];
                if has_frame_emb {
                    f_proj.push("frame_embedding");
                }
                if has_frame_model {
                    f_proj.push("embedding_model");
                }
                let mut f_scan = frames_ds.scan();
                f_scan.with_row_id();
                f_scan.project(&f_proj)?;
                let f_batches: Vec<RecordBatch> =
                    f_scan.try_into_stream().await?.try_collect().await?;

                let mut frame_vecs_by_rowid: RowVecModelMap = HashMap::new();
                let mut target_frames: Vec<(u64, FrameRecord)> = Vec::new();

                for batch in &f_batches {
                    let rids = batch[ROW_ID].as_primitive::<UInt64Type>();
                    let studies = batch["study_instance_uid"].as_string::<i32>();
                    let series_uids = batch["series_instance_uid"].as_string::<i32>();
                    let sops = batch["sop_instance_uid"].as_string::<i32>();
                    let sop_classes = batch["sop_class_uid"].as_string::<i32>();
                    let inst_nums = batch["instance_number"].as_primitive::<Int32Type>();
                    let fnums = batch["frame_number"].as_primitive::<Int32Type>();
                    let sort_idxs = batch["slice_sort_index"].as_primitive::<Int32Type>();
                    let rows_col = batch["rows"].as_primitive::<Int32Type>();
                    let cols_col = batch["columns"].as_primitive::<Int32Type>();
                    let spps = batch["samples_per_pixel"].as_primitive::<Int32Type>();
                    let bits_allocs = batch["bits_allocated"].as_primitive::<Int32Type>();
                    let bits_storeds = batch["bits_stored"].as_primitive::<Int32Type>();
                    let high_bits = batch["high_bit"].as_primitive::<Int32Type>();
                    let pix_reps = batch["pixel_representation"].as_primitive::<Int32Type>();
                    let photos = batch["photometric_interpretation"].as_string::<i32>();
                    let ts_uids = batch["transfer_syntax_uid"].as_string::<i32>();
                    let slopes = batch["rescale_slope"].as_primitive::<Float64Type>();
                    let intercepts = batch["rescale_intercept"].as_primitive::<Float64Type>();
                    let wcs = batch["window_center"].as_primitive::<Float64Type>();
                    let wws = batch["window_width"].as_primitive::<Float64Type>();
                    let slocs = batch["slice_location"].as_primitive::<Float64Type>();
                    let sthicks = batch["slice_thickness"].as_primitive::<Float64Type>();
                    let sp_rows = batch["pixel_spacing_row_mm"].as_primitive::<Float64Type>();
                    let sp_cols = batch["pixel_spacing_col_mm"].as_primitive::<Float64Type>();
                    let ipp_xs = batch["ipp_x"].as_primitive::<Float64Type>();
                    let ipp_ys = batch["ipp_y"].as_primitive::<Float64Type>();
                    let ipp_zs = batch["ipp_z"].as_primitive::<Float64Type>();
                    let iop_col = batch.column_by_name("iop");
                    let emb_col = batch.column_by_name("frame_embedding");
                    let model_col = batch.column_by_name("embedding_model");

                    for i in 0..batch.num_rows() {
                        let rid = rids.value(i);
                        let st = studies.value(i).to_string();
                        
                        let existing_model = model_col.and_then(|c| {
                            let s = c.as_string::<i32>();
                            if s.is_null(i) {
                                None
                            } else {
                                Some(s.value(i).to_string())
                            }
                        });
                        
                        if target_study.as_deref().is_some_and(|t| t != st) || (opts.only_stale && existing_model.as_deref() == Some(&active_model)) {
                            if let Some(existing) = Self::extract_fixed_f32_row(emb_col, i) {
                                frame_vecs_by_rowid.insert(rid, (existing, existing_model));
                            }
                            if target_study.as_deref().is_none_or(|t| t == st) {
                                frames_skipped += 1;
                            }
                            continue;
                        }
                        let sr = series_uids.value(i).to_string();
                        *target_counts_by_series
                            .entry((st.clone(), sr.clone()))
                            .or_insert(0) += 1;
                        let rec = FrameRecord {
                            study_instance_uid: st,
                            series_instance_uid: sr,
                            sop_instance_uid: sops.value(i).to_string(),
                            sop_class_uid: sop_classes.value(i).to_string(),
                            instance_number: inst_nums.value(i),
                            frame_number: fnums.value(i),
                            slice_sort_index: sort_idxs.value(i),
                            rows: rows_col.value(i),
                            columns: cols_col.value(i),
                            samples_per_pixel: spps.value(i),
                            bits_allocated: bits_allocs.value(i),
                            bits_stored: bits_storeds.value(i),
                            high_bit: high_bits.value(i),
                            pixel_representation: pix_reps.value(i),
                            photometric_interpretation: photos.value(i).to_string(),
                            transfer_syntax_uid: ts_uids.value(i).to_string(),
                            rescale_slope: slopes.value(i),
                            rescale_intercept: intercepts.value(i),
                            window_center: wcs.value(i),
                            window_width: wws.value(i),
                            slice_location: slocs.value(i),
                            slice_thickness: sthicks.value(i),
                            pixel_spacing_row_mm: sp_rows.value(i),
                            pixel_spacing_col_mm: sp_cols.value(i),
                            ipp_x: ipp_xs.value(i),
                            ipp_y: ipp_ys.value(i),
                            ipp_z: ipp_zs.value(i),
                            iop: Self::extract_iop_row(iop_col, i),
                            dicom_json_header: String::new(),
                            embedding_model: None,
                            frame_embedding: None,
                            pixel_bytes: Vec::new(),
                        };
                        target_frames.push((rid, rec));
                    }
                }

                total_work = (target_frames.len() + target_series_to_embed.max(1)).max(1);
                Self::emit_progress(progress.as_ref(), "embedding_frames", 0, total_work);

                let frames_arc = Arc::new(frames_ds);
                let mut seen_by_series: HashMap<(String, String), usize> = HashMap::new();
                for chunk in target_frames.chunks_mut(batch_size) {
                    check_cancel()?;
                    let row_ids: Vec<u64> = chunk.iter().map(|(rid, _)| *rid).collect();
                    let blobs = frames_arc.take_blobs(&row_ids, "pixel_frame_blob").await?;
                    for ((rid, frame), blob_opt) in chunk.iter_mut().zip(blobs) {
                        check_cancel()?;
                        if frame.rows <= 0 || frame.columns <= 0 {
                            continue;
                        }
                        if let Some(blob) = blob_opt {
                            frame.pixel_bytes = blob.read().await?.to_vec();
                        }
                        let key = (
                            frame.study_instance_uid.clone(),
                            frame.series_instance_uid.clone(),
                        );
                        let series_text =
                            series_text_map.get(&key).map(String::as_str).unwrap_or("");
                        let vec = self.embedder.embed_frame(frame, series_text).await?;
                        frame_vecs_by_rowid.insert(*rid, (vec, Some(active_model.clone())));
                        frames_reembedded += 1;

                        let total_in_series =
                            target_counts_by_series.get(&key).copied().unwrap_or(1);
                        let idx_in_series = *seen_by_series
                            .entry(key.clone())
                            .and_modify(|c| *c += 1)
                            .or_insert(0);
                        let step = (total_in_series / 8).max(1);
                        let bucket = sampled_frames_by_series.entry(key).or_default();
                        if bucket.len() < 8 && idx_in_series.is_multiple_of(step) {
                            bucket.push(frame.clone());
                        } else {
                            frame.pixel_bytes.clear();
                            frame.pixel_bytes.shrink_to(0);
                        }
                    }
                    Self::emit_progress(
                        progress.as_ref(),
                        "embedding_frames",
                        frames_reembedded,
                        total_work,
                    );
                }
                check_cancel()?;
                let mut frames_ds = Arc::try_unwrap(frames_arc).map_err(|_| {
                    StoreError::Io(std::io::Error::other(
                        "unexpected outstanding reference to frames dataset",
                    ))
                })?;

                if frames_reembedded > 0 {
                    Self::emit_progress(
                        progress.as_ref(),
                        "committing_frames",
                        frames_reembedded,
                        total_work,
                    );
                    Self::replace_embedding_and_model_columns(
                        &mut frames_ds,
                        "frame_embedding",
                        "sop_instance_uid",
                        Arc::new(frame_vecs_by_rowid),
                    )
                    .await?;
                    Self::ensure_frames_indexes(&mut frames_ds, true).await?;
                }
                frames_version = frames_ds.version().version;
                *self.frames_cache.write().await = Some(CachedDatasetHandle::new(Arc::new(frames_ds)));
            }
        }

        if total_work == 0 {
            total_work = target_series_to_embed.max(1);
        }
        let mut series_vecs_by_rowid: RowVecModelMap = HashMap::new();
        let mut series_reembedded = 0usize;
        for (rid, rec, existing_emb, existing_model) in &series_entries {
            check_cancel()?;
            let key = (
                rec.study_instance_uid.clone(),
                rec.series_instance_uid.clone(),
            );
            let frames_were_reembedded = target_counts_by_series.contains_key(&key) && frames_reembedded > 0;
            
            if target_study
                .as_deref()
                .is_some_and(|t| t != rec.study_instance_uid) || (opts.only_stale && existing_model.as_deref() == Some(&active_model) && !frames_were_reembedded)
            {
                if let Some(existing) = existing_emb {
                    series_vecs_by_rowid.insert(*rid, (existing.clone(), existing_model.clone()));
                }
                if target_study.as_deref().is_none_or(|t| t == rec.study_instance_uid) {
                    series_skipped += 1;
                }
                continue;
            }
            let sampled = sampled_frames_by_series
                .get(&key)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let vec = self.embedder.embed_series(rec, sampled).await?;
            series_vecs_by_rowid.insert(*rid, (vec, Some(active_model.clone())));
            series_reembedded += 1;
            Self::emit_progress(
                progress.as_ref(),
                "embedding_series",
                frames_reembedded + series_reembedded,
                total_work,
            );
        }

        check_cancel()?;
        if series_reembedded > 0 {
            Self::emit_progress(
                progress.as_ref(),
                "committing_series",
                frames_reembedded + series_reembedded,
                total_work,
            );
            Self::replace_embedding_and_model_columns(
                &mut series_ds,
                "series_embedding",
                "series_instance_uid",
                Arc::new(series_vecs_by_rowid),
            )
            .await?;
            Self::ensure_series_indexes(&mut series_ds, true).await?;
        }
        Self::emit_progress(progress.as_ref(), "completed", total_work, total_work);
        let series_version = series_ds.version().version;
        *self.series_cache.write().await = Some(CachedDatasetHandle::new(Arc::new(series_ds)));

        Ok(ReembedReport {
            embedder: self.embedder.name().to_string(),
            study_uid: target_study,
            series_reembedded,
            frames_reembedded,
            series_skipped,
            frames_skipped,
            series_version,
            frames_version,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Evaluates policy-driven study retention against `dicom_series.lance`,
    /// preserving any study protected by `exclude_tags`, and optionally deleting
    /// and compacting expired studies.
    pub async fn apply_retention_policy(
        &self,
        policy: &RetentionPolicy,
    ) -> Result<RetentionReport, StoreError> {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let now_unix_days = now_secs.div_euclid(86_400);

        let cutoff_date = resolve_retention_cutoff_date(
            policy.older_than_date.as_deref(),
            policy.max_age_days,
            now_unix_days,
        )?;
        let excluded_tags = normalize_cohort_tags(&policy.exclude_tags)?;
        let modality_filter = policy
            .modality
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("ALL"))
            .map(ToString::to_string);
        if let Some(ref m) = modality_filter {
            validate_sql_literal(m, "modality")?;
        }

        let studies = if let Some(dataset) = self.get_series_dataset().await? {
            if dataset.count_rows(None).await? == 0 {
                Vec::new()
            } else {
                let mut scanner = dataset.scan();
                scanner.project(&Self::series_projection_for(&dataset))?;
                let batches: Vec<RecordBatch> =
                    scanner.try_into_stream().await?.try_collect().await?;
                Self::group_studies(Self::extract_series_rows(&batches, None, false))
            }
        } else {
            Vec::new()
        };

        let (candidates, protected_by_tags) = select_retention_candidates(
            &studies,
            &cutoff_date,
            modality_filter.as_deref(),
            &excluded_tags,
        );
        let matched_studies = candidates.len();

        let mut deleted_studies = 0usize;
        let mut deleted_series = 0u64;
        let mut deleted_frames = 0u64;
        let mut compacted = false;

        if !policy.dry_run {
            for cand in &candidates {
                let rep = self.delete_study(&cand.study_instance_uid).await?;
                deleted_studies += 1;
                deleted_series += rep.series_deleted;
                deleted_frames += rep.frames_deleted;
            }
            if policy.compact_after && deleted_studies > 0 {
                let opts = MaintenanceOptions {
                    retain_versions: policy.retain_versions.max(1),
                    delete_unverified: true,
                    ..MaintenanceOptions::default()
                };
                let _ = self.compact_and_cleanup(&opts).await?;
                compacted = true;
            }
        }

        Ok(RetentionReport {
            dry_run: policy.dry_run,
            cutoff_date,
            excluded_tags,
            matched_studies,
            protected_by_tags,
            deleted_studies,
            deleted_series,
            deleted_frames,
            compacted,
            candidates,
        })
    }
}

fn default_retention_dry_run() -> bool {
    true
}

fn default_retention_retain_versions() -> usize {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionPolicy {
    #[serde(default)]
    pub older_than_date: Option<String>,
    #[serde(default)]
    pub max_age_days: Option<u32>,
    #[serde(default)]
    pub modality: Option<String>,
    #[serde(default)]
    pub exclude_tags: Vec<String>,
    #[serde(default = "default_retention_dry_run")]
    pub dry_run: bool,
    #[serde(default)]
    pub compact_after: bool,
    #[serde(default = "default_retention_retain_versions")]
    pub retain_versions: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            older_than_date: None,
            max_age_days: None,
            modality: None,
            exclude_tags: Vec::new(),
            dry_run: true,
            compact_after: false,
            retain_versions: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionCandidate {
    pub study_instance_uid: String,
    pub patient_id: String,
    pub study_date: String,
    pub modalities: Vec<String>,
    pub series_count: usize,
    pub frame_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionReport {
    pub dry_run: bool,
    pub cutoff_date: String,
    pub excluded_tags: Vec<String>,
    pub matched_studies: usize,
    pub protected_by_tags: usize,
    pub deleted_studies: usize,
    pub deleted_series: u64,
    pub deleted_frames: u64,
    pub compacted: bool,
    pub candidates: Vec<RetentionCandidate>,
}

/// Converts Unix epoch day count to an 8-digit `YYYYMMDD` civil date using Howard Hinnant's algorithm.
pub fn civil_yyyymmdd_from_unix_days(days_since_epoch: i64) -> String {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}{m:02}{d:02}")
}

fn parse_valid_yyyymmdd(raw: &str) -> Result<String, StoreError> {
    let cleaned = raw.trim().replace('-', "");
    if cleaned.len() != 8 || !cleaned.bytes().all(|b| b.is_ascii_digit()) {
        return Err(StoreError::InvalidInput(format!(
            "invalid retention date {raw:?}: expected YYYYMMDD or YYYY-MM-DD"
        )));
    }
    let year: u32 = cleaned[0..4]
        .parse()
        .map_err(|_| StoreError::InvalidInput(format!("invalid retention year in {raw:?}")))?;
    let month: u32 = cleaned[4..6]
        .parse()
        .map_err(|_| StoreError::InvalidInput(format!("invalid retention month in {raw:?}")))?;
    let day: u32 = cleaned[6..8]
        .parse()
        .map_err(|_| StoreError::InvalidInput(format!("invalid retention day in {raw:?}")))?;
    if !(1900..=2999).contains(&year) || !(1..=12).contains(&month) {
        return Err(StoreError::InvalidInput(format!(
            "out-of-range retention date {raw:?}"
        )));
    }
    let is_leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap { 29 } else { 28 },
        _ => unreachable!(),
    };
    if day < 1 || day > max_day {
        return Err(StoreError::InvalidInput(format!(
            "invalid calendar day in retention date {raw:?}"
        )));
    }
    Ok(cleaned)
}

/// Resolves the strict `YYYYMMDD` cutoff date from optional `older_than_date` and/or `max_age_days`.
pub fn resolve_retention_cutoff_date(
    older_than_date: Option<&str>,
    max_age_days: Option<u32>,
    now_unix_days: i64,
) -> Result<String, StoreError> {
    let explicit = older_than_date
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_valid_yyyymmdd)
        .transpose()?;
    let rolling = max_age_days.map(|days| civil_yyyymmdd_from_unix_days(now_unix_days - i64::from(days)));

    match (explicit, rolling) {
        (None, None) => Err(StoreError::InvalidInput(
            "retention policy requires older_than_date and/or max_age_days".to_string(),
        )),
        (Some(d), None) | (None, Some(d)) => Ok(d),
        (Some(d1), Some(d2)) => Ok(d1.min(d2)),
    }
}

/// Selects studies strictly older than `cutoff_yyyymmdd`, skipping any study protected by `exclude_tags`.
pub fn select_retention_candidates(
    studies: &[StudySummary],
    cutoff_yyyymmdd: &str,
    modality: Option<&str>,
    exclude_tags: &[String],
) -> (Vec<RetentionCandidate>, usize) {
    let exclude_set: BTreeSet<String> = exclude_tags
        .iter()
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mod_filter = modality
        .map(str::trim)
        .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("ALL"));

    let mut candidates = Vec::new();
    let mut protected_by_tags = 0usize;

    for study in studies {
        let normalized_date = study.study_date.trim().replace('-', "");
        if normalized_date.len() != 8
            || !normalized_date.bytes().all(|b| b.is_ascii_digit())
            || normalized_date.as_str() >= cutoff_yyyymmdd
        {
            continue;
        }
        if let Some(m) = mod_filter {
            if !study.modalities.iter().any(|sm| sm.eq_ignore_ascii_case(m)) {
                continue;
            }
        }
        if !exclude_set.is_empty()
            && study
                .series
                .iter()
                .any(|s| s.cohort_tags.iter().any(|t| exclude_set.contains(t)))
        {
            protected_by_tags += 1;
            continue;
        }

        let frame_count = study.series.iter().map(|s| i64::from(s.frame_count)).sum();
        candidates.push(RetentionCandidate {
            study_instance_uid: study.study_instance_uid.clone(),
            patient_id: study.patient_id.clone(),
            study_date: normalized_date,
            modalities: study.modalities.clone(),
            series_count: study.series.len(),
            frame_count,
        });
    }

    candidates.sort_by(|a, b| {
        a.study_date
            .cmp(&b.study_date)
            .then_with(|| a.study_instance_uid.cmp(&b.study_instance_uid))
    });
    (candidates, protected_by_tags)
}

fn sops_sort_key(idx: i32) -> i32 {
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_wado_bulkdata_uri_skips_non_pixel_and_chooses_vr() {
        let mut non_pixel = serde_json::json!({ "00080060": { "vr": "CS", "Value": ["SR"] } });
        DicomLanceStore::inject_wado_bulkdata_uri(&mut non_pixel, "1.2", "1.2.3", "1.2.3.4", 0, 16);
        assert!(non_pixel.get("7FE00010").is_none());

        let mut ct16 = serde_json::json!({ "00080060": { "vr": "CS", "Value": ["CT"] } });
        DicomLanceStore::inject_wado_bulkdata_uri(&mut ct16, "1.2", "1.2.3", "1.2.3.4", 512, 16);
        assert_eq!(ct16["7FE00010"]["vr"], "OW");
        assert_eq!(
            ct16["7FE00010"]["BulkDataURI"],
            "/dicomweb/studies/1.2/series/1.2.3/instances/1.2.3.4/bulkdata/7FE00010"
        );

        let mut seg8 = serde_json::json!({ "00080060": { "vr": "CS", "Value": ["SEG"] } });
        DicomLanceStore::inject_wado_bulkdata_uri(&mut seg8, "1.2", "1.2.3", "1.2.3.5", 64, 8);
        assert_eq!(seg8["7FE00010"]["vr"], "OB");
    }

    #[test]
    fn storage_options_and_warehouse_uri_resolution_match_cloud_and_minio_envs() {
        let (scheme, opts) = build_storage_options(
            Some("http://minio.local:9000"),
            Some("us-east-1"),
            Some("ak"),
            Some("sk"),
            None,
        );
        assert_eq!(scheme, "s3");
        assert_eq!(opts.get("aws_endpoint").map(String::as_str), Some("http://minio.local:9000"));
        assert_eq!(opts.get("aws_allow_http").map(String::as_str), Some("true"));
        assert_eq!(
            opts.get("aws_virtual_hosted_style_request").map(String::as_str),
            Some("false")
        );
        assert_eq!(opts.get("aws_region").map(String::as_str), Some("us-east-1"));
        assert_eq!(opts.get("aws_access_key_id").map(String::as_str), Some("ak"));
        assert_eq!(opts.get("aws_secret_access_key").map(String::as_str), Some("sk"));

        let (https_scheme, https_opts) = build_storage_options(
            Some("https://s3.example.org"),
            None,
            None,
            None,
            None,
        );
        assert_eq!(https_scheme, "s3");
        assert!(!https_opts.contains_key("aws_allow_http"));

        let (gcs_scheme, gcs_opts) = build_storage_options(None, None, None, None, None);
        assert_eq!(gcs_scheme, "gs");
        assert!(gcs_opts.is_empty());

        let (az_scheme, _) = build_storage_options(None, None, None, None, Some("az"));
        assert_eq!(az_scheme, "az");

        assert_eq!(
            translate_storage_uri("storage://lakehouse-dev/wh/", "s3"),
            "s3://lakehouse-dev/wh"
        );
        assert_eq!(
            translate_storage_uri("storage://lakehouse-dev/wh/", ""),
            "gs://lakehouse-dev/wh"
        );
        assert_eq!(
            resolve_warehouse_root("storage://lakehouse-dev/wh/lance/", "gs"),
            "gs://lakehouse-dev/wh/lance"
        );
        assert_eq!(
            resolve_warehouse_store_uri("storage://lakehouse-dev/wh", "s3", Some("east-clinic-01"))
                .unwrap(),
            (
                "s3://lakehouse-dev/wh/lance/tenant_east_clinic_01".to_string(),
                Some("tenant_east_clinic_01".to_string())
            )
        );
    }

    #[test]
    fn tenant_slug_validation_enforces_strict_lowercase_alnum_hyphens() {
        assert_eq!(normalize_tenant_database("a").unwrap(), "tenant_a");
        assert_eq!(normalize_tenant_database("demo").unwrap(), "tenant_demo");
        assert_eq!(
            normalize_tenant_database("east-clinic-01").unwrap(),
            "tenant_east_clinic_01"
        );

        for bad in ["", "-bad", "bad-", "Upper", "bad_under", "../escape"] {
            assert!(
                normalize_tenant_database(bad).is_err(),
                "expected rejection for slug {bad:?}"
            );
        }
        let too_long = "a".repeat(64);
        assert!(normalize_tenant_database(&too_long).is_err());
    }

    #[tokio::test]
    async fn opt_in_directory_namespace_registration_is_idempotent_and_disabled_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let wh_default = dir.path().join("wh_default");
        let wh_reg = dir.path().join("wh_reg");

        let make_batch = || {
            let rec = SeriesRecord {
                study_instance_uid: "1.2.3.400".to_string(),
                series_instance_uid: "1.2.3.400.1".to_string(),
                modality: "CT".to_string(),
                ..Default::default()
            };
            vec![IngestedSeries {
                series: rec,
                frames: Vec::new(),
            }]
        };

        let store_default = DicomLanceStore::from_warehouse_uri(
            &wh_default.to_string_lossy(),
            "gs",
            Some("clinic-a"),
            HashMap::new(),
            false,
        )
        .unwrap();
        store_default.ingest(&make_batch()).await.unwrap();
        assert!(wh_default.join("lance/tenant_clinic_a/dicom_series.lance").exists());
        assert!(!wh_default.join("lance/__manifest").exists());

        let store_reg = DicomLanceStore::from_warehouse_uri(
            &wh_reg.to_string_lossy(),
            "gs",
            Some("clinic-a"),
            HashMap::new(),
            true,
        )
        .unwrap();
        store_reg.ingest(&make_batch()).await.unwrap();
        assert!(wh_reg.join("lance/__manifest").exists());

        // Second ingest remains idempotent when namespace & table already exist.
        let store_reg2 = DicomLanceStore::from_warehouse_uri(
            &wh_reg.to_string_lossy(),
            "gs",
            Some("clinic-a"),
            HashMap::new(),
            true,
        )
        .unwrap();
        store_reg2.ingest(&make_batch()).await.unwrap();

        let ns = DirectoryNamespaceBuilder::new(wh_reg.join("lance").to_string_lossy().to_string())
            .manifest_enabled(true)
            .build()
            .await
            .unwrap();
        let mut list_req = lance_namespace::models::ListTablesRequest::new();
        list_req.id = Some(vec!["tenant_clinic_a".to_string()]);
        let tables = ns.list_tables(list_req).await.unwrap();
        assert!(tables.tables.contains(&"dicom_series".to_string()));
    }

    #[tokio::test]
    async fn cache_ttl_refreshes_dataset_handles_across_separate_store_instances() {
        let dir = tempfile::TempDir::new().unwrap();
        let writer = DicomLanceStore::new(dir.path());
        let reader = DicomLanceStore::new(dir.path())
            .with_cache_ttl(Some(Duration::from_millis(25)));

        let batch1 = IngestedSeries {
            series: SeriesRecord {
                study_instance_uid: "1.2.3.100".to_string(),
                series_instance_uid: "1.2.3.100.1".to_string(),
                modality: "CT".to_string(),
                ..Default::default()
            },
            frames: Vec::new(),
        };

        writer.ingest(std::slice::from_ref(&batch1)).await.unwrap();
        let s1 = reader.get_stats().await.unwrap();
        assert_eq!(s1.series_dataset.row_count, 1);

        // Writer commits a second series on a separate store handle.
        let mut batch2 = batch1;
        batch2.series.study_instance_uid = "1.2.3.200".to_string();
        batch2.series.series_instance_uid = "1.2.3.200.1".to_string();
        writer.ingest(&[batch2]).await.unwrap();

        // Wait past cache TTL — reader must see row_count == 2 WITHOUT invalidate_cache().
        tokio::time::sleep(Duration::from_millis(40)).await;
        let s2 = reader.get_stats().await.unwrap();
        assert_eq!(s2.series_dataset.row_count, 2);
    }

    #[tokio::test]
    async fn find_committed_sops_returns_matching_sop_class_map() {
        let dir = tempfile::tempdir().unwrap();
        let store = DicomLanceStore::new(dir.path().join("lake"));

        // Empty input and missing dataset both return empty maps cleanly.
        assert!(store.find_committed_sops(&[]).await.unwrap().is_empty());
        assert!(store
            .find_committed_sops(&["1.2.3.999".to_string()])
            .await
            .unwrap()
            .is_empty());

        let phantom_dir = dir.path().join("phantoms");
        let files = crate::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
        let raw_bytes: Vec<bytes::Bytes> = files
            .iter()
            .take(2)
            .map(|p| bytes::Bytes::from(std::fs::read(p).unwrap()))
            .collect();
        let parsed = crate::dicom_ingest::parse_dicom_instances_with_deid(&raw_bytes, None).unwrap();
        let expected_sops: Vec<String> = parsed
            .iter()
            .flat_map(|s| s.frames.iter().map(|f| f.sop_instance_uid.clone()))
            .collect();
        let expected_class = parsed[0].frames[0].sop_class_uid.clone();
        assert!(!expected_sops.is_empty());

        store.ingest(&parsed).await.unwrap();

        let mut query = expected_sops.clone();
        query.push("1.2.3.999.does.not.exist".to_string());
        let found = store.find_committed_sops(&query).await.unwrap();
        assert_eq!(found.len(), expected_sops.len());
        for sop in &expected_sops {
            assert_eq!(found.get(sop), Some(&expected_class));
        }
        assert!(!found.contains_key("1.2.3.999.does.not.exist"));
    }
}
