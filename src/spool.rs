use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileDicomObject, FileMetaTableBuilder, InMemDicomObject, OpenFileOptions};
use futures::stream::{self, StreamExt, TryStreamExt};
use lance::io::{ObjectStore, ObjectStoreParams, ObjectStoreRegistry, StorageOptionsAccessor};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Notify};

use crate::deid::DeidConfig;
use crate::dicom_ingest::{parse_dicom_instances_with_deid, IngestError, IngestedSeries};
use crate::metrics::AppMetrics;
use crate::store::{DicomLanceStore, StoreError};
use crate::webhooks::WebhookDispatcher;

/// Controls how DIMSE C-STORE studies are ingested and stored by the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngestMode {
    /// Legacy full Lance ingestion (metadata + decoded PixelData frames).
    #[default]
    Lance,
    /// Metadata + SR/SEG/GSPS only: strips PixelData `(7FE0,0010)` from image SOPs before Lance commit.
    HeaderOnly,
    /// Stages atomic Part 10 files to disk + emits `manifest.json` and `study.assembled` webhook; skips Lance write.
    Staging,
    /// Stages Part 10 files + writes Lance + emits `manifest.json` and `study.assembled` webhook.
    Both,
}

impl IngestMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "lance" => Ok(Self::Lance),
            "header_only" | "headeronly" => Ok(Self::HeaderOnly),
            "staging" => Ok(Self::Staging),
            "both" => Ok(Self::Both),
            other => Err(format!(
                "unsupported ingest mode {other:?}; expected lance, header_only, staging, or both"
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Lance => "lance",
            Self::HeaderOnly => "header_only",
            Self::Staging => "staging",
            Self::Both => "both",
        }
    }

    pub fn writes_lance(&self) -> bool {
        matches!(self, Self::Lance | Self::HeaderOnly | Self::Both)
    }

    pub fn stages_part10(&self) -> bool {
        matches!(self, Self::Staging | Self::Both)
    }

    pub fn strips_pixel_data_for_images(&self) -> bool {
        matches!(self, Self::HeaderOnly)
    }
}

impl fmt::Display for IngestMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Returns `true` for non-pixel clinical/AI result SOP classes (SR, KOS, GSPS, SEG, RTSTRUCT,
/// Encapsulated Docs) whose full dataset should be preserved even in `header_only` mode.
pub fn is_non_pixel_result_sop_class(sop_class_uid: &str) -> bool {
    let uid = sop_class_uid.trim();
    uid.starts_with("1.2.840.10008.5.1.4.1.1.88.")
        || uid.starts_with("1.2.840.10008.5.1.4.1.1.11.")
        || uid.starts_with("1.2.840.10008.5.1.4.1.1.66.")
        || uid.starts_with("1.2.840.10008.5.1.4.1.1.104.")
        || uid == "1.2.840.10008.5.1.4.1.1.481.3"
        || uid == "1.2.840.10008.5.1.4.1.1.67"
        || uid == "1.2.840.10008.5.1.4.1.1.131"
}

#[derive(Debug, thiserror::Error)]
pub enum SpoolError {
    #[error("spool configuration error: {0}")]
    Config(String),
    #[error("spool I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("spool JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("spool DICOM error: {0}")]
    Dicom(String),
    #[error("spool ingest error: {0}")]
    Ingest(#[from] IngestError),
    #[error("spool store error: {0}")]
    Store(#[from] StoreError),
    #[error("spool background task join error: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error("spool backpressure: {0}")]
    Backpressure(String),
    #[error("staging object-store error: {0}")]
    StagingObjectStore(String),
}

impl From<dicom_object::ReadError> for SpoolError {
    fn from(err: dicom_object::ReadError) -> Self {
        Self::Dicom(err.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct SpoolConfig {
    pub spool_dir: PathBuf,
    /// Optional object-storage URI prefix used when emitting `manifest_claim_uri`
    /// on `study.assembled` webhooks. Direct object-store URIs (`s3://`, `s3a://`,
    /// `gs://`, `az://`, `abfs://`, `abfss://`, `file://`, `memory://`) upload
    /// staged Part-10 files and `manifest.json` natively and support remote read
    /// fallback; logical `storage://` URIs rewrite `manifest_claim_uri` only.
    /// Defaults to `file://<canonical_manifest_path>` when unset.
    pub staging_uri: Option<String>,
    /// Optional object-store options (e.g. `aws_endpoint`, `aws_access_key_id`,
    /// `aws_secret_access_key`, `aws_region`, `aws_allow_http`) used when
    /// `staging_uri` points to a direct object-store backend.
    pub staging_storage_options: HashMap<String, String>,
    pub ingest_mode: IngestMode,
    pub grace_ms: u64,
    pub idle_debounce_ms: u64,
    pub max_study_wait_ms: u64,
    pub scan_interval_ms: u64,
    pub deid: Option<DeidConfig>,
    pub max_history_entries: usize,
    pub max_inflight_bytes: usize,
}

impl Default for SpoolConfig {
    fn default() -> Self {
        Self {
            spool_dir: PathBuf::from("./tomo-spool"),
            staging_uri: None,
            staging_storage_options: HashMap::new(),
            ingest_mode: IngestMode::Lance,
            grace_ms: 500,
            idle_debounce_ms: 5_000,
            max_study_wait_ms: 60_000,
            scan_interval_ms: 100,
            deid: None,
            max_history_entries: 10_000,
            max_inflight_bytes: 512 * 1024 * 1024,
        }
    }
}

const STAGING_UPLOAD_CONCURRENCY: usize = 8;
const STAGING_UPLOAD_BACKOFFS_MS: [u64; 3] = [0, 100, 400];

/// Returns `true` when `uri` uses a direct object-store scheme supported for
/// native staging upload and remote read fallback (excluding symbolic `storage://`).
pub fn is_object_store_staging_uri(uri: &str) -> bool {
    let Some((scheme, _)) = uri.trim().split_once("://") else {
        return false;
    };
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "s3" | "s3a" | "gs" | "az" | "abfs" | "abfss" | "file" | "memory"
    )
}

fn annotate_cloud_feature_hint(uri: &str, err: impl fmt::Display) -> String {
    let msg = err.to_string();
    let scheme = uri
        .trim()
        .split_once("://")
        .map(|(s, _)| s.to_ascii_lowercase())
        .unwrap_or_default();
    match scheme.as_str() {
        "s3" | "s3a" if cfg!(not(feature = "cloud-s3")) => {
            format!("{msg} (rebuild tomo with --features cloud-s3)")
        }
        "gs" if cfg!(not(feature = "cloud-gcs")) => {
            format!("{msg} (rebuild tomo with --features cloud-gcs)")
        }
        "az" | "abfs" | "abfss" if cfg!(not(feature = "cloud-azure")) => {
            format!("{msg} (rebuild tomo with --features cloud-azure)")
        }
        _ => msg,
    }
}

#[derive(Debug, Clone)]
pub enum SpoolPayload {
    Part10Bytes(Bytes),
    StagedFile(PathBuf),
}

#[derive(Debug, Clone)]
pub struct SopEnvelope {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
    pub transfer_syntax_uid: String,
    pub study_instance_uid: Option<String>,
    pub series_instance_uid: Option<String>,
    pub calling_ae: Option<String>,
    pub called_ae: Option<String>,
    pub association_id: Option<u64>,
    pub payload: SpoolPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcceptOutcome {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub staged_path: PathBuf,
    pub pending_study_sops: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestSeriesEntry {
    pub series_instance_uid: String,
    pub modality: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_number: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer_model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_serial_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanner_software_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub convolution_kernel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconstruction_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice_thickness_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctdi_vol: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub institution_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub station_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_time: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub referenced_series_uids: Vec<String>,
    pub instance_count: i32,
    pub frame_count: i32,
    pub rows: i32,
    pub columns: i32,
    pub spacing_x_mm: f64,
    pub spacing_y_mm: f64,
    pub spacing_z_mm: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub staged_part10_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StudyManifest {
    pub schema_version: String,
    pub study_instance_uid: String,
    pub study_uid_sha256: String,
    pub ingest_mode: IngestMode,
    pub assembled_at_micros: i64,
    pub receive_count: u64,
    pub is_duplicate_resend: bool,
    pub series_uid_set_hash: String,
    pub sop_count: usize,
    pub lance_series_ingested: usize,
    pub lance_frames_ingested: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calling_aes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub called_aes: Vec<String>,
    pub series: Vec<ManifestSeriesEntry>,
}

/// Zero-PHI per-series acquisition summary emitted in `study.assembled` webhooks.
/// Strictly excludes raw DICOM UIDs, `series_description`, `device_serial_number`,
/// `institution_name`, `station_name`, dates, and patient identifiers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ZeroPhiSeriesSummary {
    pub series_uid_sha256: String,
    pub modality: String,
    pub instance_count: i32,
    pub frame_count: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub convolution_kernel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconstruction_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice_thickness_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer_model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctdi_vol: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssembledStudySummary {
    pub study_uid_sha256: String,
    pub series_uid_set_hash: String,
    pub manifest_path: PathBuf,
    pub manifest_claim_uri: String,
    pub ingest_mode: IngestMode,
    pub sop_count: usize,
    pub series_count: usize,
    pub modalities: Vec<String>,
    pub calling_aes: Vec<String>,
    pub called_aes: Vec<String>,
    pub receive_count: u64,
    pub is_duplicate_resend: bool,
    pub lance_series_ingested: usize,
    pub lance_frames_ingested: usize,
    pub assembled_at_micros: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub series: Vec<ZeroPhiSeriesSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum JournalEntry {
    SopReceived {
        study_uid: String,
        study_uid_sha256: String,
        series_uid: String,
        sop_class_uid: String,
        sop_instance_uid: String,
        transfer_syntax_uid: String,
        rel_staged_path: String,
        #[serde(default)]
        calling_ae: Option<String>,
        #[serde(default)]
        called_ae: Option<String>,
        ts_micros: i64,
    },
    StudyAssembled {
        study_uid: String,
        study_uid_sha256: String,
        series_uid_set_hash: String,
        receive_count: u64,
        ts_micros: i64,
    },
}

#[derive(Debug, Clone)]
struct PendingSop {
    series_uid: String,
    sop_class_uid: String,
    sop_instance_uid: String,
    rel_staged_path: String,
    staged_path: PathBuf,
    calling_ae: Option<String>,
    called_ae: Option<String>,
    cached_bytes: Option<Bytes>,
}

#[derive(Debug)]
struct PendingStudy {
    study_uid: String,
    study_uid_sha256: String,
    first_seen_at: Instant,
    last_sop_at: Instant,
    released_at: Option<Instant>,
    active_associations: BTreeSet<u64>,
    sops: BTreeMap<String, PendingSop>,
}

#[derive(Debug, Clone)]
struct ResendHistory {
    series_uid_set_hash: String,
    receive_count: u64,
}

const MAX_RECENT_ASSEMBLIES: usize = 50;
const MAX_RECENT_REPLAY_SUMMARIES: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpoolInflightStudySnapshot {
    pub study_uid_sha256: String,
    pub sop_count: usize,
    pub active_associations: usize,
    pub age_ms: u64,
    pub idle_ms: u64,
    pub released: bool,
    #[serde(default)]
    pub calling_aes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpoolRecentAssembly {
    pub study_uid_sha256: String,
    pub ingest_mode: IngestMode,
    pub sop_count: usize,
    pub series_count: usize,
    #[serde(default)]
    pub modalities: Vec<String>,
    #[serde(default)]
    pub calling_aes: Vec<String>,
    pub receive_count: u64,
    pub is_duplicate_resend: bool,
    pub lance_series_ingested: usize,
    pub lance_frames_ingested: usize,
    pub assembled_at_micros: i64,
}

impl From<&AssembledStudySummary> for SpoolRecentAssembly {
    fn from(summary: &AssembledStudySummary) -> Self {
        Self {
            study_uid_sha256: summary.study_uid_sha256.clone(),
            ingest_mode: summary.ingest_mode,
            sop_count: summary.sop_count,
            series_count: summary.series_count,
            modalities: summary.modalities.clone(),
            calling_aes: summary.calling_aes.clone(),
            receive_count: summary.receive_count,
            is_duplicate_resend: summary.is_duplicate_resend,
            lance_series_ingested: summary.lance_series_ingested,
            lance_frames_ingested: summary.lance_frames_ingested,
            assembled_at_micros: summary.assembled_at_micros,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpoolStatusSnapshot {
    pub enabled: bool,
    pub ingest_mode: IngestMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spool_dir: Option<String>,
    pub grace_ms: u64,
    pub idle_debounce_ms: u64,
    pub max_study_wait_ms: u64,
    pub inflight_bytes: u64,
    pub max_inflight_bytes: usize,
    pub inflight_utilization_pct: f64,
    pub inflight_studies_count: usize,
    #[serde(default)]
    pub inflight_studies: Vec<SpoolInflightStudySnapshot>,
    pub assembled_history_entries: usize,
    pub max_history_entries: usize,
    #[serde(default)]
    pub recent_assemblies: Vec<SpoolRecentAssembly>,
}

impl SpoolStatusSnapshot {
    pub fn disabled(ingest_mode: IngestMode) -> Self {
        Self {
            enabled: false,
            ingest_mode,
            spool_dir: None,
            grace_ms: 0,
            idle_debounce_ms: 0,
            max_study_wait_ms: 0,
            inflight_bytes: 0,
            max_inflight_bytes: 0,
            inflight_utilization_pct: 0.0,
            inflight_studies_count: 0,
            inflight_studies: Vec::new(),
            assembled_history_entries: 0,
            max_history_entries: 0,
            recent_assemblies: Vec::new(),
        }
    }
}

#[derive(Debug, Default)]
struct SpoolState {
    pending: BTreeMap<String, PendingStudy>,
    assembled_history: BTreeMap<String, ResendHistory>,
    hash_to_study_uid: BTreeMap<String, String>,
    history_order: VecDeque<String>,
    recent_assemblies: VecDeque<SpoolRecentAssembly>,
    recent_summaries: VecDeque<AssembledStudySummary>,
    committed_sops: HashMap<String, String>,
    committed_sop_order: VecDeque<String>,
}

impl SpoolState {
    fn record_committed_sop(&mut self, sop_uid: String, sop_class_uid: String, max_sops: usize) {
        if !self.committed_sops.contains_key(&sop_uid) {
            self.committed_sop_order.push_back(sop_uid.clone());
        }
        self.committed_sops.insert(sop_uid, sop_class_uid);
        if max_sops > 0 {
            while self.committed_sops.len() > max_sops {
                if let Some(oldest) = self.committed_sop_order.pop_front() {
                    self.committed_sops.remove(&oldest);
                } else {
                    break;
                }
            }
        }
    }

    fn record_assembled_history(
        &mut self,
        study_uid_sha256: String,
        entry: ResendHistory,
        max_entries: usize,
    ) {
        if !self.assembled_history.contains_key(&study_uid_sha256) {
            self.history_order.push_back(study_uid_sha256.clone());
        }
        self.assembled_history.insert(study_uid_sha256, entry);
        if max_entries > 0 {
            while self.assembled_history.len() > max_entries {
                if let Some(oldest) = self.history_order.pop_front() {
                    self.assembled_history.remove(&oldest);
                    self.hash_to_study_uid.remove(&oldest);
                } else {
                    break;
                }
            }
        }
    }
}

impl fmt::Debug for StudySpooler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StudySpooler")
            .field("spool_dir", &self.config.spool_dir)
            .field("ingest_mode", &self.config.ingest_mode)
            .finish()
    }
}

pub struct StudySpooler {
    config: SpoolConfig,
    store: Option<Arc<DicomLanceStore>>,
    webhooks: Option<Arc<WebhookDispatcher>>,
    metrics: Option<Arc<AppMetrics>>,
    object_store_registry: Arc<ObjectStoreRegistry>,
    staging_store_pin: Mutex<Option<Arc<ObjectStore>>>,
    state: Mutex<SpoolState>,
    journal_lock: Mutex<()>,
    flush_lock: Mutex<()>,
    shutdown_flag: AtomicBool,
    wake: Notify,
    next_seq: AtomicU64,
    inflight_bytes: AtomicU64,
    assembled_tx: tokio::sync::broadcast::Sender<AssembledStudySummary>,
    bg_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

fn now_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

pub fn sha256_hex(input: &str) -> String {
    use std::fmt::Write as _;
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn is_sha256_hex(input: &str) -> bool {
    let trimmed = input.trim();
    trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

fn short_hash_16(hex_str: &str) -> &str {
    &hex_str[..hex_str.len().min(16)]
}

fn resolve_safe_staged_path(spool_dir: &Path, raw: &str) -> Result<PathBuf, SpoolError> {
    use std::path::Component;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SpoolError::Config("empty staged path in manifest".to_string()));
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return Err(SpoolError::Config(format!(
            "staged path must be relative to spool_dir: {trimmed}"
        )));
    }
    for comp in rel.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            return Err(SpoolError::Config(format!(
                "staged path escapes spool_dir: {trimmed}"
            )));
        }
    }
    let joined = spool_dir.join(rel);
    if spool_dir.exists() && joined.exists() {
        let canon_root = fs::canonicalize(spool_dir)?;
        let canon_path = fs::canonicalize(&joined)?;
        if !canon_path.starts_with(&canon_root) {
            return Err(SpoolError::Config(format!(
                "staged path escapes spool_dir via symlink: {trimmed}"
            )));
        }
        return Ok(canon_path);
    }
    Ok(joined)
}

fn opt_tag_str(obj: &InMemDicomObject, tag: dicom_core::Tag) -> Option<String> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    let s = elem.to_str().ok()?;
    let trimmed = s.trim().trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Serializes a header-only `FileDicomObject` (after `read_until(tags::PIXEL_DATA)`) into clean Explicit VR LE Part 10 bytes.
pub fn serialize_header_only_obj(
    mut obj: FileDicomObject<InMemDicomObject>,
    fallback_sop_class_uid: &str,
    fallback_sop_instance_uid: &str,
) -> Result<Bytes, SpoolError> {
    obj.remove_element(tags::PIXEL_DATA);
    let sop_class = opt_tag_str(&obj, tags::SOP_CLASS_UID)
        .unwrap_or_else(|| fallback_sop_class_uid.to_string());
    let sop_inst = opt_tag_str(&obj, tags::SOP_INSTANCE_UID)
        .unwrap_or_else(|| fallback_sop_instance_uid.to_string());
    let inner = obj.into_inner();
    let rebuilt = inner
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(sop_class)
                .media_storage_sop_instance_uid(sop_inst),
        )
        .map_err(|e| SpoolError::Dicom(e.to_string()))?;
    let mut out = Vec::with_capacity(4096);
    rebuilt
        .write_all(&mut out)
        .map_err(|e| SpoolError::Dicom(e.to_string()))?;
    Ok(Bytes::from(out))
}

/// Strips PixelData `(7FE0,0010)` from in-memory Part 10 bytes using `OpenFileOptions::read_until(tags::PIXEL_DATA)`.
pub fn strip_pixel_data_from_part10_bytes(
    raw_part10: &[u8],
    sop_class_uid: &str,
    sop_instance_uid: &str,
) -> Result<Bytes, SpoolError> {
    let obj = OpenFileOptions::new()
        .read_until(tags::PIXEL_DATA)
        .from_reader(Cursor::new(raw_part10))?;
    serialize_header_only_obj(obj, sop_class_uid, sop_instance_uid)
}

/// Reads a Part 10 file on disk only up to `(7FE0,0010)` and serializes header-only Part 10 bytes.
pub fn strip_pixel_data_from_part10_file(
    path: &Path,
    sop_class_uid: &str,
    sop_instance_uid: &str,
) -> Result<Bytes, SpoolError> {
    let obj = OpenFileOptions::new()
        .read_until(tags::PIXEL_DATA)
        .open_file(path)?;
    serialize_header_only_obj(obj, sop_class_uid, sop_instance_uid)
}

fn extract_study_series_uids_from_reader<R: std::io::Read>(
    reader: R,
) -> Result<(String, String), SpoolError> {
    let obj = OpenFileOptions::new()
        .read_until(tags::PIXEL_DATA)
        .from_reader(reader)?;
    let study_uid = opt_tag_str(&obj, tags::STUDY_INSTANCE_UID)
        .ok_or_else(|| SpoolError::Dicom("missing StudyInstanceUID (0020,000D)".to_string()))?;
    let series_uid = opt_tag_str(&obj, tags::SERIES_INSTANCE_UID)
        .ok_or_else(|| SpoolError::Dicom("missing SeriesInstanceUID (0020,000E)".to_string()))?;
    Ok((study_uid, series_uid))
}

fn extract_study_series_uids_from_file(path: &Path) -> Result<(String, String), SpoolError> {
    let obj = OpenFileOptions::new()
        .read_until(tags::PIXEL_DATA)
        .open_file(path)?;
    let study_uid = opt_tag_str(&obj, tags::STUDY_INSTANCE_UID)
        .ok_or_else(|| SpoolError::Dicom("missing StudyInstanceUID (0020,000D)".to_string()))?;
    let series_uid = opt_tag_str(&obj, tags::SERIES_INSTANCE_UID)
        .ok_or_else(|| SpoolError::Dicom("missing SeriesInstanceUID (0020,000E)".to_string()))?;
    Ok((study_uid, series_uid))
}

fn compute_series_uid_set_hash(series_uids: &BTreeSet<String>) -> String {
    let joined = series_uids
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    sha256_hex(&joined)
}

fn append_journal_entry_sync(journal_path: &Path, entry: &JournalEntry) -> Result<(), SpoolError> {
    let mut line = serde_json::to_string(entry)?;
    line.push('\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(journal_path)?;
    file.write_all(line.as_bytes())?;
    file.sync_data()?;
    Ok(())
}

fn write_atomic_file_sync(dest: &Path, bytes: &[u8]) -> Result<(), SpoolError> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension(format!(
        "part.{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn move_file_atomic_sync(src: &Path, dest: &Path) -> Result<(), SpoolError> {
    if src == dest {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            let bytes = fs::read(src)?;
            write_atomic_file_sync(dest, &bytes)?;
            let _ = fs::remove_file(src);
            Ok(())
        }
    }
}

fn replay_journal(
    spool_dir: &Path,
    journal_path: &Path,
) -> Result<(SpoolState, usize), SpoolError> {
    let mut state = SpoolState::default();
    if !journal_path.exists() {
        return Ok((state, 0));
    }

    let file = File::open(journal_path)?;
    let reader = BufReader::new(file);
    let lines: Vec<String> = reader.lines().collect::<Result<Vec<_>, _>>()?;
    let total = lines.len();
    let recovered_at = Instant::now();
    let mut recovered_sops = 0usize;

    for (idx, line) in lines.into_iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: JournalEntry = match serde_json::from_str(trimmed) {
            Ok(e) => e,
            Err(err) => {
                if idx + 1 == total {
                    tracing::warn!(
                        error = %err,
                        journal = %journal_path.display(),
                        "ignoring truncated trailing WAL line during spool recovery"
                    );
                    break;
                }
                return Err(SpoolError::Json(err));
            }
        };

        match entry {
            JournalEntry::SopReceived {
                study_uid,
                study_uid_sha256,
                series_uid,
                sop_class_uid,
                sop_instance_uid,
                transfer_syntax_uid: _,
                rel_staged_path,
                calling_ae,
                called_ae,
                ..
            } => {
                let staged_path = spool_dir.join(&rel_staged_path);
                if !staged_path.exists() {
                    tracing::warn!(
                        sop_instance_uid = %sop_instance_uid,
                        staged_path = %staged_path.display(),
                        "missing staged file during WAL replay; skipping orphaned entry"
                    );
                    continue;
                }
                let study = state
                    .pending
                    .entry(study_uid.clone())
                    .or_insert_with(|| PendingStudy {
                        study_uid,
                        study_uid_sha256,
                        first_seen_at: recovered_at,
                        last_sop_at: recovered_at,
                        released_at: Some(recovered_at),
                        active_associations: BTreeSet::new(),
                        sops: BTreeMap::new(),
                    });
                study.sops.insert(
                    sop_instance_uid.clone(),
                    PendingSop {
                        series_uid,
                        sop_class_uid,
                        sop_instance_uid,
                        rel_staged_path,
                        staged_path,
                        calling_ae,
                        called_ae,
                        cached_bytes: None,
                    },
                );
                recovered_sops += 1;
            }
            JournalEntry::StudyAssembled {
                study_uid,
                study_uid_sha256,
                series_uid_set_hash,
                receive_count,
                ..
            } => {
                state.pending.remove(&study_uid);
                state
                    .hash_to_study_uid
                    .insert(study_uid_sha256.clone(), study_uid);
                state.record_assembled_history(
                    study_uid_sha256,
                    ResendHistory {
                        series_uid_set_hash,
                        receive_count,
                    },
                    10_000,
                );
            }
        }
    }

    Ok((state, recovered_sops))
}

impl StudySpooler {
    /// Opens or initializes a durable WAL-backed study spooler and starts its background debounce task.
    pub fn open(
        config: SpoolConfig,
        store: Option<Arc<DicomLanceStore>>,
        webhooks: Option<Arc<WebhookDispatcher>>,
        metrics: Option<Arc<AppMetrics>>,
    ) -> Result<Arc<Self>, SpoolError> {
        if config.ingest_mode.writes_lance() && store.is_none() {
            return Err(SpoolError::Config(format!(
                "ingest_mode={} requires a DicomLanceStore instance",
                config.ingest_mode
            )));
        }

        fs::create_dir_all(config.spool_dir.join("staging"))?;
        fs::create_dir_all(config.spool_dir.join("inflight"))?;
        fs::create_dir_all(config.spool_dir.join("incoming"))?;
        fs::create_dir_all(config.spool_dir.join("manifests"))?;

        // Remove incomplete streaming `.part` files left by a prior hard crash.
        if let Ok(entries) = fs::read_dir(config.spool_dir.join("incoming")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    let _ = fs::remove_file(path);
                }
            }
        }

        let journal_path = config.spool_dir.join("journal.ndjson");
        let (state, recovered_sops) = replay_journal(&config.spool_dir, &journal_path)?;
        let active_studies = state.pending.len();
        if let Some(m) = &metrics {
            m.set_spool_studies_active(active_studies);
        }
        if active_studies > 0 || recovered_sops > 0 {
            tracing::info!(
                active_studies = active_studies,
                recovered_sops = recovered_sops,
                spool_dir = %config.spool_dir.display(),
                "recovered pending study batches from WAL journal"
            );
        }

        let (assembled_tx, _) = tokio::sync::broadcast::channel(256);
        let spooler = Arc::new(Self {
            config,
            store,
            webhooks,
            metrics,
            object_store_registry: Arc::new(ObjectStoreRegistry::default()),
            staging_store_pin: Mutex::new(None),
            state: Mutex::new(state),
            journal_lock: Mutex::new(()),
            flush_lock: Mutex::new(()),
            shutdown_flag: AtomicBool::new(false),
            wake: Notify::new(),
            next_seq: AtomicU64::new(1),
            inflight_bytes: AtomicU64::new(0),
            assembled_tx,
            bg_handle: Mutex::new(None),
        });

        let bg_ref = Arc::clone(&spooler);
        let handle = tokio::spawn(async move {
            bg_ref.debounce_loop().await;
        });
        if let Ok(mut slot) = spooler.bg_handle.try_lock() {
            *slot = Some(handle);
        }

        Ok(spooler)
    }

    pub fn spool_dir(&self) -> &Path {
        &self.config.spool_dir
    }

    pub fn ingest_mode(&self) -> IngestMode {
        self.config.ingest_mode
    }

    /// Subscribes to zero-PHI [`AssembledStudySummary`] events emitted directly upon study flush.
    pub fn subscribe_assembled(&self) -> tokio::sync::broadcast::Receiver<AssembledStudySummary> {
        self.assembled_tx.subscribe()
    }

    /// Returns buffered assembled study summaries with `assembled_at_micros > since_micros`,
    /// ordered oldest-to-newest for resumable gRPC streaming replay.
    pub async fn assembled_summaries_since(&self, since_micros: i64) -> Vec<AssembledStudySummary> {
        let st = self.state.lock().await;
        let mut out: Vec<AssembledStudySummary> = st
            .recent_summaries
            .iter()
            .filter(|s| s.assembled_at_micros > since_micros)
            .cloned()
            .collect();
        out.sort_by_key(|s| (s.assembled_at_micros, s.receive_count));
        out
    }

    /// Returns `true` when inflight spool bytes have reached or exceeded the configured cap.
    pub async fn is_backpressure_saturated(&self) -> bool {
        let max_bytes = self.config.max_inflight_bytes as u64;
        if max_bytes == 0 {
            return false;
        }
        self.inflight_bytes.load(Ordering::Acquire) >= max_bytes
    }

    fn resolve_staging_upload_base(&self) -> Option<String> {
        self.config
            .staging_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && is_object_store_staging_uri(s))
            .map(|s| s.trim_end_matches('/').to_string())
    }

    fn staging_object_store_params(&self) -> ObjectStoreParams {
        if self.config.staging_storage_options.is_empty() {
            ObjectStoreParams::default()
        } else {
            ObjectStoreParams {
                storage_options_accessor: Some(Arc::new(
                    StorageOptionsAccessor::with_static_options(
                        self.config.staging_storage_options.clone(),
                    ),
                )),
                ..ObjectStoreParams::default()
            }
        }
    }

    async fn ensure_staging_store_pinned(&self, object_uri: &str) -> Result<(), SpoolError> {
        let mut pin = self.staging_store_pin.lock().await;
        if pin.is_none() {
            let params = self.staging_object_store_params();
            let (store, _) = ObjectStore::from_uri_and_params(
                Arc::clone(&self.object_store_registry),
                object_uri,
                &params,
            )
            .await
            .map_err(|e| {
                SpoolError::StagingObjectStore(annotate_cloud_feature_hint(object_uri, e))
            })?;
            // Retain a strong Arc so weak ObjectStoreRegistry entries stay alive
            // (required for memory:// stores and beneficial for reusing cloud HTTP pools).
            *pin = Some(store);
        }
        Ok(())
    }

    async fn put_staging_object_with_retry(
        &self,
        object_uri: &str,
        bytes: &[u8],
        skip_if_exists: bool,
    ) -> Result<bool, SpoolError> {
        self.ensure_staging_store_pinned(object_uri).await?;
        let params = self.staging_object_store_params();
        let (store, obj_path) = ObjectStore::from_uri_and_params(
            Arc::clone(&self.object_store_registry),
            object_uri,
            &params,
        )
        .await
        .map_err(|e| SpoolError::StagingObjectStore(annotate_cloud_feature_hint(object_uri, e)))?;

        if skip_if_exists && store.exists(&obj_path).await.unwrap_or(false) {
            return Ok(false);
        }

        let mut last_err = None;
        for (attempt, backoff_ms) in STAGING_UPLOAD_BACKOFFS_MS.iter().copied().enumerate() {
            if attempt > 0 && backoff_ms > 0 {
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            }
            match store.put(&obj_path, bytes).await {
                Ok(_) => return Ok(true),
                Err(err) => {
                    tracing::warn!(
                        attempt = attempt + 1,
                        object_uri = %object_uri,
                        error = %err,
                        "staging object-store upload attempt failed"
                    );
                    last_err = Some(err);
                }
            }
        }

        if let Some(m) = &self.metrics {
            m.record_spool_staging_upload(false, 0, 0);
        }
        let err_msg = last_err
            .map(|e| annotate_cloud_feature_hint(object_uri, e))
            .unwrap_or_else(|| "unknown upload error".to_string());
        Err(SpoolError::StagingObjectStore(format!(
            "failed to upload {object_uri}: {err_msg}"
        )))
    }

    async fn upload_staged_study_objects(
        &self,
        upload_base: &str,
        short_study_hash: &str,
        manifest: &StudyManifest,
        manifest_bytes: &[u8],
        ingest_mode: IngestMode,
        is_duplicate_resend: bool,
    ) -> Result<(usize, u64), SpoolError> {
        let mut rel_paths = BTreeSet::new();
        if ingest_mode.stages_part10() {
            for series in &manifest.series {
                for rel in &series.staged_part10_paths {
                    // Reject any traversal path before touching local disk or remote storage.
                    let _ = resolve_safe_staged_path(&self.config.spool_dir, rel)?;
                    rel_paths.insert(rel.clone());
                }
            }
        }

        let upload_results: Vec<(usize, u64)> = stream::iter(rel_paths)
            .map(|rel| async move {
                let local_path = resolve_safe_staged_path(&self.config.spool_dir, &rel)?;
                let bytes = tokio::fs::read(&local_path).await?;
                let remote_uri = format!("{upload_base}/{rel}");
                let uploaded = self
                    .put_staging_object_with_retry(&remote_uri, &bytes, is_duplicate_resend)
                    .await?;
                if uploaded {
                    Ok::<(usize, u64), SpoolError>((1, bytes.len() as u64))
                } else {
                    Ok::<(usize, u64), SpoolError>((0, 0))
                }
            })
            .buffer_unordered(STAGING_UPLOAD_CONCURRENCY)
            .try_collect()
            .await?;

        let mut total_objects = 0usize;
        let mut total_bytes = 0u64;
        for (obj_count, byte_count) in upload_results {
            total_objects += obj_count;
            total_bytes += byte_count;
        }

        // Upload manifest.json last as the commit marker; always overwrite on resend so
        // receive_count / assembled_at_micros reflect the latest assembly.
        let manifest_remote_uri = format!("{upload_base}/manifests/{short_study_hash}/manifest.json");
        if self
            .put_staging_object_with_retry(&manifest_remote_uri, manifest_bytes, false)
            .await?
        {
            total_objects += 1;
            total_bytes += manifest_bytes.len() as u64;
        }

        if let Some(m) = &self.metrics {
            m.record_spool_staging_upload(true, total_objects, total_bytes);
        }
        tracing::info!(
            staging_uri = %upload_base,
            uploaded_objects = total_objects,
            uploaded_bytes = total_bytes,
            study_uid_sha256 = %manifest.study_uid_sha256,
            "uploaded staged study objects to remote object storage"
        );
        Ok((total_objects, total_bytes))
    }

    /// Returns `sop_instance_uid -> sop_class_uid` for requested SOPs that are durably
    /// persisted in either the WAL spooler's pending batches or completed staged batches.
    pub async fn find_durable_sops(&self, sop_instance_uids: &[String]) -> HashMap<String, String> {
        let st = self.state.lock().await;
        let mut found = HashMap::new();
        for raw in sop_instance_uids {
            let uid = raw.trim();
            if uid.is_empty() || found.contains_key(uid) {
                continue;
            }
            if let Some(cls) = st.committed_sops.get(uid) {
                found.insert(uid.to_string(), cls.clone());
                continue;
            }
            if let Some(sop) = st.pending.values().find_map(|study| study.sops.get(uid)) {
                found.insert(uid.to_string(), sop.sop_class_uid.clone());
            }
        }
        found
    }

    /// Loads a persisted `StudyManifest` by raw `StudyInstanceUID` or 64-hex `study_uid_sha256`.
    pub async fn load_staged_manifest(
        &self,
        study_or_hash: &str,
    ) -> Result<Option<StudyManifest>, SpoolError> {
        let trimmed = study_or_hash.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let hash = if is_sha256_hex(trimmed) {
            trimmed.to_ascii_lowercase()
        } else {
            sha256_hex(trimmed)
        };
        let manifest_path = self
            .config
            .spool_dir
            .join("manifests")
            .join(short_hash_16(&hash))
            .join("manifest.json");
        if manifest_path.exists() {
            let expected_hash = hash.clone();
            return tokio::task::spawn_blocking(move || {
                let bytes = fs::read(&manifest_path)?;
                let manifest: StudyManifest = serde_json::from_slice(&bytes)?;
                if !manifest.study_uid_sha256.eq_ignore_ascii_case(&expected_hash) {
                    return Ok(None);
                }
                Ok(Some(manifest))
            })
            .await?;
        }

        if let Some(upload_base) = self.resolve_staging_upload_base() {
            let remote_uri = format!(
                "{upload_base}/manifests/{}/manifest.json",
                short_hash_16(&hash)
            );
            self.ensure_staging_store_pinned(&remote_uri).await?;
            let params = self.staging_object_store_params();
            let (store, obj_path) = ObjectStore::from_uri_and_params(
                Arc::clone(&self.object_store_registry),
                &remote_uri,
                &params,
            )
            .await
            .map_err(|e| {
                SpoolError::StagingObjectStore(annotate_cloud_feature_hint(&remote_uri, e))
            })?;
            let exists = store.exists(&obj_path).await.map_err(|e| {
                SpoolError::StagingObjectStore(annotate_cloud_feature_hint(&remote_uri, e))
            })?;
            if !exists {
                return Ok(None);
            }
            let bytes = store.read_one_all(&obj_path).await.map_err(|e| {
                SpoolError::StagingObjectStore(annotate_cloud_feature_hint(&remote_uri, e))
            })?;
            let manifest: StudyManifest = serde_json::from_slice(&bytes)?;
            if !manifest.study_uid_sha256.eq_ignore_ascii_case(&hash) {
                return Ok(None);
            }
            return Ok(Some(manifest));
        }

        Ok(None)
    }

    /// Resolves a 64-hex `study_uid_sha256` to its local `StudyInstanceUID` using the
    /// in-memory journal index or persisted `manifest.json`. Passes raw UIDs through unchanged.
    pub async fn resolve_study_uid(&self, study_or_hash: &str) -> Option<String> {
        let trimmed = study_or_hash.trim();
        if trimmed.is_empty() {
            return None;
        }
        if !is_sha256_hex(trimmed) {
            return Some(trimmed.to_string());
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(uid) = self.state.lock().await.hash_to_study_uid.get(&lower).cloned() {
            return Some(uid);
        }
        match self.load_staged_manifest(&lower).await {
            Ok(Some(manifest)) => {
                let uid = manifest.study_instance_uid;
                let mut st = self.state.lock().await;
                if self.config.max_history_entries == 0
                    || st.hash_to_study_uid.len() < self.config.max_history_entries
                {
                    st.hash_to_study_uid.insert(lower, uid.clone());
                }
                Some(uid)
            }
            _ => None,
        }
    }

    /// Reads staged Part-10 files for a study (optionally filtered by raw `SeriesInstanceUID`
    /// or 64-hex `series_uid_sha256`), rejecting paths that escape `spool_dir`.
    pub async fn read_staged_part10_files(
        &self,
        study_or_hash: &str,
        series_uid: Option<&str>,
    ) -> Result<Option<(String, Vec<Vec<u8>>)>, SpoolError> {
        let Some(manifest) = self.load_staged_manifest(study_or_hash).await? else {
            return Ok(None);
        };
        let series_filter = series_uid.map(str::trim).filter(|s| !s.is_empty());
        let mut rel_paths: Vec<String> = Vec::new();
        for s in &manifest.series {
            if let Some(target) = series_filter {
                let target_lower = target.to_ascii_lowercase();
                let matches = s.series_instance_uid == target
                    || (is_sha256_hex(target) && sha256_hex(&s.series_instance_uid) == target_lower);
                if !matches {
                    continue;
                }
            }
            rel_paths.extend(s.staged_part10_paths.iter().cloned());
        }
        if rel_paths.is_empty() {
            return Ok(Some((manifest.study_instance_uid, Vec::new())));
        }
        let upload_base = self.resolve_staging_upload_base();
        let params = self.staging_object_store_params();
        let mut files = Vec::with_capacity(rel_paths.len());
        for rel in rel_paths {
            let full = resolve_safe_staged_path(&self.config.spool_dir, &rel)?;
            if full.exists() {
                files.push(tokio::fs::read(&full).await?);
            } else if let Some(ref base) = upload_base {
                let remote_uri = format!("{base}/{rel}");
                self.ensure_staging_store_pinned(&remote_uri).await?;
                let (store, obj_path) = ObjectStore::from_uri_and_params(
                    Arc::clone(&self.object_store_registry),
                    &remote_uri,
                    &params,
                )
                .await
                .map_err(|e| {
                    SpoolError::StagingObjectStore(annotate_cloud_feature_hint(&remote_uri, e))
                })?;
                let bytes = store.read_one_all(&obj_path).await.map_err(|e| {
                    SpoolError::StagingObjectStore(annotate_cloud_feature_hint(&remote_uri, e))
                })?;
                files.push(bytes.to_vec());
            } else {
                files.push(tokio::fs::read(&full).await?);
            }
        }
        Ok(Some((manifest.study_instance_uid, files)))
    }

    /// Returns the persisted manifest and first safe existing staged Part-10 path for a study.
    pub async fn first_staged_part10_path(
        &self,
        study_or_hash: &str,
    ) -> Result<Option<(StudyManifest, PathBuf)>, SpoolError> {
        let Some(manifest) = self.load_staged_manifest(study_or_hash).await? else {
            return Ok(None);
        };
        let spool_dir = self.config.spool_dir.clone();
        for s in &manifest.series {
            for rel in &s.staged_part10_paths {
                let full = resolve_safe_staged_path(&spool_dir, rel)?;
                if full.exists() {
                    return Ok(Some((manifest, full)));
                }
            }
        }
        Ok(None)
    }

    /// Allocates a unique `.part` path on the same filesystem as `spool_dir` for zero-copy streaming C-STORE writes.
    pub fn next_incoming_part_path(&self, assoc_id: u64) -> PathBuf {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        self.config
            .spool_dir
            .join("incoming")
            .join(format!("assoc_{assoc_id}_{seq}.part"))
    }

    pub async fn active_study_count(&self) -> usize {
        self.state.lock().await.pending.len()
    }

    pub fn inflight_cached_bytes(&self) -> u64 {
        self.inflight_bytes.load(Ordering::Relaxed)
    }

    fn try_reserve_inflight_bytes(&self, add: usize) -> Result<u64, SpoolError> {
        if add == 0 || self.config.max_inflight_bytes == 0 {
            return Ok(0);
        }
        let add_u64 = add as u64;
        let max_u64 = self.config.max_inflight_bytes as u64;
        let mut cur = self.inflight_bytes.load(Ordering::Acquire);
        loop {
            let next = cur.saturating_add(add_u64);
            if next > max_u64 {
                return Err(SpoolError::Backpressure(format!(
                    "inflight cached bytes ({cur} + {add_u64}) exceed max_inflight_bytes ({max_u64})"
                )));
            }
            match self.inflight_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(add_u64),
                Err(observed) => cur = observed,
            }
        }
    }

    fn release_inflight_bytes(&self, bytes: u64) {
        atomic_saturating_sub(&self.inflight_bytes, bytes);
    }

    /// Durably accepts a received SOP instance into its study batch and appends to `journal.ndjson`.
    pub async fn accept_sop(&self, envelope: SopEnvelope) -> Result<AcceptOutcome, SpoolError> {
        let incoming_len = match &envelope.payload {
            SpoolPayload::Part10Bytes(b) => b.len(),
            SpoolPayload::StagedFile(_) => 0,
        };
        let mut reserved_guard = InflightBytesGuard {
            counter: &self.inflight_bytes,
            bytes: self.try_reserve_inflight_bytes(incoming_len)?,
        };

        let SopEnvelope {
            sop_class_uid,
            sop_instance_uid,
            transfer_syntax_uid,
            study_instance_uid,
            series_instance_uid,
            calling_ae,
            called_ae,
            association_id,
            payload,
        } = envelope;

        let spool_dir = self.config.spool_dir.clone();
        let stages_part10 = self.config.ingest_mode.stages_part10();
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let strip_headers = self.config.ingest_mode.strips_pixel_data_for_images()
            && !is_non_pixel_result_sop_class(&sop_class_uid);

        let prepared = tokio::task::spawn_blocking(move || -> Result<_, SpoolError> {
            let (mut study_uid_opt, mut series_uid_opt) = (study_instance_uid, series_instance_uid);

            let (cached_bytes, tmp_source_path): (Option<Bytes>, Option<PathBuf>) = match payload {
                SpoolPayload::Part10Bytes(bytes) => {
                    let final_bytes = if strip_headers {
                        strip_pixel_data_from_part10_bytes(
                            &bytes,
                            &sop_class_uid,
                            &sop_instance_uid,
                        )?
                    } else {
                        bytes
                    };
                    if study_uid_opt.is_none() || series_uid_opt.is_none() {
                        let (st, se) =
                            extract_study_series_uids_from_reader(Cursor::new(&final_bytes))?;
                        study_uid_opt.get_or_insert(st);
                        series_uid_opt.get_or_insert(se);
                    }
                    (Some(final_bytes), None)
                }
                SpoolPayload::StagedFile(path) => {
                    if strip_headers {
                        let hdr_bytes = strip_pixel_data_from_part10_file(
                            &path,
                            &sop_class_uid,
                            &sop_instance_uid,
                        )?;
                        let (st, se) =
                            extract_study_series_uids_from_reader(Cursor::new(&hdr_bytes))?;
                        study_uid_opt.get_or_insert(st);
                        series_uid_opt.get_or_insert(se);
                        let _ = fs::remove_file(&path);
                        (Some(hdr_bytes), None)
                    } else {
                        if study_uid_opt.is_none() || series_uid_opt.is_none() {
                            let (st, se) = extract_study_series_uids_from_file(&path)?;
                            study_uid_opt.get_or_insert(st);
                            series_uid_opt.get_or_insert(se);
                        }
                        (None, Some(path))
                    }
                }
            };

            let study_uid = study_uid_opt
                .filter(|s| !s.is_empty())
                .ok_or_else(|| SpoolError::Dicom("empty StudyInstanceUID".to_string()))?;
            let series_uid = series_uid_opt
                .filter(|s| !s.is_empty())
                .ok_or_else(|| SpoolError::Dicom("empty SeriesInstanceUID".to_string()))?;

            let study_uid_sha256 = sha256_hex(&study_uid);
            let sop_hash = sha256_hex(&sop_instance_uid);
            let rel_staged_path = if stages_part10 {
                format!(
                    "staging/{}/{}.dcm",
                    short_hash_16(&study_uid_sha256),
                    short_hash_16(&sop_hash)
                )
            } else {
                format!(
                    "inflight/{}_{}_{}.dcm",
                    short_hash_16(&study_uid_sha256),
                    short_hash_16(&sop_hash),
                    seq
                )
            };
            let dest_path = spool_dir.join(&rel_staged_path);

            if let Some(src_path) = tmp_source_path {
                move_file_atomic_sync(&src_path, &dest_path)?;
            } else if let Some(ref bytes) = cached_bytes {
                write_atomic_file_sync(&dest_path, bytes)?;
            }

            Ok((
                study_uid,
                study_uid_sha256,
                series_uid,
                sop_class_uid,
                sop_instance_uid,
                transfer_syntax_uid,
                rel_staged_path,
                dest_path,
                cached_bytes,
            ))
        })
        .await??;

        let (
            study_uid,
            study_uid_sha256,
            series_uid,
            sop_class_uid,
            sop_instance_uid,
            transfer_syntax_uid,
            rel_staged_path,
            dest_path,
            cached_bytes,
        ) = prepared;

        let journal_entry = JournalEntry::SopReceived {
            study_uid: study_uid.clone(),
            study_uid_sha256: study_uid_sha256.clone(),
            series_uid: series_uid.clone(),
            sop_class_uid: sop_class_uid.clone(),
            sop_instance_uid: sop_instance_uid.clone(),
            transfer_syntax_uid: transfer_syntax_uid.clone(),
            rel_staged_path: rel_staged_path.clone(),
            calling_ae: calling_ae.clone(),
            called_ae: called_ae.clone(),
            ts_micros: now_micros(),
        };

        {
            let _j_guard = self.journal_lock.lock().await;
            let journal_path = self.config.spool_dir.join("journal.ndjson");
            tokio::task::spawn_blocking(move || append_journal_entry_sync(&journal_path, &journal_entry))
                .await??;
        }

        let now = Instant::now();
        let (pending_study_sops, active_studies) = {
            let mut st = self.state.lock().await;
            let study = st
                .pending
                .entry(study_uid.clone())
                .or_insert_with(|| PendingStudy {
                    study_uid: study_uid.clone(),
                    study_uid_sha256,
                    first_seen_at: now,
                    last_sop_at: now,
                    released_at: None,
                    active_associations: BTreeSet::new(),
                    sops: BTreeMap::new(),
                });
            study.last_sop_at = now;
            if let Some(aid) = association_id {
                study.active_associations.insert(aid);
                study.released_at = None;
            }
            let prev_len = study
                .sops
                .insert(
                    sop_instance_uid.clone(),
                    PendingSop {
                        series_uid: series_uid.clone(),
                        sop_class_uid,
                        sop_instance_uid: sop_instance_uid.clone(),
                        rel_staged_path,
                        staged_path: dest_path.clone(),
                        calling_ae,
                        called_ae,
                        cached_bytes,
                    },
                )
                .and_then(|old| old.cached_bytes.map(|b| b.len() as u64))
                .unwrap_or(0);
            if prev_len > 0 {
                self.release_inflight_bytes(prev_len);
            }
            reserved_guard.disarm();
            (study.sops.len(), st.pending.len())
        };

        if let Some(m) = &self.metrics {
            m.set_spool_studies_active(active_studies);
        }
        self.wake.notify_one();

        Ok(AcceptOutcome {
            study_instance_uid: study_uid,
            series_instance_uid: series_uid,
            sop_instance_uid,
            staged_path: dest_path,
            pending_study_sops,
        })
    }

    /// Marks an association as released/closed, arming the `grace_ms` settle window for any pending
    /// studies that no longer have an active open association writing into them.
    pub async fn notify_association_released(&self, assoc_id: u64) {
        let now = Instant::now();
        let mut armed = false;
        {
            let mut st = self.state.lock().await;
            for study in st.pending.values_mut() {
                if study.active_associations.remove(&assoc_id) && study.active_associations.is_empty()
                {
                    study.released_at = Some(now);
                    armed = true;
                }
            }
        }
        if armed {
            self.wake.notify_one();
        }
    }

    /// Flushes all pending studies whose dual debounce timers have elapsed.
    pub async fn flush_ready_now(&self) -> Result<Vec<AssembledStudySummary>, SpoolError> {
        let now = Instant::now();
        let grace = Duration::from_millis(self.config.grace_ms);
        let idle = Duration::from_millis(self.config.idle_debounce_ms);
        let max_wait = Duration::from_millis(self.config.max_study_wait_ms);

        let due_uids: Vec<String> = {
            let st = self.state.lock().await;
            st.pending
                .iter()
                .filter_map(|(uid, study)| {
                    let hit_max = now.saturating_duration_since(study.first_seen_at) >= max_wait;
                    let hit_grace = study.active_associations.is_empty()
                        && study
                            .released_at
                            .is_some_and(|rel| now.saturating_duration_since(rel) >= grace);
                    let hit_idle = now.saturating_duration_since(study.last_sop_at) >= idle;
                    (hit_max || hit_grace || hit_idle).then(|| uid.clone())
                })
                .collect()
        };

        self.flush_study_keys(due_uids).await
    }

    /// Immediately flushes all currently pending study batches regardless of debounce timers.
    pub async fn flush_all(&self) -> Result<Vec<AssembledStudySummary>, SpoolError> {
        let all_uids: Vec<String> = {
            let st = self.state.lock().await;
            st.pending.keys().cloned().collect()
        };
        self.flush_study_keys(all_uids).await
    }

    /// Immediately flushes a single pending study matched by its zero-PHI SHA-256 study hash.
    /// Returns `Ok(None)` if no inflight study matches `study_uid_sha256`.
    pub async fn flush_by_study_hash(
        &self,
        study_uid_sha256: &str,
    ) -> Result<Option<AssembledStudySummary>, SpoolError> {
        let needle = study_uid_sha256.trim();
        let matched_uid = {
            let st = self.state.lock().await;
            st.pending
                .iter()
                .find(|(_, study)| study.study_uid_sha256.eq_ignore_ascii_case(needle))
                .map(|(uid, _)| uid.clone())
        };
        let Some(uid) = matched_uid else {
            return Ok(None);
        };
        let flushed = self.flush_study_keys(vec![uid]).await?;
        Ok(flushed.into_iter().next())
    }

    /// Gracefully stops the background debouncer task and flushes any remaining pending studies.
    pub async fn shutdown(&self) -> Result<Vec<AssembledStudySummary>, SpoolError> {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.wake.notify_waiters();
        let handle = { self.bg_handle.lock().await.take() };
        if let Some(h) = handle {
            let _ = h.await;
        }
        self.flush_all().await
    }

    async fn debounce_loop(self: Arc<Self>) {
        let tick = Duration::from_millis(self.config.scan_interval_ms.max(10));
        loop {
            if self.shutdown_flag.load(Ordering::SeqCst) {
                break;
            }
            if let Err(err) = self.flush_ready_now().await {
                tracing::error!(error = %err, "study spooler debounced flush failed");
            }
            tokio::select! {
                _ = self.wake.notified() => {},
                _ = tokio::time::sleep(tick) => {},
            }
        }
    }

    async fn flush_study_keys(
        &self,
        study_uids: Vec<String>,
    ) -> Result<Vec<AssembledStudySummary>, SpoolError> {
        if study_uids.is_empty() {
            return Ok(Vec::new());
        }
        let _flush_guard = self.flush_lock.lock().await;
        let mut results = Vec::with_capacity(study_uids.len());

        for uid in study_uids {
            let batch_opt = {
                let mut st = self.state.lock().await;
                let removed = st.pending.remove(&uid);
                let remaining = st.pending.len();
                if let Some(m) = &self.metrics {
                    m.set_spool_studies_active(remaining);
                }
                removed
            };
            if let Some(batch) = batch_opt {
                let summary = self.assemble_and_commit_batch(batch).await?;
                results.push(summary);
            }
        }
        Ok(results)
    }

    async fn assemble_and_commit_batch(
        &self,
        batch: PendingStudy,
    ) -> Result<AssembledStudySummary, SpoolError> {
        let started = Instant::now();
        let batch_cached_bytes: u64 = batch
            .sops
            .values()
            .filter_map(|s| s.cached_bytes.as_ref().map(|b| b.len() as u64))
            .sum();
        let _inflight_release = InflightBytesGuard {
            counter: &self.inflight_bytes,
            bytes: batch_cached_bytes,
        };
        let study_uid = batch.study_uid;
        let study_uid_sha256 = batch.study_uid_sha256;
        let sop_count = batch.sops.len();
        let ingest_mode = self.config.ingest_mode;

        let mut series_uids = BTreeSet::new();
        let mut calling_aes = BTreeSet::new();
        let mut called_aes = BTreeSet::new();
        let mut staged_paths_by_series: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut staged_sop_pairs: Vec<(String, String)> = Vec::new();

        for sop in batch.sops.values() {
            series_uids.insert(sop.series_uid.clone());
            if let Some(ae) = sop.calling_ae.as_ref().filter(|s| !s.is_empty()) {
                calling_aes.insert(ae.clone());
            }
            if let Some(ae) = sop.called_ae.as_ref().filter(|s| !s.is_empty()) {
                called_aes.insert(ae.clone());
            }
            if ingest_mode.stages_part10() {
                staged_paths_by_series
                    .entry(sop.series_uid.clone())
                    .or_default()
                    .push(sop.rel_staged_path.clone());
                staged_sop_pairs.push((sop.sop_instance_uid.clone(), sop.sop_class_uid.clone()));
            }
        }

        let series_uid_set_hash = compute_series_uid_set_hash(&series_uids);
        let (receive_count, is_duplicate_resend) = {
            let st = self.state.lock().await;
            let prev = st.assembled_history.get(&study_uid_sha256);
            let count = prev.map_or(1, |h| h.receive_count + 1);
            let is_dup = prev.is_some_and(|h| h.series_uid_set_hash == series_uid_set_hash);
            (count, is_dup)
        };

        let consumed_inflight_paths: Vec<PathBuf> = if !ingest_mode.stages_part10() {
            batch
                .sops
                .values()
                .map(|s| s.staged_path.clone())
                .collect()
        } else {
            Vec::new()
        };
        let sops_vec: Vec<PendingSop> = batch.sops.into_values().collect();
        let deid_cfg = self.config.deid.clone();

        // In staging-only mode or duplicate resend, extract headers only without pixel decoding.
        let header_only_parse = !ingest_mode.writes_lance() || is_duplicate_resend;
        let parsed_series: Vec<IngestedSeries> = tokio::task::spawn_blocking(move || {
            let mut raw_files = Vec::with_capacity(sops_vec.len());
            for sop in sops_vec {
                let bytes = if header_only_parse {
                    if is_non_pixel_result_sop_class(&sop.sop_class_uid) {
                        match sop.cached_bytes {
                            Some(b) => b,
                            None => Bytes::from(fs::read(&sop.staged_path)?),
                        }
                    } else if let Some(b) = sop.cached_bytes {
                        strip_pixel_data_from_part10_bytes(
                            &b,
                            &sop.sop_class_uid,
                            &sop.sop_instance_uid,
                        )?
                    } else {
                        strip_pixel_data_from_part10_file(
                            &sop.staged_path,
                            &sop.sop_class_uid,
                            &sop.sop_instance_uid,
                        )?
                    }
                } else {
                    match sop.cached_bytes {
                        Some(b) => b,
                        None => Bytes::from(fs::read(&sop.staged_path)?),
                    }
                };
                raw_files.push(bytes);
            }
            parse_dicom_instances_with_deid(&raw_files, deid_cfg.as_ref()).map_err(SpoolError::from)
        })
        .await??;

        let mut lance_series_ingested = 0usize;
        let mut lance_frames_ingested = 0usize;
        if ingest_mode.writes_lance() && !is_duplicate_resend {
            if let Some(store) = &self.store {
                let report = store.ingest(&parsed_series).await?;
                lance_series_ingested = report.series_ingested;
                lance_frames_ingested = report.frames_ingested;
                if let Some(m) = &self.metrics {
                    m.record_ingest(report.series_ingested, report.frames_ingested);
                }
            }
        }

        let assembled_at_micros = now_micros();
        let mut modalities_set = BTreeSet::new();
        let mut manifest_series = Vec::with_capacity(parsed_series.len());
        let mut zero_phi_series = Vec::with_capacity(parsed_series.len());

        for item in &parsed_series {
            let sr = &item.series;
            if !sr.modality.is_empty() {
                modalities_set.insert(sr.modality.clone());
            }
            let staged_part10_paths = staged_paths_by_series
                .remove(&sr.series_instance_uid)
                .unwrap_or_default();
            zero_phi_series.push(ZeroPhiSeriesSummary {
                series_uid_sha256: sha256_hex(&sr.series_instance_uid),
                modality: sr.modality.clone(),
                instance_count: sr.instance_count,
                frame_count: sr.frame_count,
                protocol_name: sr.protocol_name.clone(),
                convolution_kernel: sr.convolution_kernel.clone(),
                reconstruction_method: sr.reconstruction_method.clone(),
                slice_thickness_mm: sr.slice_thickness_mm,
                manufacturer: sr.manufacturer.clone(),
                manufacturer_model_name: sr.manufacturer_model_name.clone(),
                ctdi_vol: sr.ctdi_vol,
            });
            manifest_series.push(ManifestSeriesEntry {
                series_instance_uid: sr.series_instance_uid.clone(),
                modality: sr.modality.clone(),
                series_number: Some(sr.series_number),
                series_description: (!sr.series_description.is_empty())
                    .then(|| sr.series_description.clone()),
                protocol_name: sr.protocol_name.clone(),
                manufacturer: sr.manufacturer.clone(),
                manufacturer_model_name: sr.manufacturer_model_name.clone(),
                device_serial_number: sr.device_serial_number.clone(),
                scanner_software_version: sr.scanner_software_version.clone(),
                convolution_kernel: sr.convolution_kernel.clone(),
                reconstruction_method: sr.reconstruction_method.clone(),
                slice_thickness_mm: sr.slice_thickness_mm,
                ctdi_vol: sr.ctdi_vol,
                institution_name: sr.institution_name.clone(),
                station_name: sr.station_name.clone(),
                study_time: sr.study_time.clone(),
                referenced_series_uids: sr.referenced_series_uids.clone(),
                instance_count: sr.instance_count,
                frame_count: sr.frame_count,
                rows: sr.rows,
                columns: sr.columns,
                spacing_x_mm: sr.spacing_x_mm,
                spacing_y_mm: sr.spacing_y_mm,
                spacing_z_mm: sr.spacing_z_mm,
                staged_part10_paths,
            });
        }

        let calling_aes_vec: Vec<String> = calling_aes.into_iter().collect();
        let called_aes_vec: Vec<String> = called_aes.into_iter().collect();
        let modalities_vec: Vec<String> = modalities_set.into_iter().collect();

        let manifest = StudyManifest {
            schema_version: "1.0".to_string(),
            study_instance_uid: study_uid.clone(),
            study_uid_sha256: study_uid_sha256.clone(),
            ingest_mode,
            assembled_at_micros,
            receive_count,
            is_duplicate_resend,
            series_uid_set_hash: series_uid_set_hash.clone(),
            sop_count,
            lance_series_ingested,
            lance_frames_ingested,
            calling_aes: calling_aes_vec.clone(),
            called_aes: called_aes_vec.clone(),
            series: manifest_series,
        };

        let manifest_path = self
            .config
            .spool_dir
            .join("manifests")
            .join(short_hash_16(&study_uid_sha256))
            .join("manifest.json");
        let manifest_path_clone = manifest_path.clone();
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
        let manifest_bytes_for_disk = manifest_bytes.clone();
        tokio::task::spawn_blocking(move || {
            write_atomic_file_sync(&manifest_path_clone, &manifest_bytes_for_disk)
        })
        .await??;

        if let Some(upload_base) = self.resolve_staging_upload_base() {
            self.upload_staged_study_objects(
                &upload_base,
                short_hash_16(&study_uid_sha256),
                &manifest,
                &manifest_bytes,
                ingest_mode,
                is_duplicate_resend,
            )
            .await?;
        }

        let manifest_claim_uri = match self
            .config
            .staging_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(base) => format!(
                "{}/manifests/{}/manifest.json",
                base.trim_end_matches('/'),
                short_hash_16(&study_uid_sha256)
            ),
            None => {
                let canonical_manifest =
                    fs::canonicalize(&manifest_path).unwrap_or_else(|_| manifest_path.clone());
                format!("file://{}", canonical_manifest.display())
            }
        };

        let study_uid_for_index = study_uid.clone();
        let assembled_entry = JournalEntry::StudyAssembled {
            study_uid,
            study_uid_sha256: study_uid_sha256.clone(),
            series_uid_set_hash: series_uid_set_hash.clone(),
            receive_count,
            ts_micros: assembled_at_micros,
        };
        {
            let _j_guard = self.journal_lock.lock().await;
            let journal_path = self.config.spool_dir.join("journal.ndjson");
            tokio::task::spawn_blocking(move || {
                append_journal_entry_sync(&journal_path, &assembled_entry)
            })
            .await??;
        }

        {
            let mut st = self.state.lock().await;
            st.hash_to_study_uid
                .insert(study_uid_sha256.clone(), study_uid_for_index);
            st.record_assembled_history(
                study_uid_sha256.clone(),
                ResendHistory {
                    series_uid_set_hash: series_uid_set_hash.clone(),
                    receive_count,
                },
                self.config.max_history_entries,
            );
            let max_committed_sops = self.config.max_history_entries.saturating_mul(256);
            for (sop_uid, sop_class_uid) in staged_sop_pairs {
                st.record_committed_sop(sop_uid, sop_class_uid, max_committed_sops);
            }
        }

        for path in consumed_inflight_paths {
            let _ = tokio::fs::remove_file(path).await;
        }

        if let Some(m) = &self.metrics {
            m.record_study_complete_duration(started.elapsed());
        }

        let summary = AssembledStudySummary {
            study_uid_sha256,
            series_uid_set_hash,
            manifest_path,
            manifest_claim_uri,
            ingest_mode,
            sop_count,
            series_count: manifest.series.len(),
            modalities: modalities_vec,
            calling_aes: calling_aes_vec,
            called_aes: called_aes_vec,
            receive_count,
            is_duplicate_resend,
            lance_series_ingested,
            lance_frames_ingested,
            assembled_at_micros,
            series: zero_phi_series,
        };

        {
            let mut st = self.state.lock().await;
            st.recent_assemblies.push_front(SpoolRecentAssembly {
                study_uid_sha256: summary.study_uid_sha256.clone(),
                ingest_mode: summary.ingest_mode,
                sop_count: summary.sop_count,
                series_count: summary.series_count,
                modalities: summary.modalities.clone(),
                calling_aes: summary.calling_aes.clone(),
                receive_count: summary.receive_count,
                is_duplicate_resend: summary.is_duplicate_resend,
                lance_series_ingested: summary.lance_series_ingested,
                lance_frames_ingested: summary.lance_frames_ingested,
                assembled_at_micros: summary.assembled_at_micros,
            });
            st.recent_assemblies.truncate(MAX_RECENT_ASSEMBLIES);
            st.recent_summaries.push_back(summary.clone());
            while st.recent_summaries.len() > MAX_RECENT_REPLAY_SUMMARIES {
                st.recent_summaries.pop_front();
            }
        }

        let _ = self.assembled_tx.send(summary.clone());

        if let Some(webhooks) = &self.webhooks {
            // Zero-PHI payload: never include raw DICOM UIDs, PatientID, dates, or free-text descriptions.
            webhooks.dispatch_event(
                "study.assembled",
                serde_json::json!({
                    "study_uid_sha256": summary.study_uid_sha256,
                    "series_uid_set_hash": summary.series_uid_set_hash,
                    "manifest_claim_uri": summary.manifest_claim_uri,
                    "ingest_mode": summary.ingest_mode.as_str(),
                    "sop_count": summary.sop_count,
                    "series_count": summary.series_count,
                    "modalities": summary.modalities,
                    "calling_aes": summary.calling_aes,
                    "called_aes": summary.called_aes,
                    "receive_count": summary.receive_count,
                    "is_duplicate_resend": summary.is_duplicate_resend,
                    "lance_series_ingested": summary.lance_series_ingested,
                    "lance_frames_ingested": summary.lance_frames_ingested,
                    "assembled_at_micros": summary.assembled_at_micros,
                    "series": summary.series,
                }),
            );
        }

        Ok(summary)
    }

    /// Returns a zero-PHI live snapshot of spool buffer usage, inflight studies, and recent assemblies.
    pub async fn status_snapshot(&self) -> SpoolStatusSnapshot {
        let now = Instant::now();
        let inflight_bytes = self.inflight_bytes.load(Ordering::Acquire);
        let max_inflight_bytes = self.config.max_inflight_bytes;
        let inflight_utilization_pct = if max_inflight_bytes > 0 {
            ((inflight_bytes as f64 / max_inflight_bytes as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };

        let st = self.state.lock().await;
        let mut inflight_studies: Vec<SpoolInflightStudySnapshot> = st
            .pending
            .values()
            .map(|study| {
                let mut calling_set = BTreeSet::new();
                for sop in study.sops.values() {
                    if let Some(ref ae) = sop.calling_ae {
                        calling_set.insert(ae.clone());
                    }
                }
                SpoolInflightStudySnapshot {
                    study_uid_sha256: study.study_uid_sha256.clone(),
                    sop_count: study.sops.len(),
                    active_associations: study.active_associations.len(),
                    age_ms: now.saturating_duration_since(study.first_seen_at).as_millis() as u64,
                    idle_ms: now.saturating_duration_since(study.last_sop_at).as_millis() as u64,
                    released: study.released_at.is_some(),
                    calling_aes: calling_set.into_iter().collect(),
                }
            })
            .collect();
        inflight_studies.sort_by(|a, b| {
            b.age_ms
                .cmp(&a.age_ms)
                .then_with(|| a.study_uid_sha256.cmp(&b.study_uid_sha256))
        });

        SpoolStatusSnapshot {
            enabled: true,
            ingest_mode: self.config.ingest_mode,
            spool_dir: Some(self.config.spool_dir.display().to_string()),
            grace_ms: self.config.grace_ms,
            idle_debounce_ms: self.config.idle_debounce_ms,
            max_study_wait_ms: self.config.max_study_wait_ms,
            inflight_bytes,
            max_inflight_bytes,
            inflight_utilization_pct,
            inflight_studies_count: inflight_studies.len(),
            inflight_studies,
            assembled_history_entries: st.assembled_history.len(),
            max_history_entries: self.config.max_history_entries,
            recent_assemblies: st.recent_assemblies.iter().cloned().collect(),
        }
    }
}

fn atomic_saturating_sub(counter: &AtomicU64, bytes: u64) {
    if bytes == 0 {
        return;
    }
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        let next = cur.saturating_sub(bytes);
        match counter.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(observed) => cur = observed,
        }
    }
}

struct InflightBytesGuard<'a> {
    counter: &'a AtomicU64,
    bytes: u64,
}

impl InflightBytesGuard<'_> {
    fn disarm(&mut self) {
        self.bytes = 0;
    }
}

impl Drop for InflightBytesGuard<'_> {
    fn drop(&mut self) {
        atomic_saturating_sub(self.counter, self.bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_object::InMemDicomObject;

    fn make_part10(study_uid: &str, series_uid: &str, sop_uid: &str, rows: u16, with_pixels: bool) -> Bytes {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(
            tags::SOP_CLASS_UID,
            VR::UI,
            PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.2"),
        ));
        obj.put(DataElement::new(
            tags::SOP_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from(sop_uid),
        ));
        obj.put(DataElement::new(
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from(study_uid),
        ));
        obj.put(DataElement::new(
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from(series_uid),
        ));
        obj.put(DataElement::new(
            tags::MODALITY,
            VR::CS,
            PrimitiveValue::from("CT"),
        ));
        obj.put(DataElement::new(
            tags::SERIES_DESCRIPTION,
            VR::LO,
            PrimitiveValue::from("CHEST PE SENSITIVE"),
        ));
        obj.put(DataElement::new(
            tags::PATIENT_ID,
            VR::LO,
            PrimitiveValue::from("PHI-PAT-999"),
        ));
        obj.put(DataElement::new(
            tags::DEVICE_SERIAL_NUMBER,
            VR::LO,
            PrimitiveValue::from("SN-4242"),
        ));
        obj.put(DataElement::new(
            tags::ROWS,
            VR::US,
            PrimitiveValue::from(rows),
        ));
        obj.put(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(rows),
        ));
        obj.put(DataElement::new(
            tags::BITS_ALLOCATED,
            VR::US,
            PrimitiveValue::from(16u16),
        ));
        obj.put(DataElement::new(
            tags::BITS_STORED,
            VR::US,
            PrimitiveValue::from(12u16),
        ));
        obj.put(DataElement::new(
            tags::HIGH_BIT,
            VR::US,
            PrimitiveValue::from(11u16),
        ));
        obj.put(DataElement::new(
            tags::PIXEL_REPRESENTATION,
            VR::US,
            PrimitiveValue::from(1u16),
        ));
        obj.put(DataElement::new(
            tags::SAMPLES_PER_PIXEL,
            VR::US,
            PrimitiveValue::from(1u16),
        ));
        obj.put(DataElement::new(
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            PrimitiveValue::from("MONOCHROME2"),
        ));
        if with_pixels {
            let npx = (rows as usize) * (rows as usize) * 2;
            obj.put(DataElement::new(
                tags::PIXEL_DATA,
                VR::OW,
                PrimitiveValue::U8(vec![0u8; npx].into()),
            ));
        }

        let file_obj = obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid("1.2.840.10008.5.1.4.1.1.2")
                    .media_storage_sop_instance_uid(sop_uid),
            )
            .expect("part10 meta");
        let mut out = Vec::new();
        file_obj.write_all(&mut out).expect("write part10");
        Bytes::from(out)
    }

    #[test]
    fn ingest_mode_parsing_and_result_sop_classification() {
        assert_eq!(IngestMode::parse("lance").unwrap(), IngestMode::Lance);
        assert_eq!(
            IngestMode::parse("header-only").unwrap(),
            IngestMode::HeaderOnly
        );
        assert_eq!(
            IngestMode::parse("HEADER_ONLY").unwrap(),
            IngestMode::HeaderOnly
        );
        assert_eq!(IngestMode::parse("staging").unwrap(), IngestMode::Staging);
        assert_eq!(IngestMode::parse("both").unwrap(), IngestMode::Both);
        assert!(IngestMode::parse("unknown").is_err());

        assert!(is_non_pixel_result_sop_class("1.2.840.10008.5.1.4.1.1.88.11")); // Basic Text SR
        assert!(is_non_pixel_result_sop_class("1.2.840.10008.5.1.4.1.1.88.33")); // Comprehensive SR
        assert!(is_non_pixel_result_sop_class("1.2.840.10008.5.1.4.1.1.88.59")); // Key Object Selection
        assert!(is_non_pixel_result_sop_class("1.2.840.10008.5.1.4.1.1.104.1")); // Encapsulated PDF
        assert!(is_non_pixel_result_sop_class("1.2.840.10008.5.1.4.1.1.481.3")); // RT Structure Set
        assert!(is_non_pixel_result_sop_class("1.2.840.10008.5.1.4.1.1.66.4")); // Segmentation
        assert!(is_non_pixel_result_sop_class("1.2.840.10008.5.1.4.1.1.11.1")); // GSPS
        assert!(!is_non_pixel_result_sop_class("1.2.840.10008.5.1.4.1.1.2")); // CT
    }

    #[tokio::test]
    async fn wal_crash_recovery_replays_pending_study_and_writes_manifest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = SpoolConfig {
            spool_dir: dir.path().to_path_buf(),
            ingest_mode: IngestMode::Staging,
            grace_ms: 5_000,
            idle_debounce_ms: 10_000,
            max_study_wait_ms: 60_000,
            scan_interval_ms: 50,
            deid: None,
            ..SpoolConfig::default()
        };

        // First spooler accepts a SOP and simulates hard crash before flushing.
        let spooler1 = StudySpooler::open(cfg.clone(), None, None, None).expect("open 1");
        let p10 = make_part10("1.2.3.100", "1.2.3.100.1", "1.2.3.100.1.1", 4, true);
        let outcome = spooler1
            .accept_sop(SopEnvelope {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.100.1.1".to_string(),
                transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                study_instance_uid: None,
                series_instance_uid: None,
                calling_ae: Some("CT_01".to_string()),
                called_ae: Some("TOMO".to_string()),
                association_id: Some(7),
                payload: SpoolPayload::Part10Bytes(p10),
            })
            .await
            .expect("accept sop");
        assert!(outcome.staged_path.exists());
        assert_eq!(spooler1.active_study_count().await, 1);
        drop(spooler1);

        // Append a simulated truncated WAL tail line from a partial power-loss write.
        {
            let mut f = OpenOptions::new()
                .append(true)
                .open(dir.path().join("journal.ndjson"))
                .expect("open journal");
            writeln!(f, "{{\"kind\":\"sop_received\",\"truncated").expect("write tail");
        }

        // Recovery instance reloads pending study and flushes manifest cleanly.
        let spooler2 = StudySpooler::open(cfg, None, None, None).expect("open 2");
        assert_eq!(spooler2.active_study_count().await, 1);
        let assembled = spooler2.flush_all().await.expect("flush all");
        assert_eq!(assembled.len(), 1);
        assert_eq!(assembled[0].sop_count, 1);
        assert_eq!(assembled[0].series_count, 1);
        assert_eq!(assembled[0].receive_count, 1);
        assert!(!assembled[0].is_duplicate_resend);
        assert!(assembled[0].manifest_path.exists());
        spooler2.shutdown().await.expect("shutdown 2");
    }

    #[tokio::test]
    async fn header_only_strips_pixels_and_resend_dedup_increments_count() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lance_dir = dir.path().join("lance");
        let store = Arc::new(DicomLanceStore::new(&lance_dir));
        let metrics = Arc::new(AppMetrics::new());
        let webhooks = Arc::new(WebhookDispatcher::new(vec![], Arc::clone(&metrics)));

        let cfg = SpoolConfig {
            spool_dir: dir.path().join("spool"),
            ingest_mode: IngestMode::HeaderOnly,
            grace_ms: 20,
            idle_debounce_ms: 5_000,
            max_study_wait_ms: 60_000,
            scan_interval_ms: 20,
            deid: None,
            ..SpoolConfig::default()
        };
        let spooler =
            StudySpooler::open(cfg, Some(Arc::clone(&store)), Some(Arc::clone(&webhooks)), Some(Arc::clone(&metrics)))
                .expect("open spooler");

        let p10 = make_part10("1.2.3.200", "1.2.3.200.1", "1.2.3.200.1.1", 8, true);
        spooler
            .accept_sop(SopEnvelope {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.200.1.1".to_string(),
                transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                study_instance_uid: None,
                series_instance_uid: None,
                calling_ae: Some("SCANNER_A".to_string()),
                called_ae: Some("TOMO".to_string()),
                association_id: Some(1),
                payload: SpoolPayload::Part10Bytes(p10.clone()),
            })
            .await
            .expect("accept 1");
        spooler.notify_association_released(1).await;

        let mut first_completed = false;
        for _ in 0..250 {
            if metrics
                .render_prometheus(None)
                .contains("tomo_study_complete_duration_seconds_count 1")
            {
                first_completed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(first_completed, "first study assembly did not complete within 5s");
        assert_eq!(spooler.active_study_count().await, 0);

        // Second identical study resend detects duplicate (study_uid, series_uid_set_hash)
        spooler
            .accept_sop(SopEnvelope {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.200.1.1".to_string(),
                transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                study_instance_uid: None,
                series_instance_uid: None,
                calling_ae: Some("SCANNER_A".to_string()),
                called_ae: Some("TOMO".to_string()),
                association_id: Some(2),
                payload: SpoolPayload::Part10Bytes(p10),
            })
            .await
            .expect("accept 2");
        let second = spooler.flush_all().await.expect("flush 2");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].receive_count, 2);
        assert!(second[0].is_duplicate_resend);
        assert_eq!(second[0].lance_series_ingested, 0);
        assert_eq!(second[0].lance_frames_ingested, 0);

        let prom = metrics.render_prometheus(None);
        assert!(prom.contains("tomo_study_complete_duration_seconds_count 2"));
        assert!(prom.contains("tomo_spool_studies_active 0"));

        spooler.shutdown().await.expect("shutdown");
    }

    #[test]
    fn evicts_oldest_assembled_history_when_cap_exceeded() {
        let mut state = SpoolState::default();
        for i in 0..5 {
            state.record_assembled_history(
                format!("hash-{i}"),
                ResendHistory {
                    series_uid_set_hash: format!("s-{i}"),
                    receive_count: 1,
                },
                3,
            );
        }
        assert_eq!(state.assembled_history.len(), 3);
        assert!(!state.assembled_history.contains_key("hash-0"));
        assert!(!state.assembled_history.contains_key("hash-1"));
        assert!(state.assembled_history.contains_key("hash-4"));
    }

    #[tokio::test]
    async fn rejects_sop_with_backpressure_when_inflight_byte_budget_exceeded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p10 = make_part10("1.2.3.300", "1.2.3.300.1", "1.2.3.300.1.1", 8, true);
        let cfg = SpoolConfig {
            spool_dir: dir.path().join("spool"),
            staging_uri: None,
            staging_storage_options: HashMap::new(),
            ingest_mode: IngestMode::Staging,
            grace_ms: 5_000,
            idle_debounce_ms: 10_000,
            max_study_wait_ms: 60_000,
            scan_interval_ms: 50,
            deid: None,
            max_history_entries: 100,
            max_inflight_bytes: p10.len() + 32,
        };
        let spooler = StudySpooler::open(cfg, None, None, None).expect("open");

        spooler
            .accept_sop(SopEnvelope {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.300.1.1".to_string(),
                transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                study_instance_uid: None,
                series_instance_uid: None,
                calling_ae: Some("CT_01".to_string()),
                called_ae: Some("TOMO".to_string()),
                association_id: Some(1),
                payload: SpoolPayload::Part10Bytes(p10.clone()),
            })
            .await
            .expect("first SOP fits within inflight budget");

        let err = spooler
            .accept_sop(SopEnvelope {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.300.1.2".to_string(),
                transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                study_instance_uid: None,
                series_instance_uid: None,
                calling_ae: Some("CT_01".to_string()),
                called_ae: Some("TOMO".to_string()),
                association_id: Some(1),
                payload: SpoolPayload::Part10Bytes(p10),
            })
            .await
            .expect_err("second SOP must hit backpressure");
        assert!(matches!(err, SpoolError::Backpressure(_)), "got {err:?}");

        let flushed = spooler.flush_all().await.expect("flush");
        assert_eq!(flushed.len(), 1);
        assert_eq!(spooler.inflight_cached_bytes(), 0);
        spooler.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn staging_uri_zero_phi_series_summary_and_hash_lookup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let study_uid = "1.2.3.400";
        let series_uid = "1.2.3.400.1";
        let study_hash = sha256_hex(study_uid);
        let series_hash = sha256_hex(series_uid);
        let p10 = make_part10(study_uid, series_uid, "1.2.3.400.1.1", 8, true);

        let cfg = SpoolConfig {
            spool_dir: dir.path().join("spool"),
            staging_uri: Some("storage://example-bucket/staging/".to_string()),
            staging_storage_options: HashMap::new(),
            ingest_mode: IngestMode::Staging,
            grace_ms: 5_000,
            idle_debounce_ms: 10_000,
            max_study_wait_ms: 60_000,
            scan_interval_ms: 50,
            deid: None,
            max_history_entries: 100,
            max_inflight_bytes: 16 * 1024 * 1024,
        };
        let spooler = StudySpooler::open(cfg, None, None, None).expect("open");
        spooler
            .accept_sop(SopEnvelope {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.400.1.1".to_string(),
                transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                study_instance_uid: None,
                series_instance_uid: None,
                calling_ae: Some("CT_01".to_string()),
                called_ae: Some("TOMO".to_string()),
                association_id: Some(1),
                payload: SpoolPayload::Part10Bytes(p10),
            })
            .await
            .expect("accept");

        let flushed = spooler.flush_all().await.expect("flush");
        assert_eq!(flushed.len(), 1);
        let summary = &flushed[0];
        assert_eq!(
            summary.manifest_claim_uri,
            format!(
                "storage://example-bucket/staging/manifests/{}/manifest.json",
                short_hash_16(&study_hash)
            )
        );
        assert_eq!(summary.series.len(), 1);
        assert_eq!(summary.series[0].series_uid_sha256, series_hash);
        let series_json = serde_json::to_string(&summary.series).expect("serialize series");
        assert!(!series_json.contains(series_uid));
        assert!(!series_json.contains("series_instance_uid"));
        assert!(!series_json.contains("series_description"));
        assert!(!series_json.contains("device_serial_number"));
        assert!(!series_json.contains("patient_id"));

        // Hash resolution and staged Part-10 reading by study hash + series hash.
        assert_eq!(
            spooler.resolve_study_uid(&study_hash).await.as_deref(),
            Some(study_uid)
        );
        let (resolved_uid, files) = spooler
            .read_staged_part10_files(&study_hash, Some(&series_hash))
            .await
            .expect("read staged")
            .expect("manifest exists");
        assert_eq!(resolved_uid, study_uid);
        assert_eq!(files.len(), 1);

        // Path traversal guards.
        assert!(resolve_safe_staged_path(dir.path(), "../secret.dcm").is_err());
        assert!(resolve_safe_staged_path(dir.path(), "/etc/passwd").is_err());

        // First staged Part-10 path exists for staging-mode prefetch.
        let (manifest, path) = spooler
            .first_staged_part10_path(&study_hash)
            .await
            .expect("first staged")
            .expect("exists");
        assert_eq!(manifest.study_uid_sha256, study_hash);
        assert!(path.exists());

        spooler.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn hash_to_study_uid_stays_bounded_and_falls_back_to_manifest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let study_1 = "1.2.3.501";
        let study_2 = "1.2.3.502";
        let hash_1 = sha256_hex(study_1);
        let hash_2 = sha256_hex(study_2);

        let cfg = SpoolConfig {
            spool_dir: dir.path().join("spool"),
            staging_uri: None,
            staging_storage_options: HashMap::new(),
            ingest_mode: IngestMode::Staging,
            grace_ms: 5_000,
            idle_debounce_ms: 10_000,
            max_study_wait_ms: 60_000,
            scan_interval_ms: 50,
            deid: None,
            max_history_entries: 1,
            max_inflight_bytes: 16 * 1024 * 1024,
        };
        let spooler = StudySpooler::open(cfg, None, None, None).expect("open");

        for (study_uid, series_uid, sop_uid) in [
            (study_1, "1.2.3.501.1", "1.2.3.501.1.1"),
            (study_2, "1.2.3.502.1", "1.2.3.502.1.1"),
        ] {
            let p10 = make_part10(study_uid, series_uid, sop_uid, 8, true);
            spooler
                .accept_sop(SopEnvelope {
                    sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                    sop_instance_uid: sop_uid.to_string(),
                    transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                    study_instance_uid: None,
                    series_instance_uid: None,
                    calling_ae: Some("CT_01".to_string()),
                    called_ae: Some("TOMO".to_string()),
                    association_id: Some(1),
                    payload: SpoolPayload::Part10Bytes(p10),
                })
                .await
                .expect("accept");
            let flushed = spooler.flush_all().await.expect("flush");
            assert_eq!(flushed.len(), 1);
        }

        // Only study_2 should remain in the bounded in-memory hash index.
        {
            let st = spooler.state.lock().await;
            assert_eq!(st.hash_to_study_uid.len(), 1);
            assert!(!st.hash_to_study_uid.contains_key(&hash_1));
            assert!(st.hash_to_study_uid.contains_key(&hash_2));
        }

        // Evicted study_1 still resolves via its persisted manifest.json without growing the map.
        assert_eq!(
            spooler.resolve_study_uid(&hash_1).await.as_deref(),
            Some(study_1)
        );
        {
            let st = spooler.state.lock().await;
            assert_eq!(st.hash_to_study_uid.len(), 1);
            assert!(!st.hash_to_study_uid.contains_key(&hash_1));
        }

        spooler.shutdown().await.expect("shutdown");
    }

    #[test]
    fn is_object_store_staging_uri_distinguishes_direct_and_symbolic_schemes() {
        for direct in [
            "s3://bucket/prefix",
            "S3A://bucket/prefix",
            "gs://bucket/prefix",
            "az://container/prefix",
            "abfs://container@acct/prefix",
            "abfss://container@acct/prefix",
            "file:///tmp/staging",
            "memory://tomo/staging",
        ] {
            assert!(
                is_object_store_staging_uri(direct),
                "expected direct object-store URI: {direct}"
            );
        }
        for non_direct in [
            "storage://example-bucket/staging",
            "https://example.com/staging",
            "/tmp/local/path",
            "",
        ] {
            assert!(
                !is_object_store_staging_uri(non_direct),
                "expected non-direct URI: {non_direct}"
            );
        }
    }

    #[tokio::test]
    async fn staging_uri_file_object_store_uploads_part10_and_manifest_and_reads_remote_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local_spool = dir.path().join("spool");
        let remote_dir = dir.path().join("remote");
        fs::create_dir_all(&remote_dir).expect("create remote dir");
        let remote_base = format!("file://{}", remote_dir.display());
        let metrics = Arc::new(AppMetrics::new());

        let study_uid = "1.2.3.601";
        let series_uid = "1.2.3.601.1";
        let sop_1 = "1.2.3.601.1.1";
        let sop_2 = "1.2.3.601.1.2";
        let p10_1 = make_part10(study_uid, series_uid, sop_1, 8, true);
        let p10_2 = make_part10(study_uid, series_uid, sop_2, 8, true);

        let spooler = StudySpooler::open(
            SpoolConfig {
                spool_dir: local_spool.clone(),
                staging_uri: Some(remote_base.clone()),
                ingest_mode: IngestMode::Staging,
                grace_ms: 5_000,
                idle_debounce_ms: 10_000,
                max_study_wait_ms: 60_000,
                scan_interval_ms: 50,
                ..SpoolConfig::default()
            },
            None,
            None,
            Some(Arc::clone(&metrics)),
        )
        .expect("open spooler");

        for (sop_uid, payload) in [(sop_1, p10_1.clone()), (sop_2, p10_2.clone())] {
            spooler
                .accept_sop(SopEnvelope {
                    sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                    sop_instance_uid: sop_uid.to_string(),
                    transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                    study_instance_uid: None,
                    series_instance_uid: None,
                    calling_ae: Some("CT_01".to_string()),
                    called_ae: Some("TOMO".to_string()),
                    association_id: Some(1),
                    payload: SpoolPayload::Part10Bytes(payload),
                })
                .await
                .expect("accept");
        }

        let summary = spooler
            .flush_all()
            .await
            .expect("flush")
            .into_iter()
            .next()
            .expect("one summary");
        let short_hash = short_hash_16(&summary.study_uid_sha256);
        assert_eq!(
            summary.manifest_claim_uri,
            format!("{remote_base}/manifests/{short_hash}/manifest.json")
        );

        let remote_manifest_path = remote_dir
            .join("manifests")
            .join(short_hash)
            .join("manifest.json");
        assert!(remote_manifest_path.exists(), "remote manifest missing");
        let remote_manifest: StudyManifest =
            serde_json::from_slice(&fs::read(&remote_manifest_path).expect("read manifest"))
                .expect("parse manifest");
        assert_eq!(remote_manifest.receive_count, 1);

        let mut remote_part10_bytes = BTreeSet::new();
        for s in &remote_manifest.series {
            for rel in &s.staged_part10_paths {
                let remote_file = remote_dir.join(rel);
                assert!(remote_file.exists(), "missing remote object {rel}");
                remote_part10_bytes.insert(fs::read(&remote_file).expect("read remote dcm"));
            }
        }
        assert_eq!(remote_part10_bytes.len(), 2);
        assert!(remote_part10_bytes.contains(&p10_1.to_vec()));
        assert!(remote_part10_bytes.contains(&p10_2.to_vec()));

        let rendered_metrics = metrics.render_prometheus(None);
        assert!(rendered_metrics.contains("tomo_spool_staging_uploads_total{outcome=\"success\"} 3"));
        assert!(rendered_metrics.contains("tomo_spool_staging_uploaded_bytes_total "));
        assert!(!rendered_metrics.contains("tomo_spool_staging_uploaded_bytes_total 0\n"));

        // Wipe local staged files and manifest to verify transparent remote read fallback.
        fs::remove_dir_all(local_spool.join("staging")).expect("remove local staging");
        fs::remove_dir_all(local_spool.join("manifests")).expect("remove local manifests");

        let recovered_manifest = spooler
            .load_staged_manifest(&summary.study_uid_sha256)
            .await
            .expect("remote manifest load")
            .expect("manifest exists remotely");
        assert_eq!(recovered_manifest.study_instance_uid, study_uid);

        let (recovered_uid, recovered_files) = spooler
            .read_staged_part10_files(&summary.study_uid_sha256, None)
            .await
            .expect("remote part10 read")
            .expect("part10 exists remotely");
        assert_eq!(recovered_uid, study_uid);
        let recovered_set: BTreeSet<Vec<u8>> = recovered_files.into_iter().collect();
        assert_eq!(recovered_set, remote_part10_bytes);

        // Duplicate resend should overwrite remote manifest with receive_count = 2.
        for (sop_uid, payload) in [(sop_1, p10_1), (sop_2, p10_2)] {
            spooler
                .accept_sop(SopEnvelope {
                    sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                    sop_instance_uid: sop_uid.to_string(),
                    transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                    study_instance_uid: None,
                    series_instance_uid: None,
                    calling_ae: Some("CT_01".to_string()),
                    called_ae: Some("TOMO".to_string()),
                    association_id: Some(2),
                    payload: SpoolPayload::Part10Bytes(payload),
                })
                .await
                .expect("accept resend");
        }
        let summary2 = spooler
            .flush_all()
            .await
            .expect("flush resend")
            .into_iter()
            .next()
            .expect("one resend summary");
        assert!(summary2.is_duplicate_resend);
        assert_eq!(summary2.receive_count, 2);

        let updated_manifest: StudyManifest =
            serde_json::from_slice(&fs::read(&remote_manifest_path).expect("read updated manifest"))
                .expect("parse updated manifest");
        assert_eq!(updated_manifest.receive_count, 2);

        spooler.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn staging_uri_memory_object_store_uploads_and_reads_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local_spool = dir.path().join("spool");
        let metrics = Arc::new(AppMetrics::new());

        let study_uid = "1.2.3.602";
        let p10 = make_part10(study_uid, "1.2.3.602.1", "1.2.3.602.1.1", 8, true);

        let spooler = StudySpooler::open(
            SpoolConfig {
                spool_dir: local_spool.clone(),
                staging_uri: Some("memory://tomo-staging-unit/prefix".to_string()),
                ingest_mode: IngestMode::Staging,
                grace_ms: 5_000,
                idle_debounce_ms: 10_000,
                max_study_wait_ms: 60_000,
                scan_interval_ms: 50,
                ..SpoolConfig::default()
            },
            None,
            None,
            Some(Arc::clone(&metrics)),
        )
        .expect("open spooler");

        spooler
            .accept_sop(SopEnvelope {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.602.1.1".to_string(),
                transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                study_instance_uid: None,
                series_instance_uid: None,
                calling_ae: Some("CT_01".to_string()),
                called_ae: Some("TOMO".to_string()),
                association_id: Some(1),
                payload: SpoolPayload::Part10Bytes(p10.clone()),
            })
            .await
            .expect("accept");

        let summary = spooler
            .flush_all()
            .await
            .expect("flush")
            .into_iter()
            .next()
            .expect("summary");
        assert!(summary
            .manifest_claim_uri
            .starts_with("memory://tomo-staging-unit/prefix/manifests/"));

        fs::remove_dir_all(local_spool.join("staging")).expect("remove local staging");
        fs::remove_dir_all(local_spool.join("manifests")).expect("remove local manifests");

        let (uid, files) = spooler
            .read_staged_part10_files(&summary.study_uid_sha256, None)
            .await
            .expect("remote memory read")
            .expect("files exist");
        assert_eq!(uid, study_uid);
        assert_eq!(files, vec![p10.to_vec()]);

        let rendered_metrics = metrics.render_prometheus(None);
        assert!(rendered_metrics.contains("tomo_spool_staging_uploads_total{outcome=\"success\"} 2"));

        spooler.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn find_durable_sops_covers_pending_wal_and_flushed_staging_batches() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sop_class = "1.2.840.10008.5.1.4.1.1.2".to_string();
        let sop_uid = "1.2.3.701.1.1".to_string();
        let p10 = make_part10("1.2.3.701", "1.2.3.701.1", &sop_uid, 8, true);

        let spooler = StudySpooler::open(
            SpoolConfig {
                spool_dir: dir.path().join("spool"),
                ingest_mode: IngestMode::Staging,
                grace_ms: 60_000,
                idle_debounce_ms: 60_000,
                max_study_wait_ms: 120_000,
                scan_interval_ms: 50,
                ..SpoolConfig::default()
            },
            None,
            None,
            None,
        )
        .expect("open spooler");

        spooler
            .accept_sop(SopEnvelope {
                sop_class_uid: sop_class.clone(),
                sop_instance_uid: sop_uid.clone(),
                transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                study_instance_uid: None,
                series_instance_uid: None,
                calling_ae: Some("CT_01".to_string()),
                called_ae: Some("TOMO".to_string()),
                association_id: Some(1),
                payload: SpoolPayload::Part10Bytes(p10),
            })
            .await
            .expect("accept");

        let query = vec![sop_uid.clone(), "1.2.3.701.9.9".to_string()];
        // While pending in WAL.
        let pending_found = spooler.find_durable_sops(&query).await;
        assert_eq!(pending_found.get(&sop_uid), Some(&sop_class));
        assert!(!pending_found.contains_key("1.2.3.701.9.9"));

        // After flushing in Staging mode.
        let flushed = spooler.flush_all().await.expect("flush");
        assert_eq!(flushed.len(), 1);
        let flushed_found = spooler.find_durable_sops(&query).await;
        assert_eq!(flushed_found.get(&sop_uid), Some(&sop_class));
        assert!(!flushed_found.contains_key("1.2.3.701.9.9"));

        spooler.shutdown().await.expect("shutdown");
    }
}
