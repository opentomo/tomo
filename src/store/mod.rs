mod blobs;
mod clinical;
mod ingest;
mod maintenance;
mod query;
mod retention;
mod types;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow_array::types::Float64Type;
use arrow_array::{Array, Float64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field as ArrowField, Schema as ArrowSchema};
use lance::dataset::builder::DatasetBuilder;
use lance::dataset::{BatchUDF, NewColumnTransform, WriteMode, WriteParams};
use lance::io::{ObjectStoreParams, StorageOptionsAccessor};
use lance::Dataset;
use lance_core::datatypes::BlobKind;
use lance_file::version::LanceFileVersion;
use tokio::sync::{Mutex, RwLock};

use crate::embedding::{Embedder, LocalMultimodalEmbedder};

pub use retention::{
    civil_yyyymmdd_from_unix_days, resolve_retention_cutoff_date, select_retention_candidates,
    RetentionCandidate, RetentionPolicy, RetentionReport,
};
use types::NamespaceRegistration;
pub use types::{
    apply_cohort_tag_delta, build_storage_options, build_storage_options_from_env,
    compute_ivf_nprobes, compute_ivf_partitions, normalize_cohort_tags, normalize_tenant_database,
    parse_storage_root, resolve_warehouse_root, resolve_warehouse_store_uri, should_use_ivf_pq,
    translate_storage_uri, validate_cohort_tag, validate_sql_literal, validate_study_date_yyyymmdd,
    BulkTagReport, DatasetMaintenanceStats, DatasetStats, DatasetVersionInfo,
    DatasetVersionsReport, DeleteSeriesReport, DeleteStudyReport, EmbeddingProvenance,
    FrameBlobPayload, FrameCohortRow, FrameDescriptor, IngestReport, InstanceSummary,
    MaintenanceOptions, MaintenanceReport, ProgressCallback, ReembedOptions, ReembedReport,
    RenderedFrameBlob, ResolvedFrameHandle, ResolvedInstanceHandle, SearchFilters, SearchMode,
    SeriesKey, SeriesSummary, SimilarFrameHit, StorageRoot, StoreError, StoreStats, StudySummary,
    MAX_BULK_TAG_TARGETS, MAX_COHORT_TAGS_PER_SERIES,
};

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
        self.get_cached_dataset(
            &self.series_uri(),
            &self.series_cache,
            &self.series_cache_hits,
        )
        .await
    }

    async fn get_frames_dataset(&self) -> Result<Option<Arc<Dataset>>, StoreError> {
        self.get_cached_dataset(
            &self.frames_uri(),
            &self.frames_cache,
            &self.frames_cache_hits,
        )
        .await
    }

    /// Returns the currently cached `(series_version, frames_version)` Lance MVCC versions
    /// (`0` if a dataset has not been created yet).
    pub async fn current_dataset_versions(&self) -> Result<(u64, u64), StoreError> {
        let series_ver = self
            .get_series_dataset()
            .await?
            .map(|ds| ds.version().version)
            .unwrap_or(0);
        let frames_ver = self
            .get_frames_dataset()
            .await?
            .map(|ds| ds.version().version)
            .unwrap_or(0);
        Ok((series_ver, frames_ver))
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
}

fn sops_sort_key(idx: i32) -> i32 {
    idx
}

#[cfg(test)]
mod tests;
