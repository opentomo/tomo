use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::store::SeriesSummary;

pub const GSPS_SOP_CLASS_UID: &str = "1.2.840.10008.5.1.4.1.1.11.1";

static GSPS_UID_SEQ: AtomicU64 = AtomicU64::new(1);

const TAG_GRAPHIC_ANNOTATION_SEQUENCE: Tag = Tag(0x0070, 0x0001);
const TAG_GRAPHIC_LAYER: Tag = Tag(0x0070, 0x0002);
const TAG_BOUNDING_BOX_ANNOTATION_UNITS: Tag = Tag(0x0070, 0x0003);
const TAG_ANCHOR_POINT_ANNOTATION_UNITS: Tag = Tag(0x0070, 0x0004);
const TAG_UNFORMATTED_TEXT_VALUE: Tag = Tag(0x0070, 0x0006);
const TAG_TEXT_OBJECT_SEQUENCE: Tag = Tag(0x0070, 0x0008);
const TAG_BOUNDING_BOX_TOP_LEFT: Tag = Tag(0x0070, 0x0010);
const TAG_BOUNDING_BOX_BOTTOM_RIGHT: Tag = Tag(0x0070, 0x0011);
const TAG_BOUNDING_BOX_TEXT_HORIZ_JUSTIFICATION: Tag = Tag(0x0070, 0x0012);
const TAG_ANCHOR_POINT: Tag = Tag(0x0070, 0x0014);
const TAG_ANCHOR_POINT_VISIBILITY: Tag = Tag(0x0070, 0x0015);
const TAG_IMAGE_HORIZONTAL_FLIP: Tag = Tag(0x0070, 0x0041);
const TAG_IMAGE_ROTATION: Tag = Tag(0x0070, 0x0042);
const TAG_DISPLAYED_AREA_TOP_LEFT: Tag = Tag(0x0070, 0x0052);
const TAG_DISPLAYED_AREA_BOTTOM_RIGHT: Tag = Tag(0x0070, 0x0053);
const TAG_DISPLAYED_AREA_SELECTION_SEQUENCE: Tag = Tag(0x0070, 0x005A);
const TAG_GRAPHIC_LAYER_SEQUENCE: Tag = Tag(0x0070, 0x0060);
const TAG_GRAPHIC_LAYER_ORDER: Tag = Tag(0x0070, 0x0062);
const TAG_CONTENT_LABEL: Tag = Tag(0x0070, 0x0080);
const TAG_CONTENT_DESCRIPTION: Tag = Tag(0x0070, 0x0081);
const TAG_PRESENTATION_CREATION_DATE: Tag = Tag(0x0070, 0x0082);
const TAG_PRESENTATION_CREATION_TIME: Tag = Tag(0x0070, 0x0083);
const TAG_CONTENT_CREATORS_NAME: Tag = Tag(0x0070, 0x0084);
const TAG_PRESENTATION_SIZE_MODE: Tag = Tag(0x0070, 0x0100);
const TAG_PRESENTATION_PIXEL_ASPECT_RATIO: Tag = Tag(0x0070, 0x0102);
const TAG_SOFTCOPY_VOI_LUT_SEQUENCE: Tag = Tag(0x0028, 0x3110);
const TAG_PRESENTATION_LUT_SHAPE: Tag = Tag(0x2050, 0x0020);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GspsTextAnnotation {
    pub text: String,
    pub anchor_x: Option<f64>,
    pub anchor_y: Option<f64>,
    pub bounding_box_tl: Option<[f64; 2]>,
    pub bounding_box_br: Option<[f64; 2]>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateGspsRequest {
    pub label: String,
    pub description: Option<String>,
    pub creator_name: Option<String>,
    pub window_center: Option<f64>,
    pub window_width: Option<f64>,
    #[serde(default)]
    pub invert: bool,
    #[serde(default)]
    pub rotation_deg: i32,
    #[serde(default)]
    pub horizontal_flip: bool,
    #[serde(default)]
    pub referenced_sop_instance_uids: Vec<String>,
    #[serde(default)]
    pub text_annotations: Vec<GspsTextAnnotation>,
    #[serde(default)]
    pub deidentify: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GspsSummary {
    pub pr_series_instance_uid: String,
    pub pr_sop_instance_uid: String,
    pub referenced_study_uid: String,
    pub referenced_series_uid: Option<String>,
    pub referenced_sop_instance_uids: Vec<String>,
    pub label: String,
    pub description: String,
    pub creator_name: String,
    pub creation_date: String,
    pub window_center: Option<f64>,
    pub window_width: Option<f64>,
    pub invert: bool,
    pub rotation_deg: i32,
    pub horizontal_flip: bool,
    pub text_annotations: Vec<GspsTextAnnotation>,
}

#[derive(Debug, Clone)]
pub struct GeneratedGsps {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub dcm_bytes: Vec<u8>,
    pub summary: GspsSummary,
}

fn new_gsps_uid(kind: &str, seed: &str) -> String {
    let seq = GSPS_UID_SEQ.fetch_add(1, Ordering::Relaxed);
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

fn put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: &str) {
    obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
}

fn put_f32_pair(obj: &mut InMemDicomObject, tag: Tag, pair: [f64; 2]) {
    obj.put_element(DataElement::new(
        tag,
        VR::FL,
        PrimitiveValue::F32(vec![pair[0] as f32, pair[1] as f32].into()),
    ));
}

fn utc_date_time_compact() -> (String, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant civil-from-days conversion (proleptic Gregorian).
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

fn sanitize_cs_label(raw: &str) -> Result<String, String> {
    let normalized: String = raw
        .trim()
        .chars()
        .map(|ch| {
            let up = ch.to_ascii_uppercase();
            if up.is_ascii_uppercase() || up.is_ascii_digit() || up == '_' || up == ' ' {
                up
            } else {
                '_'
            }
        })
        .collect();
    let collapsed = normalized.trim().chars().take(16).collect::<String>();
    let clean = collapsed.trim().to_string();
    if clean.is_empty() {
        return Err("GSPS label must contain at least one ASCII alphanumeric character".to_string());
    }
    Ok(clean)
}

fn sop_class_uid_for_modality(modality: &str) -> &'static str {
    match modality.trim().to_ascii_uppercase().as_str() {
        "MR" => uids::MR_IMAGE_STORAGE,
        "SC" => uids::SECONDARY_CAPTURE_IMAGE_STORAGE,
        _ => uids::CT_IMAGE_STORAGE,
    }
}

fn validate_unit_coord(val: f64, label: &str) -> Result<f64, String> {
    if !val.is_finite() || !(0.0..=1.0).contains(&val) {
        return Err(format!(
            "GSPS display coordinate {label} must be finite and within [0.0, 1.0], got {val}"
        ));
    }
    Ok(val)
}

fn sanitize_annotations(raw: &[GspsTextAnnotation]) -> Result<Vec<GspsTextAnnotation>, String> {
    if raw.len() > 64 {
        return Err("too many GSPS text annotations (max 64)".to_string());
    }
    let mut out = Vec::with_capacity(raw.len());
    for (idx, ann) in raw.iter().enumerate() {
        let text = ann.text.trim();
        if text.is_empty() {
            return Err(format!("text_annotations[{idx}].text must not be empty"));
        }
        if text.chars().count() > 256 {
            return Err(format!(
                "text_annotations[{idx}].text exceeds 256 characters"
            ));
        }
        let anchor_x = ann
            .anchor_x
            .map(|v| validate_unit_coord(v, "anchor_x"))
            .transpose()?;
        let anchor_y = ann
            .anchor_y
            .map(|v| validate_unit_coord(v, "anchor_y"))
            .transpose()?;
        let bounding_box_tl = ann
            .bounding_box_tl
            .map(|[x, y]| -> Result<[f64; 2], String> {
                Ok([
                    validate_unit_coord(x, "bounding_box_tl[0]")?,
                    validate_unit_coord(y, "bounding_box_tl[1]")?,
                ])
            })
            .transpose()?;
        let bounding_box_br = ann
            .bounding_box_br
            .map(|[x, y]| -> Result<[f64; 2], String> {
                Ok([
                    validate_unit_coord(x, "bounding_box_br[0]")?,
                    validate_unit_coord(y, "bounding_box_br[1]")?,
                ])
            })
            .transpose()?;
        out.push(GspsTextAnnotation {
            text: text.to_string(),
            anchor_x,
            anchor_y,
            bounding_box_tl,
            bounding_box_br,
        });
    }
    Ok(out)
}

/// Builds a DICOM PS3.3 Grayscale Softcopy Presentation State (`PR`) Part-10 object.
pub fn build_gsps_part10(
    parent: &SeriesSummary,
    referenced_sops: &[String],
    req: &CreateGspsRequest,
) -> Result<GeneratedGsps, String> {
    let clean_label = sanitize_cs_label(&req.label)?;
    if !matches!(req.rotation_deg, 0 | 90 | 180 | 270) {
        return Err(format!(
            "invalid rotation_deg {}: expected 0, 90, 180, or 270",
            req.rotation_deg
        ));
    }

    let (window_center, window_width) = match (req.window_center, req.window_width) {
        (None, None) => (None, None),
        (Some(wc), Some(ww)) if wc.is_finite() && ww.is_finite() && ww > 0.0 => {
            (Some(wc), Some(ww))
        }
        (Some(_), Some(_)) => {
            return Err("window_center and window_width must be finite with window_width > 0".to_string());
        }
        _ => {
            return Err("window_center and window_width must either both be provided or both omitted".to_string());
        }
    };

    let annotations = sanitize_annotations(&req.text_annotations)?;

    let mut clean_sops = Vec::new();
    let mut seen_sops = BTreeSet::new();
    for sop in referenced_sops
        .iter()
        .chain(req.referenced_sop_instance_uids.iter())
    {
        let trimmed = sop.trim();
        if !trimmed.is_empty() && seen_sops.insert(trimmed.to_string()) {
            clean_sops.push(trimmed.to_string());
        }
    }

    let description = req
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("GSPS: {clean_label}"));
    let creator_name = req
        .creator_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Tomo^Viewer")
        .to_string();

    let (creation_date, creation_time) = utc_date_time_compact();
    let pr_series_uid = new_gsps_uid("pr-series", &parent.series_instance_uid);
    let pr_sop_uid = new_gsps_uid("pr-sop", &pr_series_uid);

    let mut pr = InMemDicomObject::new_empty();
    put_str(&mut pr, tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192");
    put_str(&mut pr, tags::PATIENT_ID, VR::LO, &parent.patient_id);
    put_str(&mut pr, tags::PATIENT_NAME, VR::PN, &parent.patient_name);
    put_str(&mut pr, tags::PATIENT_BIRTH_DATE, VR::DA, "");
    put_str(&mut pr, tags::PATIENT_SEX, VR::CS, "");
    put_str(
        &mut pr,
        tags::ACCESSION_NUMBER,
        VR::SH,
        &parent.accession_number,
    );
    put_str(&mut pr, tags::STUDY_DATE, VR::DA, &parent.study_date);
    put_str(
        &mut pr,
        tags::STUDY_TIME,
        VR::TM,
        parent.study_time.as_deref().unwrap_or(""),
    );
    put_str(&mut pr, tags::REFERRING_PHYSICIAN_NAME, VR::PN, "");
    put_str(&mut pr, tags::STUDY_ID, VR::SH, "");
    put_str(&mut pr, tags::MANUFACTURER, VR::LO, "Tomo");
    put_str(
        &mut pr,
        tags::STUDY_DESCRIPTION,
        VR::LO,
        &parent.study_description,
    );
    put_str(
        &mut pr,
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        &parent.study_instance_uid,
    );
    put_str(&mut pr, tags::SERIES_INSTANCE_UID, VR::UI, &pr_series_uid);
    put_str(&mut pr, tags::SOP_CLASS_UID, VR::UI, GSPS_SOP_CLASS_UID);
    put_str(&mut pr, tags::SOP_INSTANCE_UID, VR::UI, &pr_sop_uid);
    put_str(&mut pr, tags::MODALITY, VR::CS, "PR");
    if !parent.body_part_examined.trim().is_empty() {
        put_str(
            &mut pr,
            tags::BODY_PART_EXAMINED,
            VR::CS,
            &parent.body_part_examined,
        );
    }
    put_str(&mut pr, tags::SERIES_NUMBER, VR::IS, "900");
    put_str(&mut pr, tags::SERIES_DESCRIPTION, VR::LO, &description);
    put_str(&mut pr, tags::INSTANCE_NUMBER, VR::IS, "1");

    put_str(&mut pr, TAG_CONTENT_LABEL, VR::CS, &clean_label);
    put_str(&mut pr, TAG_CONTENT_DESCRIPTION, VR::LO, &description);
    put_str(
        &mut pr,
        TAG_PRESENTATION_CREATION_DATE,
        VR::DA,
        &creation_date,
    );
    put_str(
        &mut pr,
        TAG_PRESENTATION_CREATION_TIME,
        VR::TM,
        &creation_time,
    );
    put_str(&mut pr, TAG_CONTENT_CREATORS_NAME, VR::PN, &creator_name);

    let ref_sop_class = sop_class_uid_for_modality(&parent.modality);
    let mut ref_series_item = InMemDicomObject::new_empty();
    put_str(
        &mut ref_series_item,
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        &parent.series_instance_uid,
    );
    if !clean_sops.is_empty() {
        let img_items: Vec<InMemDicomObject> = clean_sops
            .iter()
            .map(|sop| {
                let mut item = InMemDicomObject::new_empty();
                put_str(
                    &mut item,
                    tags::REFERENCED_SOP_CLASS_UID,
                    VR::UI,
                    ref_sop_class,
                );
                put_str(&mut item, tags::REFERENCED_SOP_INSTANCE_UID, VR::UI, sop);
                item
            })
            .collect();
        ref_series_item.put_element(DataElement::new(
            tags::REFERENCED_IMAGE_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(img_items, Length::UNDEFINED),
        ));
    }
    pr.put_element(DataElement::new(
        tags::REFERENCED_SERIES_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![ref_series_item], Length::UNDEFINED),
    ));

    if let (Some(wc), Some(ww)) = (window_center, window_width) {
        let mut voi_item = InMemDicomObject::new_empty();
        put_str(&mut voi_item, tags::WINDOW_CENTER, VR::DS, &format!("{wc:.2}"));
        put_str(&mut voi_item, tags::WINDOW_WIDTH, VR::DS, &format!("{ww:.2}"));
        pr.put_element(DataElement::new(
            TAG_SOFTCOPY_VOI_LUT_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![voi_item], Length::UNDEFINED),
        ));
    }

    put_str(
        &mut pr,
        TAG_PRESENTATION_LUT_SHAPE,
        VR::CS,
        if req.invert { "INVERSE" } else { "IDENTITY" },
    );
    put_str(
        &mut pr,
        TAG_IMAGE_HORIZONTAL_FLIP,
        VR::CS,
        if req.horizontal_flip { "Y" } else { "N" },
    );
    pr.put_element(DataElement::new(
        TAG_IMAGE_ROTATION,
        VR::US,
        PrimitiveValue::from(req.rotation_deg as u16),
    ));

    let mut displayed_area_item = InMemDicomObject::new_empty();
    displayed_area_item.put_element(DataElement::new(
        TAG_DISPLAYED_AREA_TOP_LEFT,
        VR::SL,
        PrimitiveValue::I32(vec![1, 1].into()),
    ));
    displayed_area_item.put_element(DataElement::new(
        TAG_DISPLAYED_AREA_BOTTOM_RIGHT,
        VR::SL,
        PrimitiveValue::I32(vec![parent.columns.max(1), parent.rows.max(1)].into()),
    ));
    put_str(
        &mut displayed_area_item,
        TAG_PRESENTATION_SIZE_MODE,
        VR::CS,
        "SCALE TO FIT",
    );
    put_str(
        &mut displayed_area_item,
        TAG_PRESENTATION_PIXEL_ASPECT_RATIO,
        VR::IS,
        "1\\1",
    );
    pr.put_element(DataElement::new(
        TAG_DISPLAYED_AREA_SELECTION_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![displayed_area_item], Length::UNDEFINED),
    ));

    if !annotations.is_empty() {
        let text_items: Vec<InMemDicomObject> = annotations
            .iter()
            .map(|ann| {
                let mut t = InMemDicomObject::new_empty();
                put_str(&mut t, TAG_UNFORMATTED_TEXT_VALUE, VR::ST, &ann.text);
                if ann.bounding_box_tl.is_some() || ann.bounding_box_br.is_some() {
                    put_str(&mut t, TAG_BOUNDING_BOX_ANNOTATION_UNITS, VR::CS, "DISPLAY");
                    put_str(
                        &mut t,
                        TAG_BOUNDING_BOX_TEXT_HORIZ_JUSTIFICATION,
                        VR::CS,
                        "LEFT",
                    );
                }
                if let Some(tl) = ann.bounding_box_tl {
                    put_f32_pair(&mut t, TAG_BOUNDING_BOX_TOP_LEFT, tl);
                }
                if let Some(br) = ann.bounding_box_br {
                    put_f32_pair(&mut t, TAG_BOUNDING_BOX_BOTTOM_RIGHT, br);
                }
                if let (Some(ax), Some(ay)) = (ann.anchor_x, ann.anchor_y) {
                    put_str(&mut t, TAG_ANCHOR_POINT_ANNOTATION_UNITS, VR::CS, "DISPLAY");
                    put_f32_pair(&mut t, TAG_ANCHOR_POINT, [ax, ay]);
                    put_str(&mut t, TAG_ANCHOR_POINT_VISIBILITY, VR::CS, "Y");
                }
                t
            })
            .collect();
        let mut graphic_layer = InMemDicomObject::new_empty();
        put_str(&mut graphic_layer, TAG_GRAPHIC_LAYER, VR::CS, "ANNOTATIONS");
        graphic_layer.put_element(DataElement::new(
            TAG_TEXT_OBJECT_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(text_items, Length::UNDEFINED),
        ));
        pr.put_element(DataElement::new(
            TAG_GRAPHIC_ANNOTATION_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![graphic_layer], Length::UNDEFINED),
        ));

        let mut layer_def = InMemDicomObject::new_empty();
        put_str(&mut layer_def, TAG_GRAPHIC_LAYER, VR::CS, "ANNOTATIONS");
        put_str(&mut layer_def, TAG_GRAPHIC_LAYER_ORDER, VR::IS, "1");
        pr.put_element(DataElement::new(
            TAG_GRAPHIC_LAYER_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![layer_def], Length::UNDEFINED),
        ));
    }

    let file_obj = pr
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(GSPS_SOP_CLASS_UID)
                .media_storage_sop_instance_uid(&pr_sop_uid),
        )
        .map_err(|e| format!("failed assembling GSPS file meta: {e}"))?;

    let mut dcm_bytes = Vec::new();
    file_obj
        .write_all(&mut dcm_bytes)
        .map_err(|e| format!("failed serializing GSPS Part-10 bytes: {e}"))?;

    let summary = GspsSummary {
        pr_series_instance_uid: pr_series_uid.clone(),
        pr_sop_instance_uid: pr_sop_uid.clone(),
        referenced_study_uid: parent.study_instance_uid.clone(),
        referenced_series_uid: Some(parent.series_instance_uid.clone()),
        referenced_sop_instance_uids: clean_sops,
        label: clean_label,
        description,
        creator_name,
        creation_date,
        window_center: window_center.map(|wc| (wc * 100.0).round() / 100.0),
        window_width: window_width.map(|ww| (ww * 100.0).round() / 100.0),
        invert: req.invert,
        rotation_deg: req.rotation_deg,
        horizontal_flip: req.horizontal_flip,
        text_annotations: annotations,
    };

    Ok(GeneratedGsps {
        study_instance_uid: parent.study_instance_uid.clone(),
        series_instance_uid: pr_series_uid,
        sop_instance_uid: pr_sop_uid,
        dcm_bytes,
        summary,
    })
}

fn json_values<'a>(obj: &'a Map<String, Value>, tag: &str) -> Option<&'a [Value]> {
    obj.get(tag)?.get("Value")?.as_array().map(Vec::as_slice)
}

fn json_str(obj: &Map<String, Value>, tag: &str) -> Option<String> {
    let first = json_values(obj, tag)?.first()?;
    if let Some(s) = first.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Some(pn) = first.as_object() {
        if let Some(alpha) = pn.get("Alphabetic").and_then(Value::as_str) {
            let t = alpha.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    if let Some(i) = first.as_i64() {
        return Some(i.to_string());
    }
    first.as_f64().map(|f| f.to_string())
}

fn json_f64_list(obj: &Map<String, Value>, tag: &str) -> Option<Vec<f64>> {
    let vals = json_values(obj, tag)?;
    let parsed: Vec<f64> = vals
        .iter()
        .filter_map(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        })
        .collect();
    if parsed.is_empty() {
        None
    } else {
        Some(parsed)
    }
}

fn json_i64(obj: &Map<String, Value>, tag: &str) -> Option<i64> {
    let first = json_values(obj, tag)?.first()?;
    first
        .as_i64()
        .or_else(|| first.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn json_first_seq<'a>(obj: &'a Map<String, Value>, tag: &str) -> Option<&'a Map<String, Value>> {
    json_values(obj, tag)?.first()?.as_object()
}

/// Parses a `GspsSummary` from a PS3.18 DICOM JSON header object.
pub fn parse_gsps_from_dicom_json(
    pr_series_uid: &str,
    pr_sop_uid: &str,
    study_uid: &str,
    series_desc: &str,
    doc: &Value,
) -> Option<GspsSummary> {
    let root = doc.as_object()?;
    let ref_series_item = json_first_seq(root, "00081115");
    let referenced_series_uid =
        ref_series_item.and_then(|item| json_str(item, "0020000E"));

    let mut referenced_sop_instance_uids = Vec::new();
    if let Some(items) = ref_series_item.and_then(|item| json_values(item, "00081140")) {
        for val in items {
            if let Some(obj) = val.as_object() {
                if let Some(uid) = json_str(obj, "00081155") {
                    referenced_sop_instance_uids.push(uid);
                }
            }
        }
    }

    let voi_item = json_first_seq(root, "00283110");
    let window_center = voi_item
        .and_then(|v| json_f64_list(v, "00281050"))
        .and_then(|v| v.first().copied())
        .or_else(|| {
            json_f64_list(root, "00281050").and_then(|v| v.first().copied())
        });
    let window_width = voi_item
        .and_then(|v| json_f64_list(v, "00281051"))
        .and_then(|v| v.first().copied())
        .or_else(|| {
            json_f64_list(root, "00281051").and_then(|v| v.first().copied())
        });

    let lut_shape = json_str(root, "20500020").unwrap_or_else(|| "IDENTITY".to_string());
    let invert = lut_shape.eq_ignore_ascii_case("INVERSE");

    let horizontal_flip = json_str(root, "00700041")
        .is_some_and(|v| v.eq_ignore_ascii_case("Y"));

    let rotation_deg = json_i64(root, "00700042")
        .map(|r| match r {
            90 | 180 | 270 => r as i32,
            _ => 0,
        })
        .unwrap_or(0);

    let mut text_annotations = Vec::new();
    if let Some(layers) = json_values(root, "00700001") {
        for layer_val in layers {
            let Some(layer_obj) = layer_val.as_object() else {
                continue;
            };
            let Some(texts) = json_values(layer_obj, "00700008") else {
                continue;
            };
            for txt_val in texts {
                let Some(txt_obj) = txt_val.as_object() else {
                    continue;
                };
                let Some(text) = json_str(txt_obj, "00700006") else {
                    continue;
                };
                let anchor = json_f64_list(txt_obj, "00700014");
                let tl = json_f64_list(txt_obj, "00700010").and_then(|v| {
                    if v.len() >= 2 {
                        Some([v[0], v[1]])
                    } else {
                        None
                    }
                });
                let br = json_f64_list(txt_obj, "00700011").and_then(|v| {
                    if v.len() >= 2 {
                        Some([v[0], v[1]])
                    } else {
                        None
                    }
                });
                text_annotations.push(GspsTextAnnotation {
                    text,
                    anchor_x: anchor.as_ref().and_then(|v| v.first().copied()),
                    anchor_y: anchor.as_ref().and_then(|v| v.get(1).copied()),
                    bounding_box_tl: tl,
                    bounding_box_br: br,
                });
            }
        }
    }

    let label = json_str(root, "00700080").unwrap_or_else(|| "GSPS".to_string());
    let description = json_str(root, "00700081").unwrap_or_else(|| series_desc.to_string());
    let creator_name = json_str(root, "00700084").unwrap_or_else(|| "Tomo^Viewer".to_string());
    let creation_date = json_str(root, "00700082").unwrap_or_default();

    Some(GspsSummary {
        pr_series_instance_uid: json_str(root, "0020000E")
            .unwrap_or_else(|| pr_series_uid.to_string()),
        pr_sop_instance_uid: json_str(root, "00080018")
            .unwrap_or_else(|| pr_sop_uid.to_string()),
        referenced_study_uid: json_str(root, "0020000D")
            .unwrap_or_else(|| study_uid.to_string()),
        referenced_series_uid,
        referenced_sop_instance_uids,
        label,
        description,
        creator_name,
        creation_date,
        window_center,
        window_width,
        invert,
        rotation_deg,
        horizontal_flip,
        text_annotations,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_series() -> SeriesSummary {
        SeriesSummary {
            study_instance_uid: "1.2.826.0.1.3680043.10.5432.500".to_string(),
            series_instance_uid: "1.2.826.0.1.3680043.10.5432.500.1".to_string(),
            patient_id: "PAT-GSPS".to_string(),
            patient_name: "Curie^Marie".to_string(),
            accession_number: "ACC-500".to_string(),
            study_date: "20261212".to_string(),
            study_description: "CT Chest".to_string(),
            modality: "CT".to_string(),
            body_part_examined: "CHEST".to_string(),
            series_number: 1,
            series_description: "Axial Lung".to_string(),
            instance_count: 2,
            frame_count: 2,
            rows: 64,
            columns: 64,
            spacing_x_mm: 1.0,
            spacing_y_mm: 1.0,
            spacing_z_mm: 2.5,
            window_center_default: -600.0,
            window_width_default: 1500.0,
            is_volumetric: false,
            sr_text: String::new(),
            cohort_tags: vec![],
            thumbnail_url: None,
            score: None,
            ..Default::default()
        }
    }

    #[test]
    fn gsps_part10_round_trips_through_dicom_json() {
        let parent = sample_series();
        let ref_sops = vec![
            "1.2.826.0.1.3680043.10.5432.500.1.1".to_string(),
            "1.2.826.0.1.3680043.10.5432.500.1.2".to_string(),
        ];
        let req = CreateGspsRequest {
            label: "lung-nodule-1".to_string(),
            description: Some("Right upper lobe preset".to_string()),
            creator_name: Some("Reader^Alice".to_string()),
            window_center: Some(-550.0),
            window_width: Some(1450.0),
            invert: true,
            rotation_deg: 90,
            horizontal_flip: true,
            referenced_sop_instance_uids: Vec::new(),
            text_annotations: vec![GspsTextAnnotation {
                text: "RUL 8mm nodule".to_string(),
                anchor_x: Some(0.35),
                anchor_y: Some(0.42),
                bounding_box_tl: Some([0.25, 0.3]),
                bounding_box_br: Some([0.55, 0.5]),
            }],
            deidentify: None,
        };

        let gen = build_gsps_part10(&parent, &ref_sops, &req).unwrap();
        assert_eq!(gen.summary.label, "LUNG_NODULE_1");
        assert!(gen.dcm_bytes.len() > 132);

        let parsed_obj = dicom_object::from_reader(gen.dcm_bytes.as_slice()).unwrap();
        let json_val = dicom_json::to_value(&*parsed_obj).unwrap();
        let reparsed = parse_gsps_from_dicom_json(
            &gen.series_instance_uid,
            &gen.sop_instance_uid,
            &gen.study_instance_uid,
            "Right upper lobe preset",
            &json_val,
        )
        .expect("re-parsed GSPS summary");

        assert_eq!(reparsed.label, "LUNG_NODULE_1");
        assert_eq!(reparsed.description, "Right upper lobe preset");
        assert_eq!(reparsed.creator_name, "Reader^Alice");
        assert_eq!(reparsed.window_center, Some(-550.0));
        assert_eq!(reparsed.window_width, Some(1450.0));
        assert!(reparsed.invert);
        assert_eq!(reparsed.rotation_deg, 90);
        assert!(reparsed.horizontal_flip);
        assert_eq!(reparsed.referenced_sop_instance_uids, ref_sops);
        assert_eq!(reparsed.text_annotations.len(), 1);
        assert_eq!(reparsed.text_annotations[0].text, "RUL 8mm nodule");
        let ax = reparsed.text_annotations[0].anchor_x.unwrap();
        let ay = reparsed.text_annotations[0].anchor_y.unwrap();
        assert!((ax - 0.35).abs() < 1e-4);
        assert!((ay - 0.42).abs() < 1e-4);
    }

    #[test]
    fn gsps_rejects_invalid_rotation_and_window() {
        let parent = sample_series();
        let bad_rot = CreateGspsRequest {
            label: "TEST".to_string(),
            rotation_deg: 45,
            ..Default::default()
        };
        assert!(build_gsps_part10(&parent, &[], &bad_rot).is_err());

        let half_window = CreateGspsRequest {
            label: "TEST".to_string(),
            window_center: Some(40.0),
            window_width: None,
            ..Default::default()
        };
        assert!(build_gsps_part10(&parent, &[], &half_window).is_err());
    }
}
