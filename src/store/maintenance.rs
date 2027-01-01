use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use arrow_array::builder::{FixedSizeListBuilder, Float32Builder, StringBuilder};
use arrow_array::cast::AsArray;
use arrow_array::types::{Float32Type, Float64Type, Int32Type, Int64Type, UInt64Type};
use arrow_array::{Array, RecordBatch};
use arrow_schema::{DataType, Field as ArrowField, Schema as ArrowSchema};
use futures::TryStreamExt;
use lance::dataset::cleanup::CleanupPolicyBuilder;
use lance::dataset::optimize::{compact_files, CompactionOptions};
use lance::dataset::{BatchUDF, NewColumnTransform};
use lance::Dataset;
use lance_core::ROW_ID;
use tokio::sync::RwLock;

use crate::schema::{
    decode_cohort_tags, encode_cohort_tags, FrameRecord, SeriesRecord, EMBEDDING_DIM,
};

use super::types::{RowVecModelMap, SeriesReembedEntry};
use super::*;

impl DicomLanceStore {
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
                    (
                        studies.value(i).to_string(),
                        series_uids.value(i).to_string(),
                    ),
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
        let predicate = format!(
            "study_instance_uid = '{safe_study}' AND series_instance_uid = '{safe_series}'"
        );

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
                *self.frames_cache.write().await =
                    Some(CachedDatasetHandle::new(Arc::new(frames_ds)));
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

    fn emit_progress(
        progress: Option<&ProgressCallback>,
        phase: &str,
        completed: usize,
        total: usize,
    ) {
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
            return Err(StoreError::Cancelled(
                "compaction cancelled before start".to_string(),
            ));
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
            return Err(StoreError::Cancelled(
                "compaction cancelled before frames".to_string(),
            ));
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
                let mut vec_builder =
                    FixedSizeListBuilder::new(Float32Builder::new(), EMBEDDING_DIM);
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
        let target_study = match opts
            .study_uid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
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

                        if target_study.as_deref().is_some_and(|t| t != st)
                            || (opts.only_stale && existing_model.as_deref() == Some(&active_model))
                        {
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
                *self.frames_cache.write().await =
                    Some(CachedDatasetHandle::new(Arc::new(frames_ds)));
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
            let frames_were_reembedded =
                target_counts_by_series.contains_key(&key) && frames_reembedded > 0;

            if target_study
                .as_deref()
                .is_some_and(|t| t != rec.study_instance_uid)
                || (opts.only_stale
                    && existing_model.as_deref() == Some(&active_model)
                    && !frames_were_reembedded)
            {
                if let Some(existing) = existing_emb {
                    series_vecs_by_rowid.insert(*rid, (existing.clone(), existing_model.clone()));
                }
                if target_study
                    .as_deref()
                    .is_none_or(|t| t == rec.study_instance_uid)
                {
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
}
