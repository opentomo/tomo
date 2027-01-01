use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, DicomValue, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::{FrameDescriptor, SeriesSummary};

pub const RTSTRUCT_SOP_CLASS_UID: &str = "1.2.840.10008.5.1.4.1.1.481.3";

static RTSTRUCT_UID_SEQ: AtomicU64 = AtomicU64::new(1);

// DICOM PS3.3 RT Structure Set tags (Group 3006)
const TAG_STRUCTURE_SET_LABEL: Tag = Tag(0x3006, 0x0002);
const TAG_STRUCTURE_SET_NAME: Tag = Tag(0x3006, 0x0004);
const TAG_STRUCTURE_SET_DATE: Tag = Tag(0x3006, 0x0008);
const TAG_STRUCTURE_SET_TIME: Tag = Tag(0x3006, 0x0009);
const TAG_REFERENCED_FRAME_OF_REFERENCE_SEQ: Tag = Tag(0x3006, 0x0010);
const TAG_RT_REFERENCED_STUDY_SEQ: Tag = Tag(0x3006, 0x0012);
const TAG_RT_REFERENCED_SERIES_SEQ: Tag = Tag(0x3006, 0x0014);
const TAG_CONTOUR_IMAGE_SEQ: Tag = Tag(0x3006, 0x0016);
const TAG_STRUCTURE_SET_ROI_SEQ: Tag = Tag(0x3006, 0x0020);
const TAG_ROI_NUMBER: Tag = Tag(0x3006, 0x0022);
const TAG_REFERENCED_FRAME_OF_REFERENCE_UID: Tag = Tag(0x3006, 0x0024);
const TAG_ROI_NAME: Tag = Tag(0x3006, 0x0026);
const TAG_ROI_DESCRIPTION: Tag = Tag(0x3006, 0x0028);
const TAG_ROI_DISPLAY_COLOR: Tag = Tag(0x3006, 0x002A);
const TAG_ROI_GENERATION_ALGORITHM: Tag = Tag(0x3006, 0x0036);
const TAG_ROI_CONTOUR_SEQ: Tag = Tag(0x3006, 0x0039);
const TAG_CONTOUR_SEQ: Tag = Tag(0x3006, 0x0040);
const TAG_CONTOUR_GEOMETRIC_TYPE: Tag = Tag(0x3006, 0x0042);
const TAG_NUMBER_OF_CONTOUR_POINTS: Tag = Tag(0x3006, 0x0046);
const TAG_CONTOUR_DATA: Tag = Tag(0x3006, 0x0050);
const TAG_RT_ROI_OBSERVATIONS_SEQ: Tag = Tag(0x3006, 0x0080);
const TAG_OBSERVATION_NUMBER: Tag = Tag(0x3006, 0x0082);
const TAG_REFERENCED_ROI_NUMBER: Tag = Tag(0x3006, 0x0084);
const TAG_RT_ROI_INTERPRETED_TYPE: Tag = Tag(0x3006, 0x00A4);
const TAG_ROI_INTERPRETER: Tag = Tag(0x3006, 0x00A6);

/// Deterministic high-contrast clinical ROI fallback color palette (RGB).
const DEFAULT_ROI_COLORS: &[[u8; 3]] = &[
    [255, 64, 64],   // PTV / primary target red
    [0, 220, 120],   // green
    [64, 168, 255],  // sky blue
    [255, 200, 40],  // amber
    [220, 96, 255],  // magenta
    [0, 224, 224],   // cyan
    [255, 132, 48],  // orange
    [160, 240, 80],  // lime
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RtContourSlice {
    pub referenced_sop_instance_uid: Option<String>,
    pub geometric_type: String,
    pub z_mm: Option<f64>,
    pub points: Vec<[f64; 3]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RtRoi {
    pub roi_number: i32,
    pub roi_name: String,
    pub roi_description: String,
    pub roi_interpreted_type: String,
    pub display_color_rgb: [u8; 3],
    pub contour_count: usize,
    pub point_count: usize,
    pub contours: Vec<RtContourSlice>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RtStructSummary {
    pub rt_series_instance_uid: String,
    pub rt_sop_instance_uid: String,
    pub referenced_study_uid: String,
    pub referenced_series_uids: Vec<String>,
    pub referenced_frame_of_reference_uid: Option<String>,
    pub structure_set_label: String,
    pub structure_set_name: String,
    pub structure_set_date: String,
    pub rois: Vec<RtRoi>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateRtContourInput {
    #[serde(default)]
    pub referenced_sop_instance_uid: Option<String>,
    #[serde(default)]
    pub geometric_type: Option<String>,
    pub points: Vec<[f64; 3]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateRtRoiInput {
    #[serde(default)]
    pub roi_number: Option<i32>,
    pub roi_name: String,
    #[serde(default)]
    pub roi_description: Option<String>,
    #[serde(default)]
    pub roi_interpreted_type: Option<String>,
    #[serde(default)]
    pub display_color_rgb: Option<[u8; 3]>,
    #[serde(default)]
    pub contours: Vec<CreateRtContourInput>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateRtStructRequest {
    pub label: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub frame_of_reference_uid: Option<String>,
    #[serde(default)]
    pub rois: Vec<CreateRtRoiInput>,
    #[serde(default)]
    pub deidentify: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct GeneratedRtStruct {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub dcm_bytes: Vec<u8>,
    pub summary: RtStructSummary,
}

fn new_rtstruct_uid(kind: &str, seed: &str) -> String {
    let seq = RTSTRUCT_UID_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(kind.as_bytes());
    hasher.update(b":");
    hasher.update(seed.as_bytes());
    hasher.update(b":");
    hasher.update(nanos.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    let digest = hasher.finalize();
    let mut raw16 = [0u8; 16];
    raw16.copy_from_slice(&digest[..16]);
    format!("2.25.{}", u128::from_be_bytes(raw16))
}

fn utc_date_time_compact() -> (String, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let hour = tod / 3_600;
    let minute = (tod % 3_600) / 60;
    let second = tod % 60;

    // Howard Hinnant civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if month <= 2 { 1 } else { 0 };
    (
        format!("{year:04}{month:02}{day:02}"),
        format!("{hour:02}{minute:02}{second:02}"),
    )
}

fn default_roi_color(idx: usize) -> [u8; 3] {
    DEFAULT_ROI_COLORS[idx % DEFAULT_ROI_COLORS.len()]
}

fn put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: &str) {
    obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
}

fn opt_str(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    let s = elem.to_str().ok()?;
    let trimmed = s.trim().trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn opt_i32(obj: &InMemDicomObject, tag: Tag) -> Option<i32> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    elem.to_int::<i32>()
        .ok()
        .or_else(|| elem.to_str().ok()?.trim().parse::<i32>().ok())
}

fn seq_items(obj: &InMemDicomObject, tag: Tag) -> Option<&[InMemDicomObject]> {
    match obj.element_opt(tag).ok().flatten()?.value() {
        DicomValue::Sequence(seq) => Some(seq.items()),
        _ => None,
    }
}

fn parse_rgb_color(obj: &InMemDicomObject) -> Option<[u8; 3]> {
    let elem = obj.element_opt(TAG_ROI_DISPLAY_COLOR).ok().flatten()?;
    if let Ok(vals) = elem.to_multi_int::<i32>() {
        if vals.len() >= 3 {
            return Some([
                vals[0].clamp(0, 255) as u8,
                vals[1].clamp(0, 255) as u8,
                vals[2].clamp(0, 255) as u8,
            ]);
        }
    }
    let raw = elem.to_str().ok()?;
    let parts: Vec<i32> = raw
        .split('\\')
        .filter_map(|p| p.trim().parse::<i32>().ok())
        .collect();
    if parts.len() >= 3 {
        Some([
            parts[0].clamp(0, 255) as u8,
            parts[1].clamp(0, 255) as u8,
            parts[2].clamp(0, 255) as u8,
        ])
    } else {
        None
    }
}

fn parse_contour_points(obj: &InMemDicomObject) -> Vec<[f64; 3]> {
    let Ok(Some(elem)) = obj.element_opt(TAG_CONTOUR_DATA) else {
        return Vec::new();
    };
    let coords: Vec<f64> = if let Ok(vals) = elem.to_multi_float64() {
        vals
    } else if let Ok(raw) = elem.to_str() {
        raw.split('\\')
            .filter_map(|p| p.trim().parse::<f64>().ok())
            .collect()
    } else {
        Vec::new()
    };

    coords
        .as_chunks::<3>()
        .0
        .iter()
        .filter_map(|c| {
            if c[0].is_finite() && c[1].is_finite() && c[2].is_finite() {
                Some([c[0], c[1], c[2]])
            } else {
                None
            }
        })
        .collect()
}

fn mean_z_mm(points: &[[f64; 3]]) -> Option<f64> {
    if points.is_empty() {
        return None;
    }
    let sum: f64 = points.iter().map(|p| p[2]).sum();
    Some(sum / points.len() as f64)
}

fn validate_geometric_type(raw: &str) -> Result<String, String> {
    let clean = raw.trim().to_ascii_uppercase();
    match clean.as_str() {
        "CLOSED_PLANAR" | "OPEN_PLANAR" | "POINT" => Ok(clean),
        other => Err(format!(
            "unsupported RTSTRUCT ContourGeometricType {other:?}; expected CLOSED_PLANAR, OPEN_PLANAR, or POINT"
        )),
    }
}

fn min_points_for_geometry(geom: &str) -> usize {
    match geom {
        "CLOSED_PLANAR" => 3,
        "OPEN_PLANAR" => 2,
        _ => 1,
    }
}

fn sanitize_sh_label(raw: &str) -> Result<String, String> {
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() && *c != '\\')
        .take(16)
        .collect();
    let trimmed = clean.trim().to_string();
    if trimmed.is_empty() {
        return Err("RTSTRUCT label must be non-empty".to_string());
    }
    Ok(trimmed)
}

fn format_ds_f64(v: f64) -> String {
    // Format compactly within DICOM VR::DS 16-byte limit
    let s = format!("{v:.4}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" || trimmed.is_empty() {
        "0".to_string()
    } else if trimmed.len() <= 16 {
        trimmed.to_string()
    } else {
        format!("{v:.3}")
    }
}

/// Walks `ReferencedFrameOfReferenceSequence (3006,0010)` -> `RTReferencedStudySequence (3006,0012)`
/// -> `RTReferencedSeriesSequence (3006,0014)` -> `SeriesInstanceUID (0020,000E)`.
pub fn extract_rtstruct_referenced_series_uids(ds: &InMemDicomObject) -> Vec<String> {
    let mut set = BTreeSet::new();
    if let Some(for_items) = seq_items(ds, TAG_REFERENCED_FRAME_OF_REFERENCE_SEQ) {
        for for_item in for_items {
            if let Some(study_items) = seq_items(for_item, TAG_RT_REFERENCED_STUDY_SEQ) {
                for study_item in study_items {
                    if let Some(series_items) = seq_items(study_item, TAG_RT_REFERENCED_SERIES_SEQ)
                    {
                        for series_item in series_items {
                            if let Some(uid) = opt_str(series_item, tags::SERIES_INSTANCE_UID) {
                                set.insert(uid);
                            }
                        }
                    }
                }
            }
        }
    }
    set.into_iter().collect()
}

/// Parses a DICOM PS3.3 RT Structure Set (`1.2.840.10008.5.1.4.1.1.481.3`) dataset into [`RtStructSummary`].
pub fn parse_rtstruct_from_dicom_object(
    ds: &InMemDicomObject,
    study_uid: &str,
    series_uid: &str,
    sop_uid: &str,
    series_description: &str,
) -> Option<RtStructSummary> {
    let has_roi_seq = seq_items(ds, TAG_STRUCTURE_SET_ROI_SEQ).is_some();
    let has_contour_seq = seq_items(ds, TAG_ROI_CONTOUR_SEQ).is_some();
    let label_opt = opt_str(ds, TAG_STRUCTURE_SET_LABEL);
    if !has_roi_seq && !has_contour_seq && label_opt.is_none() {
        return None;
    }

    let referenced_series_uids = extract_rtstruct_referenced_series_uids(ds);
    let referenced_frame_of_reference_uid = seq_items(ds, TAG_REFERENCED_FRAME_OF_REFERENCE_SEQ)
        .and_then(|items| items.first())
        .and_then(|item| opt_str(item, tags::FRAME_OF_REFERENCE_UID))
        .or_else(|| opt_str(ds, tags::FRAME_OF_REFERENCE_UID));

    let structure_set_label = label_opt
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| series_description.to_string());
    let structure_set_name =
        opt_str(ds, TAG_STRUCTURE_SET_NAME).unwrap_or_else(|| series_description.to_string());
    let structure_set_date = opt_str(ds, TAG_STRUCTURE_SET_DATE)
        .or_else(|| opt_str(ds, tags::STUDY_DATE))
        .unwrap_or_default();

    let mut roi_meta: BTreeMap<i32, (String, String)> = BTreeMap::new();
    if let Some(items) = seq_items(ds, TAG_STRUCTURE_SET_ROI_SEQ) {
        for item in items {
            if let Some(num) = opt_i32(item, TAG_ROI_NUMBER) {
                let name = opt_str(item, TAG_ROI_NAME).unwrap_or_else(|| format!("ROI {num}"));
                let desc = opt_str(item, TAG_ROI_DESCRIPTION).unwrap_or_default();
                roi_meta.insert(num, (name, desc));
            }
        }
    }

    let mut obs_types: BTreeMap<i32, String> = BTreeMap::new();
    if let Some(items) = seq_items(ds, TAG_RT_ROI_OBSERVATIONS_SEQ) {
        for item in items {
            if let Some(num) = opt_i32(item, TAG_REFERENCED_ROI_NUMBER) {
                if let Some(interp) = opt_str(item, TAG_RT_ROI_INTERPRETED_TYPE) {
                    obs_types.insert(num, interp);
                }
            }
        }
    }

    let mut contour_map: BTreeMap<i32, (Option<[u8; 3]>, Vec<RtContourSlice>)> = BTreeMap::new();
    if let Some(items) = seq_items(ds, TAG_ROI_CONTOUR_SEQ) {
        for item in items {
            let Some(num) = opt_i32(item, TAG_REFERENCED_ROI_NUMBER) else {
                continue;
            };
            let color = parse_rgb_color(item);
            let mut slices = Vec::new();
            if let Some(c_items) = seq_items(item, TAG_CONTOUR_SEQ) {
                for c_item in c_items {
                    let points = parse_contour_points(c_item);
                    if points.is_empty() {
                        continue;
                    }
                    let geom = opt_str(c_item, TAG_CONTOUR_GEOMETRIC_TYPE)
                        .unwrap_or_else(|| "CLOSED_PLANAR".to_string());
                    let ref_sop = seq_items(c_item, TAG_CONTOUR_IMAGE_SEQ)
                        .and_then(|imgs| imgs.first())
                        .and_then(|img| opt_str(img, tags::REFERENCED_SOP_INSTANCE_UID));
                    let z_mm = mean_z_mm(&points);
                    slices.push(RtContourSlice {
                        referenced_sop_instance_uid: ref_sop,
                        geometric_type: geom,
                        z_mm,
                        points,
                    });
                }
            }
            contour_map.insert(num, (color, slices));
        }
    }

    let mut all_nums: BTreeSet<i32> = BTreeSet::new();
    all_nums.extend(roi_meta.keys().copied());
    all_nums.extend(contour_map.keys().copied());

    let mut rois = Vec::with_capacity(all_nums.len());
    for (idx, num) in all_nums.into_iter().enumerate() {
        let (roi_name, roi_description) = roi_meta
            .remove(&num)
            .unwrap_or_else(|| (format!("ROI {num}"), String::new()));
        let roi_interpreted_type = obs_types
            .remove(&num)
            .unwrap_or_else(|| "ORGAN".to_string());
        let (color_opt, contours) = contour_map.remove(&num).unwrap_or((None, Vec::new()));
        let display_color_rgb = color_opt.unwrap_or_else(|| default_roi_color(idx));
        let contour_count = contours.len();
        let point_count = contours.iter().map(|c| c.points.len()).sum();
        rois.push(RtRoi {
            roi_number: num,
            roi_name,
            roi_description,
            roi_interpreted_type,
            display_color_rgb,
            contour_count,
            point_count,
            contours,
        });
    }

    Some(RtStructSummary {
        rt_series_instance_uid: series_uid.to_string(),
        rt_sop_instance_uid: sop_uid.to_string(),
        referenced_study_uid: study_uid.to_string(),
        referenced_series_uids,
        referenced_frame_of_reference_uid,
        structure_set_label,
        structure_set_name,
        structure_set_date,
        rois,
    })
}

/// Builds a DICOM PS3.3 RT Structure Set (`1.2.840.10008.5.1.4.1.1.481.3`) Part-10 object.
pub fn build_rtstruct_part10(
    parent: &SeriesSummary,
    frame_descriptors: &[FrameDescriptor],
    frame_of_reference_uid: Option<&str>,
    req: &CreateRtStructRequest,
) -> Result<GeneratedRtStruct, String> {
    let label = sanitize_sh_label(&req.label)?;
    if req.rois.is_empty() {
        return Err("RTSTRUCT requires at least one ROI".to_string());
    }

    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&label)
        .to_string();
    let series_desc = req
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("RTSTRUCT: {label}"));

    let (ss_date, ss_time) = utc_date_time_compact();
    let rt_series_uid = new_rtstruct_uid("rt-series", &parent.series_instance_uid);
    let rt_sop_uid = new_rtstruct_uid("rt-sop", &rt_series_uid);
    let for_uid = req
        .frame_of_reference_uid
        .as_deref()
        .or(frame_of_reference_uid)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| new_rtstruct_uid("for", &parent.study_instance_uid));

    let default_ref_sop_class = match parent.modality.trim().to_ascii_uppercase().as_str() {
        "MR" => uids::MR_IMAGE_STORAGE,
        "PT" => uids::POSITRON_EMISSION_TOMOGRAPHY_IMAGE_STORAGE,
        _ => uids::CT_IMAGE_STORAGE,
    };

    // Map referenced SOP -> SOPClassUID (deduplicated)
    let mut ref_sop_classes: BTreeMap<String, String> = BTreeMap::new();
    for fd in frame_descriptors {
        let sop = fd.sop_instance_uid.trim();
        if !sop.is_empty() {
            let cls = if fd.sop_class_uid.trim().is_empty() {
                default_ref_sop_class
            } else {
                fd.sop_class_uid.trim()
            };
            ref_sop_classes
                .entry(sop.to_string())
                .or_insert_with(|| cls.to_string());
        }
    }

    let mut used_roi_nums: BTreeSet<i32> = BTreeSet::new();
    let mut next_auto_num = 1i32;
    let mut ss_roi_items = Vec::with_capacity(req.rois.len());
    let mut roi_contour_items = Vec::with_capacity(req.rois.len());
    let mut roi_obs_items = Vec::with_capacity(req.rois.len());
    let mut summary_rois = Vec::with_capacity(req.rois.len());

    for (idx, roi_in) in req.rois.iter().enumerate() {
        let roi_name = roi_in.roi_name.trim();
        if roi_name.is_empty() {
            return Err(format!("ROI at index {idx} must have a non-empty roi_name"));
        }
        let roi_num = match roi_in.roi_number {
            Some(n) if n > 0 => {
                if !used_roi_nums.insert(n) {
                    return Err(format!("duplicate roi_number {n}"));
                }
                n
            }
            Some(n) => return Err(format!("roi_number must be > 0, got {n}")),
            None => {
                while used_roi_nums.contains(&next_auto_num) {
                    next_auto_num += 1;
                }
                let chosen = next_auto_num;
                used_roi_nums.insert(chosen);
                next_auto_num += 1;
                chosen
            }
        };

        let roi_desc = roi_in
            .roi_description
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let interpreted_type = roi_in
            .roi_interpreted_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("ORGAN")
            .to_ascii_uppercase();
        let color = roi_in
            .display_color_rgb
            .unwrap_or_else(|| default_roi_color(idx));

        // StructureSetROISequence item
        let mut ss_roi = InMemDicomObject::new_empty();
        put_str(&mut ss_roi, TAG_ROI_NUMBER, VR::IS, &roi_num.to_string());
        put_str(
            &mut ss_roi,
            TAG_REFERENCED_FRAME_OF_REFERENCE_UID,
            VR::UI,
            &for_uid,
        );
        put_str(&mut ss_roi, TAG_ROI_NAME, VR::LO, roi_name);
        if !roi_desc.is_empty() {
            put_str(&mut ss_roi, TAG_ROI_DESCRIPTION, VR::ST, &roi_desc);
        }
        put_str(&mut ss_roi, TAG_ROI_GENERATION_ALGORITHM, VR::CS, "MANUAL");
        ss_roi_items.push(ss_roi);

        // Contour items
        let mut contour_items = Vec::with_capacity(roi_in.contours.len());
        let mut summary_contours = Vec::with_capacity(roi_in.contours.len());
        for (c_idx, c_in) in roi_in.contours.iter().enumerate() {
            let geom = validate_geometric_type(
                c_in.geometric_type.as_deref().unwrap_or("CLOSED_PLANAR"),
            )?;
            let min_pts = min_points_for_geometry(&geom);
            if c_in.points.len() < min_pts {
                return Err(format!(
                    "ROI {roi_name:?} contour {c_idx} ({geom}) requires at least {min_pts} points, got {}",
                    c_in.points.len()
                ));
            }
            let mut flat = Vec::with_capacity(c_in.points.len() * 3);
            for pt in &c_in.points {
                if !pt[0].is_finite() || !pt[1].is_finite() || !pt[2].is_finite() {
                    return Err(format!(
                        "ROI {roi_name:?} contour {c_idx} contains non-finite coordinate"
                    ));
                }
                flat.push(format_ds_f64(pt[0]));
                flat.push(format_ds_f64(pt[1]));
                flat.push(format_ds_f64(pt[2]));
            }

            let mut c_obj = InMemDicomObject::new_empty();
            let ref_sop = c_in
                .referenced_sop_instance_uid
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(ref sop) = ref_sop {
                let cls = ref_sop_classes
                    .entry(sop.clone())
                    .or_insert_with(|| default_ref_sop_class.to_string())
                    .clone();
                let mut img_ref = InMemDicomObject::new_empty();
                put_str(&mut img_ref, tags::REFERENCED_SOP_CLASS_UID, VR::UI, &cls);
                put_str(
                    &mut img_ref,
                    tags::REFERENCED_SOP_INSTANCE_UID,
                    VR::UI,
                    sop,
                );
                c_obj.put_element(DataElement::new(
                    TAG_CONTOUR_IMAGE_SEQ,
                    VR::SQ,
                    DataSetSequence::new(vec![img_ref], Length::UNDEFINED),
                ));
            }
            put_str(&mut c_obj, TAG_CONTOUR_GEOMETRIC_TYPE, VR::CS, &geom);
            put_str(
                &mut c_obj,
                TAG_NUMBER_OF_CONTOUR_POINTS,
                VR::IS,
                &c_in.points.len().to_string(),
            );
            put_str(&mut c_obj, TAG_CONTOUR_DATA, VR::DS, &flat.join("\\"));
            contour_items.push(c_obj);

            summary_contours.push(RtContourSlice {
                referenced_sop_instance_uid: ref_sop,
                geometric_type: geom,
                z_mm: mean_z_mm(&c_in.points),
                points: c_in.points.clone(),
            });
        }

        // ROIContourSequence item
        let mut rc_item = InMemDicomObject::new_empty();
        put_str(
            &mut rc_item,
            TAG_ROI_DISPLAY_COLOR,
            VR::IS,
            &format!("{}\\{}\\{}", color[0], color[1], color[2]),
        );
        if !contour_items.is_empty() {
            rc_item.put_element(DataElement::new(
                TAG_CONTOUR_SEQ,
                VR::SQ,
                DataSetSequence::new(contour_items, Length::UNDEFINED),
            ));
        }
        put_str(
            &mut rc_item,
            TAG_REFERENCED_ROI_NUMBER,
            VR::IS,
            &roi_num.to_string(),
        );
        roi_contour_items.push(rc_item);

        // RTROIObservationsSequence item
        let mut obs_item = InMemDicomObject::new_empty();
        put_str(
            &mut obs_item,
            TAG_OBSERVATION_NUMBER,
            VR::IS,
            &((idx + 1).to_string()),
        );
        put_str(
            &mut obs_item,
            TAG_REFERENCED_ROI_NUMBER,
            VR::IS,
            &roi_num.to_string(),
        );
        put_str(
            &mut obs_item,
            TAG_RT_ROI_INTERPRETED_TYPE,
            VR::CS,
            &interpreted_type,
        );
        put_str(&mut obs_item, TAG_ROI_INTERPRETER, VR::PN, "Tomo^Viewer");
        roi_obs_items.push(obs_item);

        let contour_count = summary_contours.len();
        let point_count = summary_contours.iter().map(|c| c.points.len()).sum();
        summary_rois.push(RtRoi {
            roi_number: roi_num,
            roi_name: roi_name.to_string(),
            roi_description: roi_desc,
            roi_interpreted_type: interpreted_type,
            display_color_rgb: color,
            contour_count,
            point_count,
            contours: summary_contours,
        });
    }

    summary_rois.sort_by_key(|r| r.roi_number);

    // ReferencedFrameOfReferenceSequence -> RTReferencedStudySequence -> RTReferencedSeriesSequence
    let contour_img_refs: Vec<InMemDicomObject> = ref_sop_classes
        .iter()
        .map(|(sop, cls)| {
            let mut img = InMemDicomObject::new_empty();
            put_str(&mut img, tags::REFERENCED_SOP_CLASS_UID, VR::UI, cls);
            put_str(&mut img, tags::REFERENCED_SOP_INSTANCE_UID, VR::UI, sop);
            img
        })
        .collect();
    let mut ref_series_item = InMemDicomObject::new_empty();
    put_str(
        &mut ref_series_item,
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        &parent.series_instance_uid,
    );
    if !contour_img_refs.is_empty() {
        ref_series_item.put_element(DataElement::new(
            TAG_CONTOUR_IMAGE_SEQ,
            VR::SQ,
            DataSetSequence::new(contour_img_refs, Length::UNDEFINED),
        ));
    }
    let mut ref_study_item = InMemDicomObject::new_empty();
    put_str(
        &mut ref_study_item,
        tags::REFERENCED_SOP_CLASS_UID,
        VR::UI,
        "1.2.840.10008.3.1.2.3.1", // Detached Study Management SOP Class (Retired)
    );
    put_str(
        &mut ref_study_item,
        tags::REFERENCED_SOP_INSTANCE_UID,
        VR::UI,
        &parent.study_instance_uid,
    );
    ref_study_item.put_element(DataElement::new(
        TAG_RT_REFERENCED_SERIES_SEQ,
        VR::SQ,
        DataSetSequence::new(vec![ref_series_item], Length::UNDEFINED),
    ));
    let mut ref_for_item = InMemDicomObject::new_empty();
    put_str(
        &mut ref_for_item,
        tags::FRAME_OF_REFERENCE_UID,
        VR::UI,
        &for_uid,
    );
    ref_for_item.put_element(DataElement::new(
        TAG_RT_REFERENCED_STUDY_SEQ,
        VR::SQ,
        DataSetSequence::new(vec![ref_study_item], Length::UNDEFINED),
    ));

    let mut ds = InMemDicomObject::new_empty();
    put_str(&mut ds, tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192");
    put_str(&mut ds, tags::PATIENT_ID, VR::LO, &parent.patient_id);
    put_str(&mut ds, tags::PATIENT_NAME, VR::PN, &parent.patient_name);
    put_str(&mut ds, tags::PATIENT_BIRTH_DATE, VR::DA, "");
    put_str(&mut ds, tags::PATIENT_SEX, VR::CS, "");
    put_str(
        &mut ds,
        tags::ACCESSION_NUMBER,
        VR::SH,
        &parent.accession_number,
    );
    put_str(&mut ds, tags::STUDY_DATE, VR::DA, &parent.study_date);
    put_str(
        &mut ds,
        tags::STUDY_TIME,
        VR::TM,
        parent.study_time.as_deref().unwrap_or(""),
    );
    put_str(&mut ds, tags::REFERRING_PHYSICIAN_NAME, VR::PN, "");
    put_str(&mut ds, tags::STUDY_ID, VR::SH, "");
    put_str(&mut ds, tags::MANUFACTURER, VR::LO, "Tomo");
    put_str(
        &mut ds,
        tags::STUDY_DESCRIPTION,
        VR::LO,
        &parent.study_description,
    );
    put_str(
        &mut ds,
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        &parent.study_instance_uid,
    );
    put_str(&mut ds, tags::SERIES_INSTANCE_UID, VR::UI, &rt_series_uid);
    put_str(&mut ds, tags::SOP_CLASS_UID, VR::UI, RTSTRUCT_SOP_CLASS_UID);
    put_str(&mut ds, tags::SOP_INSTANCE_UID, VR::UI, &rt_sop_uid);
    put_str(&mut ds, tags::MODALITY, VR::CS, "RTSTRUCT");
    put_str(&mut ds, tags::SERIES_NUMBER, VR::IS, "910");
    put_str(&mut ds, tags::SERIES_DESCRIPTION, VR::LO, &series_desc);
    put_str(&mut ds, tags::INSTANCE_NUMBER, VR::IS, "1");

    put_str(&mut ds, TAG_STRUCTURE_SET_LABEL, VR::SH, &label);
    put_str(&mut ds, TAG_STRUCTURE_SET_NAME, VR::LO, &name);
    put_str(&mut ds, TAG_STRUCTURE_SET_DATE, VR::DA, &ss_date);
    put_str(&mut ds, TAG_STRUCTURE_SET_TIME, VR::TM, &ss_time);
    ds.put_element(DataElement::new(
        TAG_REFERENCED_FRAME_OF_REFERENCE_SEQ,
        VR::SQ,
        DataSetSequence::new(vec![ref_for_item], Length::UNDEFINED),
    ));
    ds.put_element(DataElement::new(
        TAG_STRUCTURE_SET_ROI_SEQ,
        VR::SQ,
        DataSetSequence::new(ss_roi_items, Length::UNDEFINED),
    ));
    ds.put_element(DataElement::new(
        TAG_ROI_CONTOUR_SEQ,
        VR::SQ,
        DataSetSequence::new(roi_contour_items, Length::UNDEFINED),
    ));
    ds.put_element(DataElement::new(
        TAG_RT_ROI_OBSERVATIONS_SEQ,
        VR::SQ,
        DataSetSequence::new(roi_obs_items, Length::UNDEFINED),
    ));

    let meta = FileMetaTableBuilder::new()
        .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
        .media_storage_sop_class_uid(RTSTRUCT_SOP_CLASS_UID)
        .media_storage_sop_instance_uid(&rt_sop_uid)
        .implementation_class_uid("2.25.8622019001")
        .implementation_version_name("TOMO")
        .build()
        .map_err(|e| format!("failed building RTSTRUCT file meta: {e}"))?;

    let file_obj = ds.with_exact_meta(meta);

    let mut dcm_bytes = Vec::new();
    file_obj
        .write_all(&mut dcm_bytes)
        .map_err(|e| format!("failed encoding RTSTRUCT Part-10 bytes: {e}"))?;

    let summary = RtStructSummary {
        rt_series_instance_uid: rt_series_uid.clone(),
        rt_sop_instance_uid: rt_sop_uid.clone(),
        referenced_study_uid: parent.study_instance_uid.clone(),
        referenced_series_uids: vec![parent.series_instance_uid.clone()],
        referenced_frame_of_reference_uid: Some(for_uid),
        structure_set_label: label,
        structure_set_name: name,
        structure_set_date: ss_date,
        rois: summary_rois,
    };

    Ok(GeneratedRtStruct {
        study_instance_uid: parent.study_instance_uid.clone(),
        series_instance_uid: rt_series_uid,
        sop_instance_uid: rt_sop_uid,
        dcm_bytes,
        summary,
    })
}

/// Projects a 3D patient-space point `[x, y, z]` (mm) onto 2D image `[col, row]` pixel coordinates.
pub fn project_patient_point_to_pixel(
    point_mm: [f64; 3],
    ipp: [f64; 3],
    iop: [f64; 6],
    row_spacing_mm: f64,
    col_spacing_mm: f64,
) -> Option<[f64; 2]> {
    if !row_spacing_mm.is_finite()
        || !col_spacing_mm.is_finite()
        || row_spacing_mm <= 0.0
        || col_spacing_mm <= 0.0
    {
        return None;
    }
    let dx = point_mm[0] - ipp[0];
    let dy = point_mm[1] - ipp[1];
    let dz = point_mm[2] - ipp[2];
    if !dx.is_finite() || !dy.is_finite() || !dz.is_finite() {
        return None;
    }
    let row_dir = [iop[0], iop[1], iop[2]];
    let col_dir = [iop[3], iop[4], iop[5]];
    let col_mm = dx * row_dir[0] + dy * row_dir[1] + dz * row_dir[2];
    let row_mm = dx * col_dir[0] + dy * col_dir[1] + dz * col_dir[2];
    Some([col_mm / col_spacing_mm, row_mm / row_spacing_mm])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample_parent() -> SeriesSummary {
        SeriesSummary {
            study_instance_uid: "1.2.826.0.1.3680043.10.1".to_string(),
            series_instance_uid: "1.2.826.0.1.3680043.10.1.1".to_string(),
            patient_id: "PAT-RT-1".to_string(),
            patient_name: "DOE^ALICE".to_string(),
            accession_number: "ACC-RT-1".to_string(),
            study_date: "20261231".to_string(),
            study_description: "CT CHEST".to_string(),
            modality: "CT".to_string(),
            body_part_examined: "CHEST".to_string(),
            series_number: 1,
            series_description: "Axial CT".to_string(),
            instance_count: 2,
            frame_count: 2,
            rows: 512,
            columns: 512,
            spacing_x_mm: 0.5,
            spacing_y_mm: 0.5,
            spacing_z_mm: 2.5,
            window_center_default: 40.0,
            window_width_default: 400.0,
            is_volumetric: false,
            sr_text: String::new(),
            cohort_tags: Vec::new(),
            thumbnail_url: None,
            score: None,
            study_time: None,
            institution_name: None,
            station_name: None,
            device_serial_number: None,
            manufacturer: None,
            manufacturer_model_name: None,
            scanner_software_version: None,
            protocol_name: None,
            convolution_kernel: None,
            reconstruction_method: None,
            slice_thickness_mm: None,
            ctdi_vol: None,
            referenced_series_uids: Vec::new(),
        }
    }

    fn sample_frames() -> Vec<FrameDescriptor> {
        vec![
            FrameDescriptor {
                sop_instance_uid: "1.2.826.0.1.3680043.10.1.1.1".to_string(),
                sop_class_uid: uids::CT_IMAGE_STORAGE.to_string(),
                instance_number: 1,
                frame_number: 1,
                slice_sort_index: 0,
                rows: 512,
                columns: 512,
                window_center: 40.0,
                window_width: 400.0,
                slice_location: 0.0,
                ipp_z: 0.0,
                transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
            },
            FrameDescriptor {
                sop_instance_uid: "1.2.826.0.1.3680043.10.1.1.2".to_string(),
                sop_class_uid: uids::CT_IMAGE_STORAGE.to_string(),
                instance_number: 2,
                frame_number: 1,
                slice_sort_index: 1,
                rows: 512,
                columns: 512,
                window_center: 40.0,
                window_width: 400.0,
                slice_location: 2.5,
                ipp_z: 2.5,
                transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
            },
        ]
    }

    #[test]
    fn rtstruct_build_and_parse_roundtrip_multi_roi_and_referenced_series() {
        let parent = sample_parent();
        let frames = sample_frames();
        let req = CreateRtStructRequest {
            label: "CHEST_PLAN".to_string(),
            name: Some("Thoracic Contours".to_string()),
            description: None,
            frame_of_reference_uid: Some("1.2.826.0.1.3680043.10.99".to_string()),
            rois: vec![
                CreateRtRoiInput {
                    roi_number: Some(1),
                    roi_name: "PTV_LUNG".to_string(),
                    roi_description: Some("Planning Target Volume".to_string()),
                    roi_interpreted_type: Some("PTV".to_string()),
                    display_color_rgb: Some([255, 0, 128]),
                    contours: vec![CreateRtContourInput {
                        referenced_sop_instance_uid: Some(frames[0].sop_instance_uid.clone()),
                        geometric_type: Some("CLOSED_PLANAR".to_string()),
                        points: vec![
                            [-10.0, -10.0, 0.0],
                            [10.0, -10.0, 0.0],
                            [10.0, 10.0, 0.0],
                            [-10.0, 10.0, 0.0],
                        ],
                    }],
                },
                CreateRtRoiInput {
                    roi_number: None,
                    roi_name: "SPINAL_CORD".to_string(),
                    roi_description: None,
                    roi_interpreted_type: None,
                    display_color_rgb: None,
                    contours: vec![CreateRtContourInput {
                        referenced_sop_instance_uid: Some(frames[1].sop_instance_uid.clone()),
                        geometric_type: Some("POINT".to_string()),
                        points: vec![[0.0, 25.0, 2.5]],
                    }],
                },
            ],
            deidentify: None,
        };

        let gen = build_rtstruct_part10(&parent, &frames, None, &req).expect("build RTSTRUCT");
        assert_eq!(&gen.dcm_bytes[128..132], b"DICM");

        let obj = dicom_object::from_reader(Cursor::new(&gen.dcm_bytes)).expect("read Part-10");
        assert_eq!(
            obj.meta().media_storage_sop_class_uid().trim(),
            RTSTRUCT_SOP_CLASS_UID
        );
        let parsed = parse_rtstruct_from_dicom_object(
            &obj,
            &parent.study_instance_uid,
            &gen.series_instance_uid,
            &gen.sop_instance_uid,
            "RTSTRUCT: CHEST_PLAN",
        )
        .expect("parse RTSTRUCT");

        assert_eq!(parsed.structure_set_label, "CHEST_PLAN");
        assert_eq!(parsed.referenced_series_uids, vec![parent.series_instance_uid]);
        assert_eq!(
            parsed.referenced_frame_of_reference_uid.as_deref(),
            Some("1.2.826.0.1.3680043.10.99")
        );
        assert_eq!(parsed.rois.len(), 2);
        assert_eq!(parsed.rois[0].roi_name, "PTV_LUNG");
        assert_eq!(parsed.rois[0].roi_interpreted_type, "PTV");
        assert_eq!(parsed.rois[0].display_color_rgb, [255, 0, 128]);
        assert_eq!(parsed.rois[0].point_count, 4);
        assert_eq!(parsed.rois[1].roi_number, 2);
        assert_eq!(parsed.rois[1].roi_name, "SPINAL_CORD");
        assert_eq!(parsed.rois[1].roi_interpreted_type, "ORGAN");
        assert_eq!(parsed.rois[1].contours[0].z_mm, Some(2.5));
    }

    #[test]
    fn rtstruct_validation_rejects_empty_label_empty_rois_and_bad_geometry() {
        let parent = sample_parent();
        let frames = sample_frames();

        assert!(build_rtstruct_part10(
            &parent,
            &frames,
            None,
            &CreateRtStructRequest {
                label: "   ".to_string(),
                rois: vec![CreateRtRoiInput {
                    roi_number: None,
                    roi_name: "LUNG".to_string(),
                    roi_description: None,
                    roi_interpreted_type: None,
                    display_color_rgb: None,
                    contours: vec![],
                }],
                ..Default::default()
            }
        )
        .is_err());

        assert!(build_rtstruct_part10(
            &parent,
            &frames,
            None,
            &CreateRtStructRequest {
                label: "PLAN".to_string(),
                rois: vec![],
                ..Default::default()
            }
        )
        .is_err());

        assert!(build_rtstruct_part10(
            &parent,
            &frames,
            None,
            &CreateRtStructRequest {
                label: "PLAN".to_string(),
                rois: vec![CreateRtRoiInput {
                    roi_number: None,
                    roi_name: "PTV".to_string(),
                    roi_description: None,
                    roi_interpreted_type: None,
                    display_color_rgb: None,
                    contours: vec![CreateRtContourInput {
                        referenced_sop_instance_uid: None,
                        geometric_type: Some("CLOSED_PLANAR".to_string()),
                        points: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]], // only 2 points
                    }],
                }],
                ..Default::default()
            }
        )
        .is_err());
    }

    #[test]
    fn project_patient_point_to_pixel_maps_axial_and_oblique_planes() {
        let ipp = [-100.0, -100.0, 10.0];
        let axial = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let px = project_patient_point_to_pixel([-90.0, -80.0, 10.0], ipp, axial, 2.0, 0.5)
            .expect("axial projection");
        assert!((px[0] - 20.0).abs() < 1e-6);
        assert!((px[1] - 10.0).abs() < 1e-6);

        // 90° rotated in XY plane
        let oblique = [0.0, 1.0, 0.0, -1.0, 0.0, 0.0];
        let px_rot = project_patient_point_to_pixel([-90.0, -80.0, 10.0], ipp, oblique, 1.0, 1.0)
            .expect("oblique projection");
        assert!((px_rot[0] - 20.0).abs() < 1e-6);
        assert!((px_rot[1] - (-10.0)).abs() < 1e-6);

        assert!(project_patient_point_to_pixel([0.0, 0.0, 0.0], ipp, axial, 0.0, 1.0).is_none());
    }
}
