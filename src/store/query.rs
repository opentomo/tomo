use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::{Float32Type, Float64Type, Int32Type};
use arrow_array::{Array, Float32Array, RecordBatch};
use futures::TryStreamExt;
use lance::Dataset;
use lance_index::scalar::FullTextSearchQuery;
use lance_linalg::distance::MetricType;

use crate::embedding::rrf_fuse;
use crate::schema::{decode_cohort_tags, decode_uid_list};

use super::*;

impl DicomLanceStore {
    pub(super) fn build_series_filter(
        filters: &SearchFilters<'_>,
    ) -> Result<Option<String>, StoreError> {
        let mut clauses = Vec::new();
        if let Some(m) = filters
            .modality
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "ALL")
        {
            let safe = validate_sql_literal(m, "modality")?;
            clauses.push(format!("modality = '{safe}'"));
        }
        if let Some(pid) = filters.patient_id.map(str::trim).filter(|s| !s.is_empty()) {
            let safe = validate_sql_literal(pid, "patient_id")?;
            clauses.push(format!("patient_id = '{safe}'"));
        }
        if let Some(bp) = filters
            .body_part
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "ALL")
        {
            let safe = validate_sql_literal(bp, "body_part")?.to_uppercase();
            clauses.push(format!("upper(body_part_examined) = '{safe}'"));
        }

        let from = filters
            .study_date_from
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let to = filters
            .study_date_to
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if from.is_some() || to.is_some() {
            clauses.push("study_date != ''".to_string());
        }

        if let (Some(f), Some(t)) = (from, to) {
            let safe_f = validate_study_date_yyyymmdd(f, "study_date_from")?;
            let safe_t = validate_study_date_yyyymmdd(t, "study_date_to")?;
            if safe_f > safe_t {
                return Err(StoreError::InvalidInput(
                    "study_date_from must be <= study_date_to".to_string(),
                ));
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
            if let Some(raw) = value
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("ALL"))
            {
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
            clauses.push(format!("ctdi_vol IS NOT NULL AND ctdi_vol <= {max_ctdi}"));
        }

        if clauses.is_empty() {
            Ok(None)
        } else {
            Ok(Some(clauses.join(" AND ")))
        }
    }

    pub(super) fn extract_series_rows(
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

    /// Looks up the first series summary row for a study without fetching pixel payloads.
    pub async fn get_study_first_series_summary(
        &self,
        study_uid: &str,
    ) -> Result<Option<SeriesSummary>, StoreError> {
        let Some(dataset) = self.get_series_dataset().await? else {
            return Ok(None);
        };
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;

        let mut scanner = dataset.scan();
        scanner.project(&Self::series_projection_for(&dataset))?;
        scanner.filter(&format!("study_instance_uid = '{safe_study}'"))?;
        scanner.limit(Some(1), None)?;

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        Ok(Self::extract_series_rows(&batches, None, false)
            .into_iter()
            .next())
    }

    pub(super) async fn checkout_dataset_version(
        dataset: &Arc<Dataset>,
        version: Option<u64>,
        label: &str,
    ) -> Result<Arc<Dataset>, StoreError> {
        match version {
            Some(v) => dataset
                .checkout_version(v)
                .await
                .map(Arc::new)
                .map_err(|_| {
                    StoreError::NotFound(format!("{label} dataset version {v} not found"))
                }),
            None => Ok(Arc::clone(dataset)),
        }
    }

    async fn collect_versions(
        ds_opt: Option<&Arc<Dataset>>,
    ) -> Result<(u64, Vec<DatasetVersionInfo>), StoreError> {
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
                            (
                                row.study_instance_uid.clone(),
                                row.series_instance_uid.clone(),
                            ),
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
                    (
                        row.study_instance_uid.clone(),
                        row.series_instance_uid.clone(),
                    ),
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
        self.search_series_with_filters(
            query,
            &SearchFilters {
                modality,
                patient_id,
                ..Default::default()
            },
            limit,
            mode,
        )
        .await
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
        if filters.tag.map(str::trim).is_some_and(|s| !s.is_empty())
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
            (
                filters.max_slice_thickness_mm.is_some(),
                "slice_thickness_mm",
            ),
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
                let batches: Vec<RecordBatch> =
                    scanner.try_into_stream().await?.try_collect().await?;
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

    /// Scans only scalar metadata (`slice_sort_index = 0`) from `dicom_frames.lance` to collect
    /// optional `PatientBirthDate (0010,0030)` and `PatientSex (0010,0040)` per study with zero pixel I/O.
    pub async fn get_study_patient_demographics(
        &self,
        study_uids: Option<&[String]>,
    ) -> Result<HashMap<String, (Option<String>, Option<String>)>, StoreError> {
        let mut out: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
        if let Some(uids) = study_uids {
            if uids.is_empty() {
                return Ok(out);
            }
        }
        let Some(dataset) = self.get_frames_dataset().await? else {
            return Ok(out);
        };
        if dataset.count_rows(None).await? == 0 {
            return Ok(out);
        }

        let mut filter = "slice_sort_index = 0".to_string();
        if let Some(uids) = study_uids {
            let mut quoted = Vec::with_capacity(uids.len());
            for uid in uids {
                let safe = validate_sql_literal(uid.trim(), "study_instance_uid")?;
                quoted.push(format!("'{safe}'"));
            }
            filter.push_str(&format!(" AND study_instance_uid IN ({})", quoted.join(", ")));
        }

        let mut scanner = dataset.scan();
        scanner.project(&["study_instance_uid", "dicom_json_header"])?;
        scanner.filter(&filter)?;
        scanner.prefilter(true);

        let batches: Vec<RecordBatch> = scanner.try_into_stream().await?.try_collect().await?;
        for batch in &batches {
            let st_col = batch["study_instance_uid"].as_string::<i32>();
            let json_col = batch["dicom_json_header"].as_string::<i32>();
            for i in 0..batch.num_rows() {
                if st_col.is_null(i) || json_col.is_null(i) {
                    continue;
                }
                let st_uid = st_col.value(i);
                let entry = out.entry(st_uid.to_string()).or_insert((None, None));
                if entry.0.is_some() && entry.1.is_some() {
                    continue;
                }
                let raw_json = json_col.value(i);
                if raw_json.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_json) else {
                    continue;
                };
                if entry.0.is_none() {
                    entry.0 = val
                        .get("00100030")
                        .and_then(|t| t.get("Value"))
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|s| s.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
                if entry.1.is_none() {
                    entry.1 = val
                        .get("00100040")
                        .and_then(|t| t.get("Value"))
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|s| s.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
        }
        Ok(out)
    }
}
