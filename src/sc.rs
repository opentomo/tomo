use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::render::{
    parse_viewport_param, parse_window_param, render_frame_rgb8, RenderFrameInput, RenderOptions,
};
use crate::store::SeriesSummary;

pub const SECONDARY_CAPTURE_SOP_CLASS_UID: &str = "1.2.840.10008.5.1.4.1.1.7";

static SC_UID_SEQ: AtomicU64 = AtomicU64::new(1);

const TAG_CONVERSION_TYPE: Tag = Tag(0x0008, 0x0064);
const TAG_BURNED_IN_ANNOTATION: Tag = Tag(0x0028, 0x0301);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScBoundingBox {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    #[serde(default)]
    pub color_rgb: Option<[u8; 3]>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub thickness: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateSecondaryCaptureRequest {
    #[serde(default)]
    pub sop_instance_uid: Option<String>,
    #[serde(default)]
    pub frame_index: Option<usize>,
    #[serde(default)]
    pub series_description: Option<String>,
    #[serde(default)]
    pub series_number: Option<i32>,
    #[serde(default)]
    pub window: Option<String>,
    #[serde(default)]
    pub viewport: Option<String>,
    #[serde(default)]
    pub banner_text: Option<String>,
    #[serde(default)]
    pub boxes: Vec<ScBoundingBox>,
    #[serde(default)]
    pub seed: Option<String>,
    #[serde(default)]
    pub deidentify: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct GeneratedSecondaryCapture {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub referenced_series_uid: String,
    pub rows: i32,
    pub columns: i32,
    pub dcm_bytes: Vec<u8>,
}

fn generate_sc_uid(kind: &str, study_uid: &str, series_uid: &str, seed: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"sc:");
    hasher.update(kind.as_bytes());
    hasher.update(b":");
    hasher.update(study_uid.as_bytes());
    hasher.update(b":");
    hasher.update(series_uid.as_bytes());
    hasher.update(b":");
    if let Some(s) = seed {
        hasher.update(s.as_bytes());
    } else {
        let seq = SC_UID_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        hasher.update(nanos.to_le_bytes());
        hasher.update(seq.to_le_bytes());
    }
    let digest = hasher.finalize();
    let mut raw16 = [0u8; 16];
    raw16.copy_from_slice(&digest[..16]);
    format!("2.25.{}", u128::from_be_bytes(raw16))
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        ' ' => [0b00000; 7],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        ',' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00100, 0b00100, 0b01000],
        ':' => [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '_' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
        '+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        '%' => [0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011],
        '(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        ')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        '=' => [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000],
        _ => [0b11111, 0b10001, 0b10101, 0b10101, 0b10101, 0b10001, 0b11111],
    }
}

#[inline]
fn set_rgb_pixel(rgb: &mut [u8], w: i32, h: i32, x: i32, y: i32, color: [u8; 3]) {
    if x < 0 || y < 0 || x >= w || y >= h {
        return;
    }
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 3;
    if idx + 2 < rgb.len() {
        rgb[idx] = color[0];
        rgb[idx + 1] = color[1];
        rgb[idx + 2] = color[2];
    }
}

fn draw_rect_filled(
    rgb: &mut [u8],
    img_w: i32,
    img_h: i32,
    rect: [i32; 4],
    color: [u8; 3],
) {
    let [x, y, rw, rh] = rect;
    if rw <= 0 || rh <= 0 {
        return;
    }
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x.saturating_add(rw)).min(img_w);
    let y1 = (y.saturating_add(rh)).min(img_h);
    for py in y0..y1 {
        for px in x0..x1 {
            set_rgb_pixel(rgb, img_w, img_h, px, py, color);
        }
    }
}

fn draw_text_5x7(
    rgb: &mut [u8],
    img_w: i32,
    img_h: i32,
    start_x: i32,
    start_y: i32,
    text: &str,
    fg: [u8; 3],
) {
    let mut cx = start_x;
    for ch in text.chars() {
        if cx >= img_w {
            break;
        }
        let rows = glyph_5x7(ch);
        for (ry, row_bits) in rows.iter().enumerate() {
            for col in 0..5i32 {
                if (row_bits & (1 << (4 - col))) != 0 {
                    set_rgb_pixel(rgb, img_w, img_h, cx + col, start_y + ry as i32, fg);
                }
            }
        }
        cx = cx.saturating_add(6);
    }
}

fn draw_bounding_box(rgb: &mut [u8], img_w: i32, img_h: i32, bbox: &ScBoundingBox) {
    if bbox.width <= 0 || bbox.height <= 0 {
        return;
    }
    let color = bbox.color_rgb.unwrap_or([255, 64, 64]);
    let t = bbox.thickness.unwrap_or(2).clamp(1, 16) as i32;
    let x = bbox.x;
    let y = bbox.y;
    let w = bbox.width;
    let h = bbox.height;

    draw_rect_filled(rgb, img_w, img_h, [x, y, w, t], color);
    draw_rect_filled(rgb, img_w, img_h, [x, y + h - t, w, t], color);
    draw_rect_filled(rgb, img_w, img_h, [x, y, t, h], color);
    draw_rect_filled(rgb, img_w, img_h, [x + w - t, y, t, h], color);

    if let Some(ref lbl) = bbox.label {
        let trimmed = lbl.trim();
        if !trimmed.is_empty() {
            let ly = if y >= 10 { y - 9 } else { y + t + 2 };
            let bg_w = ((trimmed.chars().count() as i32) * 6 + 4).min(img_w.saturating_sub(x));
            draw_rect_filled(rgb, img_w, img_h, [x, ly.saturating_sub(1), bg_w, 9], [0, 0, 0]);
            draw_text_5x7(rgb, img_w, img_h, x + 2, ly, trimmed, color);
        }
    }
}

/// Renders `frame` to 8-bit RGB, burns optional banner and ROI boxes, and encodes a valid
/// DICOM PS3.10 `SecondaryCaptureImageStorage` (`1.2.840.10008.5.1.4.1.1.7`) object.
pub fn build_secondary_capture_part10(
    parent: &SeriesSummary,
    frame: &RenderFrameInput,
    req: &CreateSecondaryCaptureRequest,
) -> Result<GeneratedSecondaryCapture, String> {
    let window = req
        .window
        .as_deref()
        .map(parse_window_param)
        .transpose()?;
    let viewport = req
        .viewport
        .as_deref()
        .map(parse_viewport_param)
        .transpose()?;
    let render_opts = RenderOptions {
        window,
        viewport,
        ..RenderOptions::default()
    };

    let (w_u32, h_u32, mut rgb) = render_frame_rgb8(frame, &render_opts)?;
    let img_w = i32::try_from(w_u32).map_err(|_| "rendered width exceeds i32".to_string())?;
    let img_h = i32::try_from(h_u32).map_err(|_| "rendered height exceeds i32".to_string())?;

    let banner = req
        .banner_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let has_burned = banner.is_some() || !req.boxes.is_empty();

    if let Some(text) = banner {
        let bar_h = 13.min(img_h);
        draw_rect_filled(&mut rgb, img_w, img_h, [0, 0, img_w, bar_h], [16, 20, 28]);
        draw_text_5x7(&mut rgb, img_w, img_h, 4, 3, text, [255, 255, 255]);
    }
    for bbox in &req.boxes {
        draw_bounding_box(&mut rgb, img_w, img_h, bbox);
    }

    let seed = req.seed.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let series_uid = generate_sc_uid(
        "series",
        &parent.study_instance_uid,
        &parent.series_instance_uid,
        seed,
    );
    let sop_uid = generate_sc_uid(
        "sop",
        &parent.study_instance_uid,
        &parent.series_instance_uid,
        seed,
    );

    let mut obj = InMemDicomObject::new_empty();
    let put_if_nonempty = |o: &mut InMemDicomObject, tag: Tag, vr: VR, val: &str| {
        if !val.trim().is_empty() {
            o.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
        }
    };

    obj.put_element(DataElement::new(
        tags::SOP_CLASS_UID,
        VR::UI,
        PrimitiveValue::from(SECONDARY_CAPTURE_SOP_CLASS_UID),
    ));
    obj.put_element(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(sop_uid.as_str()),
    ));
    obj.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(parent.study_instance_uid.as_str()),
    ));
    obj.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(series_uid.as_str()),
    ));

    put_if_nonempty(&mut obj, tags::PATIENT_ID, VR::LO, &parent.patient_id);
    put_if_nonempty(&mut obj, tags::PATIENT_NAME, VR::PN, &parent.patient_name);
    obj.put_element(DataElement::new(
        tags::PATIENT_BIRTH_DATE,
        VR::DA,
        PrimitiveValue::from(""),
    ));
    obj.put_element(DataElement::new(
        tags::PATIENT_SEX,
        VR::CS,
        PrimitiveValue::from(""),
    ));
    obj.put_element(DataElement::new(
        tags::ACCESSION_NUMBER,
        VR::SH,
        PrimitiveValue::from(parent.accession_number.as_str()),
    ));
    obj.put_element(DataElement::new(
        tags::STUDY_DATE,
        VR::DA,
        PrimitiveValue::from(parent.study_date.as_str()),
    ));
    obj.put_element(DataElement::new(
        tags::STUDY_TIME,
        VR::TM,
        PrimitiveValue::from(parent.study_time.as_deref().unwrap_or("")),
    ));
    obj.put_element(DataElement::new(
        tags::REFERRING_PHYSICIAN_NAME,
        VR::PN,
        PrimitiveValue::from(""),
    ));
    obj.put_element(DataElement::new(
        tags::STUDY_ID,
        VR::SH,
        PrimitiveValue::from(""),
    ));
    obj.put_element(DataElement::new(
        tags::MANUFACTURER,
        VR::LO,
        PrimitiveValue::from("Tomo"),
    ));
    put_if_nonempty(
        &mut obj,
        tags::STUDY_DESCRIPTION,
        VR::LO,
        &parent.study_description,
    );
    if let Some(ref inst) = parent.institution_name {
        put_if_nonempty(&mut obj, tags::INSTITUTION_NAME, VR::LO, inst);
    }
    put_if_nonempty(
        &mut obj,
        tags::BODY_PART_EXAMINED,
        VR::CS,
        &parent.body_part_examined,
    );

    obj.put_element(DataElement::new(
        tags::MODALITY,
        VR::CS,
        PrimitiveValue::from("SC"),
    ));
    obj.put_element(DataElement::new(
        TAG_CONVERSION_TYPE,
        VR::CS,
        PrimitiveValue::from("WSD"),
    ));
    obj.put_element(DataElement::new(
        TAG_BURNED_IN_ANNOTATION,
        VR::CS,
        PrimitiveValue::from(if has_burned { "YES" } else { "NO" }),
    ));
    obj.put_element(DataElement::new(
        tags::SERIES_NUMBER,
        VR::IS,
        PrimitiveValue::from(req.series_number.unwrap_or(9901).to_string()),
    ));
    let series_desc = req
        .series_description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Secondary Capture");
    obj.put_element(DataElement::new(
        tags::SERIES_DESCRIPTION,
        VR::LO,
        PrimitiveValue::from(series_desc),
    ));
    obj.put_element(DataElement::new(
        tags::INSTANCE_NUMBER,
        VR::IS,
        PrimitiveValue::from("1"),
    ));
    obj.put_element(DataElement::new(
        tags::PATIENT_ORIENTATION,
        VR::CS,
        PrimitiveValue::from(""),
    ));

    let ref_sop_class = match parent.modality.trim().to_ascii_uppercase().as_str() {
        "MR" => uids::MR_IMAGE_STORAGE,
        "SC" => uids::SECONDARY_CAPTURE_IMAGE_STORAGE,
        _ => uids::CT_IMAGE_STORAGE,
    };
    let src_sop_uid = req
        .sop_instance_uid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let candidate = format!("{}.1", parent.series_instance_uid);
            if candidate.len() <= 64 {
                candidate
            } else {
                generate_sc_uid(
                    "src-sop",
                    &parent.study_instance_uid,
                    &parent.series_instance_uid,
                    seed,
                )
            }
        });

    let mut src_img_item = InMemDicomObject::new_empty();
    src_img_item.put_element(DataElement::new(
        tags::REFERENCED_SOP_CLASS_UID,
        VR::UI,
        PrimitiveValue::from(ref_sop_class),
    ));
    src_img_item.put_element(DataElement::new(
        tags::REFERENCED_SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(src_sop_uid.as_str()),
    ));
    obj.put_element(DataElement::new(
        tags::SOURCE_IMAGE_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![src_img_item.clone()]),
    ));

    let mut ref_series_item = InMemDicomObject::new_empty();
    ref_series_item.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(parent.series_instance_uid.as_str()),
    ));
    ref_series_item.put_element(DataElement::new(
        tags::REFERENCED_INSTANCE_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![src_img_item]),
    ));
    obj.put_element(DataElement::new(
        tags::REFERENCED_SERIES_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![ref_series_item]),
    ));

    let rows_u16 = u16::try_from(h_u32).map_err(|_| format!("height {h_u32} exceeds u16"))?;
    let cols_u16 = u16::try_from(w_u32).map_err(|_| format!("width {w_u32} exceeds u16"))?;
    obj.put_element(DataElement::new(
        tags::SAMPLES_PER_PIXEL,
        VR::US,
        PrimitiveValue::from(3u16),
    ));
    obj.put_element(DataElement::new(
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        PrimitiveValue::from("RGB"),
    ));
    obj.put_element(DataElement::new(
        tags::PLANAR_CONFIGURATION,
        VR::US,
        PrimitiveValue::from(0u16),
    ));
    obj.put_element(DataElement::new(
        tags::ROWS,
        VR::US,
        PrimitiveValue::from(rows_u16),
    ));
    obj.put_element(DataElement::new(
        tags::COLUMNS,
        VR::US,
        PrimitiveValue::from(cols_u16),
    ));
    obj.put_element(DataElement::new(
        tags::BITS_ALLOCATED,
        VR::US,
        PrimitiveValue::from(8u16),
    ));
    obj.put_element(DataElement::new(
        tags::BITS_STORED,
        VR::US,
        PrimitiveValue::from(8u16),
    ));
    obj.put_element(DataElement::new(
        tags::HIGH_BIT,
        VR::US,
        PrimitiveValue::from(7u16),
    ));
    obj.put_element(DataElement::new(
        tags::PIXEL_REPRESENTATION,
        VR::US,
        PrimitiveValue::from(0u16),
    ));
    obj.put_element(DataElement::new(
        tags::PIXEL_DATA,
        VR::OB,
        PrimitiveValue::U8(rgb.into()),
    ));

    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(SECONDARY_CAPTURE_SOP_CLASS_UID)
                .media_storage_sop_instance_uid(sop_uid.as_str()),
        )
        .map_err(|e| format!("failed attaching Part-10 meta table to SC: {e}"))?;
    let mut dcm_bytes = Vec::new();
    file_obj
        .write_all(&mut dcm_bytes)
        .map_err(|e| format!("failed encoding SC Part-10 object: {e}"))?;

    Ok(GeneratedSecondaryCapture {
        study_instance_uid: parent.study_instance_uid.clone(),
        series_instance_uid: series_uid,
        sop_instance_uid: sop_uid,
        referenced_series_uid: parent.series_instance_uid.clone(),
        rows: img_h,
        columns: img_w,
        dcm_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use crate::dicom_ingest::parse_dicom_instances_with_deid;

    fn sample_parent_summary() -> SeriesSummary {
        SeriesSummary {
            study_instance_uid: "1.2.840.10008.99.1".to_string(),
            series_instance_uid: "1.2.840.10008.99.1.1".to_string(),
            patient_id: "PAT-SC-01".to_string(),
            patient_name: "Doe^Jane".to_string(),
            accession_number: "ACC-SC-01".to_string(),
            study_date: "20261213".to_string(),
            study_description: "CT CHEST".to_string(),
            modality: "CT".to_string(),
            body_part_examined: "CHEST".to_string(),
            series_number: 2,
            series_description: "Axial 1mm".to_string(),
            instance_count: 1,
            frame_count: 1,
            rows: 32,
            columns: 32,
            spacing_x_mm: 0.75,
            spacing_y_mm: 0.75,
            spacing_z_mm: 1.0,
            window_center_default: 40.0,
            window_width_default: 400.0,
            is_volumetric: false,
            sr_text: String::new(),
            cohort_tags: Vec::new(),
            thumbnail_url: None,
            score: None,
            ..SeriesSummary::default()
        }
    }

    fn sample_gray16_frame() -> RenderFrameInput {
        let pixels = vec![0u8; 32 * 32 * 2];
        RenderFrameInput {
            rows: 32,
            columns: 32,
            samples_per_pixel: 1,
            bits_allocated: 16,
            pixel_representation: 0,
            photometric_interpretation: "MONOCHROME2".to_string(),
            rescale_slope: 1.0,
            rescale_intercept: 0.0,
            window_center: 40.0,
            window_width: 400.0,
            bytes: pixels,
        }
    }

    #[test]
    fn deterministic_sc_uids_and_part10_roundtrip_preserve_rgb_overlay_and_series_ref() {
        let parent = sample_parent_summary();
        let frame = sample_gray16_frame();
        let req = CreateSecondaryCaptureRequest {
            series_description: Some("AI Finding SC".to_string()),
            banner_text: Some("FINDING: PE".to_string()),
            boxes: vec![ScBoundingBox {
                x: 4,
                y: 15,
                width: 12,
                height: 10,
                color_rgb: Some([0, 255, 64]),
                label: Some("ROI1".to_string()),
                thickness: Some(1),
            }],
            seed: Some("det-seed-1".to_string()),
            ..CreateSecondaryCaptureRequest::default()
        };

        let gen1 = build_secondary_capture_part10(&parent, &frame, &req).expect("build sc 1");
        let gen2 = build_secondary_capture_part10(&parent, &frame, &req).expect("build sc 2");
        assert_eq!(gen1.series_instance_uid, gen2.series_instance_uid);
        assert_eq!(gen1.sop_instance_uid, gen2.sop_instance_uid);
        assert!(gen1.series_instance_uid.len() <= 64);
        assert!(gen1.sop_instance_uid.len() <= 64);
        assert_eq!(gen1.rows, 32);
        assert_eq!(gen1.columns, 32);

        let parsed = parse_dicom_instances_with_deid(&[Bytes::from(gen1.dcm_bytes)], None)
            .expect("parse SC via dicom_ingest");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].series.modality, "SC");
        assert_eq!(parsed[0].series.series_description, "AI Finding SC");
        assert_eq!(
            parsed[0].series.referenced_series_uids,
            vec![parent.series_instance_uid]
        );
        assert_eq!(parsed[0].frames.len(), 1);
        assert_eq!(parsed[0].frames[0].samples_per_pixel, 3);
        assert_eq!(parsed[0].frames[0].photometric_interpretation, "RGB");
        // Verify pixel at box top border (x=5, y=15) burned green [0, 255, 64].
        let px_off = (15 * 32 + 5) * 3;
        assert_eq!(
            &parsed[0].frames[0].pixel_bytes[px_off..px_off + 3],
            &[0u8, 255u8, 64u8]
        );
    }
}
