use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::{Array, RecordBatch, RecordBatchIterator};
use futures::TryStreamExt;
use lance::dataset::{MergeInsertBuilder, WhenMatched, WhenNotMatched, WriteMode};
use lance::index::vector::VectorIndexParams;
use lance::index::DatasetIndexExt;
use lance::Dataset;
use lance_index::optimize::OptimizeOptions;
use lance_index::scalar::{InvertedIndexParams, ScalarIndexParams};
use lance_index::IndexType;
use lance_linalg::distance::MetricType;
use lance_namespace::error::NamespaceError;
use lance_namespace::models::{CreateNamespaceRequest, RegisterTableRequest};
use lance_namespace::LanceNamespace;
use lance_namespace_impls::DirectoryNamespaceBuilder;

use crate::dicom_ingest::IngestedSeries;
use crate::schema::{build_frames_batch, build_series_batch, decode_cohort_tags};

use super::types::is_namespace_error;
use super::*;

impl DicomLanceStore {
    pub(super) async fn upsert_dataset(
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
                    let anchor = keys
                        .first()
                        .map(String::as_str)
                        .unwrap_or("study_instance_uid");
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
                        let tags_col =
                            has_cohort_tags.then(|| batch["cohort_tags"].as_string::<i32>());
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
            *self.frames_cache.write().await =
                Some(CachedDatasetHandle::new(Arc::clone(&arc_frames)));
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
                    .entry((
                        rec.study_instance_uid.clone(),
                        rec.series_instance_uid.clone(),
                    ))
                    .or_insert(0) += 1;
            }
            let mut reconcile_literals = Vec::new();
            let mut seen_reconcile = HashSet::new();
            for rec in &series_records {
                let key = (
                    rec.study_instance_uid.clone(),
                    rec.series_instance_uid.clone(),
                );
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

    pub(super) async fn ensure_registered_in_namespace(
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

    pub(super) async fn ensure_series_indexes(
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

    pub(super) async fn ensure_frames_indexes(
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
}
