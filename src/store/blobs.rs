use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::{Float64Type, Int32Type, UInt64Type};
use arrow_array::{Array, RecordBatch};
use futures::TryStreamExt;
use lance::Dataset;
use lance_core::ROW_ID;

use crate::encapsulated_pdf::ENCAPSULATED_PDF_SOP_CLASS_UID;
use crate::nifti::NiftiSliceInput;
use crate::part10::InstanceReconstructionInput;

use super::*;

impl DicomLanceStore {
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
    pub(super) fn inject_wado_bulkdata_uri(
        val: &mut serde_json::Value,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
        rows: i32,
        bits_allocated: i32,
    ) {
        if rows > 0 {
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
            return;
        }
        let sop_class = val
            .get("00080016")
            .and_then(|t| t.get("Value"))
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|s| s.as_str())
            .map(str::trim);
        if sop_class == Some(ENCAPSULATED_PDF_SOP_CLASS_UID) {
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "00420011".to_string(),
                    serde_json::json!({
                        "vr": "OB",
                        "BulkDataURI": format!(
                            "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/bulkdata/00420011"
                        ),
                    }),
                );
            }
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
        scanner.project(&[
            "frame_number",
            "rows",
            "bits_allocated",
            "dicom_json_header",
        ])?;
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
        let blobs = dataset
            .take_blobs(unique_row_ids, "pixel_frame_blob")
            .await?;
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
            return Err(StoreError::NotFound(
                "frames dataset does not exist".to_string(),
            ));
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
        let mut blobs =
            Self::read_unique_frame_blobs(dataset, &handle.sop_instance_uid, &unique_row_ids, None)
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

        let mut cached_payloads =
            Self::read_unique_frame_blobs(&dataset, sop_uid, &unique_row_ids, byte_range.as_ref())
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
                cached_payloads.get(&h.row_id).cloned().ok_or_else(|| {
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
            return Err(StoreError::NotFound(
                "frames dataset does not exist".to_string(),
            ));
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
            let (rid, meta) = by_frame.get(&fnum).ok_or_else(|| {
                StoreError::NotFound(format!("frame {fnum} not found for {sop_uid}"))
            })?;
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
            .ok_or_else(|| {
                StoreError::NotFound(format!("series not found: {study_uid}/{series_uid}"))
            })?;

        if series.modality.eq_ignore_ascii_case("SR") || series.frame_count <= 0 {
            return Err(StoreError::InvalidInput(format!(
                "series {series_uid} (modality {}) has no volumetric pixel frames",
                series.modality
            )));
        }

        let Some(dataset) = self.get_frames_dataset().await? else {
            return Err(StoreError::NotFound(
                "frames dataset does not exist".to_string(),
            ));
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
        let payloads = Self::read_unique_frame_blobs(
            &dataset,
            &series.series_instance_uid,
            &unique_row_ids,
            None,
        )
        .await?;
        let mut slices = Vec::with_capacity(items.len());
        for (_, _, _, rid, mut meta) in items {
            let (_, _, bytes) = payloads.get(&rid).ok_or_else(|| {
                StoreError::NotFound(format!("missing blob payload for row {rid}"))
            })?;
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
        let descriptors = self
            .get_series_frame_descriptors(study_uid, series_uid)
            .await?;
        if descriptors.is_empty() {
            return Err(StoreError::NotFound(format!(
                "no renderable frames found for series {study_uid}/{series_uid}"
            )));
        }
        let mid = &descriptors[descriptors.len() / 2];
        let mut frames = self
            .read_frames_for_render(
                study_uid,
                series_uid,
                &mid.sop_instance_uid,
                &[mid.frame_number],
            )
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
        scan.filter(&format!(
            "study_instance_uid = '{safe_study}' AND frame_count > 0"
        ))?;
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
}
