use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::{Float32Type, Float64Type, Int32Type};
use arrow_array::{Array, Float32Array, RecordBatch};
use futures::TryStreamExt;
use lance::index::DatasetIndexExt;
use lance::Dataset;
use lance_linalg::distance::MetricType;

use crate::encapsulated_pdf::{EncapsulatedPdfSummary, ENCAPSULATED_PDF_SOP_CLASS_UID};
use crate::gsps::{parse_gsps_from_dicom_json, GspsSummary};
use crate::kos::KosSummary;
use crate::rtstruct::RtStructSummary;
use crate::schema::{decode_cohort_tags, FrameRecord};
use crate::seg::{
    parse_segmentation_from_dicom_json, SegmentationMetadata, SEGMENTATION_STORAGE_UID,
};

use super::*;

impl DicomLanceStore {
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
        s_scan.project(&[
            "series_instance_uid",
            "series_description",
            "rows",
            "columns",
        ])?;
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
                    let parsed = serde_json::from_str::<GspsSummary>(trimmed)
                        .ok()
                        .or_else(|| {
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
                            || summary.referenced_series_uids.contains(&safe_ref_series);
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

    pub async fn get_study_key_objects(
        &self,
        study_uid: &str,
    ) -> Result<Vec<KosSummary>, StoreError> {
        let safe_study = validate_sql_literal(study_uid, "study_instance_uid")?;
        let Some(series_ds) = self.get_series_dataset().await? else {
            return Ok(Vec::new());
        };

        let mut s_scan = series_ds.scan();
        s_scan.project(&["series_instance_uid", "sr_text"])?;
        s_scan.filter(&format!(
            "study_instance_uid = '{safe_study}' AND modality = 'KO'"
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
                    if let Ok(summary) = serde_json::from_str::<KosSummary>(trimmed) {
                        out.push(summary);
                    }
                }
            }
        }

        out.sort_by(|a, b| {
            a.kos_series_instance_uid
                .cmp(&b.kos_series_instance_uid)
                .then_with(|| a.kos_sop_instance_uid.cmp(&b.kos_sop_instance_uid))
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
        let Some(bytes) = reconstructed
            .frames
            .into_iter()
            .next()
            .filter(|b| !b.is_empty())
        else {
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
            return Err(StoreError::NotFound(
                "frames dataset does not exist".to_string(),
            ));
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

        if let Some(m) = modality
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "ALL")
        {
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
                            (
                                m_studies.value(i).to_string(),
                                m_series.value(i).to_string(),
                            ),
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
            return Err(StoreError::NotFound(
                "frames dataset does not exist".to_string(),
            ));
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
                query_sop_class = batch["sop_class_uid"]
                    .as_string::<i32>()
                    .value(0)
                    .to_string();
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
        self.search_frames_by_vector(query_vec, None, limit, exclude_seg, exclude)
            .await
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
        let storage_version = ds.manifest().data_storage_format.version.to_string();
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

    async fn collect_model_counts(
        ds_opt: Option<&Arc<Dataset>>,
    ) -> Result<BTreeMap<String, usize>, StoreError> {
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
}
