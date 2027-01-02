use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use dicom_core::{DicomValue, Tag};
use dicom_dictionary_std::tags;
use dicom_object::{from_reader, DefaultDicomObject, InMemDicomObject};
use dicom_pixeldata::{PixelDecoder, PixelRepresentation};

use crate::deid::DeidConfig;
use crate::encapsulated_pdf::{
    extract_encapsulated_pdf_bytes, parse_encapsulated_pdf_summary, ENCAPSULATED_PDF_SOP_CLASS_UID,
    TAG_ENCAPSULATED_DOCUMENT,
};
use crate::gsps::{parse_gsps_from_dicom_json, GSPS_SOP_CLASS_UID};
use crate::kos::{parse_kos_from_dicom_object, KOS_SOP_CLASS_UID};
use crate::rtstruct::{
    extract_rtstruct_referenced_series_uids, parse_rtstruct_from_dicom_object, RTSTRUCT_SOP_CLASS_UID,
};
use crate::schema::{FrameRecord, SeriesRecord};
use crate::seg::{extract_seg_summary_text, unpack_bitpacked_frames, SEGMENTATION_STORAGE_UID};

pub const EXPLICIT_VR_LITTLE_ENDIAN_UID: &str = "1.2.840.10008.1.2.1";

#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    #[error("failed to parse DICOM file: {0}")]
    Parse(#[from] dicom_object::ReadError),
    #[error("failed to decode DICOM pixel data: {0}")]
    PixelDecode(#[from] dicom_pixeldata::Error),
    #[error("failed to serialize DICOM JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("failed to encode PNG thumbnail: {0}")]
    Png(#[from] png::EncodingError),
    #[error("invalid DICOM dataset: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone)]
pub struct IngestedSeries {
    pub series: SeriesRecord,
    pub frames: Vec<FrameRecord>,
}

fn now_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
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

pub fn opt_f64_first(obj: &InMemDicomObject, tag: Tag) -> Option<f64> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    if let Ok(vals) = elem.to_multi_float64() {
        if let Some(&first) = vals.first() {
            if first.is_finite() {
                return Some(first);
            }
        }
    }
    let s = elem.to_str().ok()?;
    let first = s.split('\\').next()?.trim();
    first.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn opt_f64_vec(obj: &InMemDicomObject, tag: Tag) -> Option<Vec<f64>> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    if let Ok(vals) = elem.to_multi_float64() {
        if !vals.is_empty() {
            return Some(vals);
        }
    }
    let s = elem.to_str().ok()?;
    let parsed: Vec<f64> = s
        .split('\\')
        .filter_map(|p| p.trim().parse::<f64>().ok())
        .collect();
    if parsed.is_empty() {
        None
    } else {
        Some(parsed)
    }
}

fn opt_i32(obj: &InMemDicomObject, tag: Tag) -> Option<i32> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    if let Ok(v) = elem.to_int::<i32>() {
        return Some(v);
    }
    let s = elem.to_str().ok()?;
    s.split('\\').next()?.trim().parse::<i32>().ok()
}

pub fn extract_sr_recursive(obj: &InMemDicomObject, out: &mut Vec<String>) {
    let concept_name = obj
        .element_opt(tags::CONCEPT_NAME_CODE_SEQUENCE)
        .ok()
        .flatten()
        .and_then(|el| match el.value() {
            DicomValue::Sequence(seq) => seq.items().first(),
            _ => None,
        })
        .and_then(|item| opt_str(item, tags::CODE_MEANING));

    let text_val = opt_str(obj, tags::TEXT_VALUE);
    let code_val = obj
        .element_opt(tags::CONCEPT_CODE_SEQUENCE)
        .ok()
        .flatten()
        .and_then(|el| match el.value() {
            DicomValue::Sequence(seq) => seq.items().first(),
            _ => None,
        })
        .and_then(|item| opt_str(item, tags::CODE_MEANING));

    let measured_val = obj
        .element_opt(tags::MEASURED_VALUE_SEQUENCE)
        .ok()
        .flatten()
        .and_then(|el| match el.value() {
            DicomValue::Sequence(seq) => seq.items().first(),
            _ => None,
        })
        .and_then(|item| {
            let num = opt_str(item, tags::NUMERIC_VALUE)?;
            let unit = item
                .element_opt(tags::MEASUREMENT_UNITS_CODE_SEQUENCE)
                .ok()
                .flatten()
                .and_then(|u| match u.value() {
                    DicomValue::Sequence(seq) => seq.items().first(),
                    _ => None,
                })
                .and_then(|u_item| {
                    opt_str(u_item, tags::CODE_MEANING).or_else(|| opt_str(u_item, tags::CODE_VALUE))
                });
            Some(match unit {
                Some(u) => format!("{num} {u}"),
                None => num,
            })
        });

    let value_part = text_val.or(measured_val).or(code_val);
    match (concept_name, value_part) {
        (Some(name), Some(val)) => out.push(format!("{name}: {val}")),
        (None, Some(val)) => out.push(val),
        _ => {}
    }

    if let Ok(Some(seq_elem)) = obj.element_opt(tags::CONTENT_SEQUENCE) {
        if let DicomValue::Sequence(seq) = seq_elem.value() {
            for item in seq.items() {
                extract_sr_recursive(item, out);
            }
        }
    }
}

pub fn extract_sr_text(obj: &InMemDicomObject) -> String {
    let mut lines = Vec::new();
    extract_sr_recursive(obj, &mut lines);
    lines.join("\n")
}

pub fn slice_normal_projection(ipp: [f64; 3], iop: [f64; 6]) -> f64 {
    let rx = iop[0];
    let ry = iop[1];
    let rz = iop[2];
    let cx = iop[3];
    let cy = iop[4];
    let cz = iop[5];
    let nx = ry * cz - rz * cy;
    let ny = rz * cx - rx * cz;
    let nz = rx * cy - ry * cx;
    ipp[0] * nx + ipp[1] * ny + ipp[2] * nz
}

pub fn render_thumbnail_png(frame: &FrameRecord) -> Result<Option<Vec<u8>>, IngestError> {
    if frame.pixel_bytes.is_empty()
        || frame.rows <= 0
        || frame.columns <= 0
        || frame.samples_per_pixel <= 0
        || frame.bits_allocated <= 0
    {
        return Ok(None);
    }
    let rows = frame.rows as usize;
    let cols = frame.columns as usize;
    let spp = frame.samples_per_pixel as usize;
    let bytes_per_sample = ((frame.bits_allocated + 7) / 8) as usize;
    if !matches!(bytes_per_sample, 1 | 2 | 4) {
        return Ok(None);
    }
    let Some(expected) = rows
        .checked_mul(cols)
        .and_then(|v| v.checked_mul(spp))
        .and_then(|v| v.checked_mul(bytes_per_sample))
    else {
        return Ok(None);
    };
    if frame.pixel_bytes.len() < expected {
        return Ok(None);
    }

    let slope = if frame.rescale_slope.is_finite() {
        frame.rescale_slope
    } else {
        1.0
    };
    let intercept = if frame.rescale_intercept.is_finite() {
        frame.rescale_intercept
    } else {
        0.0
    };

    let thumb_w = 128usize;
    let thumb_h = 128usize;
    let mut gray = vec![0u8; thumb_w * thumb_h];

    let read_scalar = |idx: usize| -> f64 {
        let base = idx * spp * bytes_per_sample;
        let raw = match bytes_per_sample {
            4 => {
                let bytes = [
                    frame.pixel_bytes[base],
                    frame.pixel_bytes[base + 1],
                    frame.pixel_bytes[base + 2],
                    frame.pixel_bytes[base + 3],
                ];
                if frame.pixel_representation == 1 {
                    i32::from_le_bytes(bytes) as f64
                } else {
                    u32::from_le_bytes(bytes) as f64
                }
            }
            2 => {
                let bytes = [frame.pixel_bytes[base], frame.pixel_bytes[base + 1]];
                if frame.pixel_representation == 1 {
                    i16::from_le_bytes(bytes) as f64
                } else {
                    u16::from_le_bytes(bytes) as f64
                }
            }
            _ => frame.pixel_bytes[base] as f64,
        };
        let val = raw * slope + intercept;
        if val.is_finite() {
            val
        } else {
            0.0
        }
    };

    let (wc, ww) = if frame.window_center.is_finite()
        && frame.window_width.is_finite()
        && frame.window_width > 1.0
    {
        (frame.window_center, frame.window_width)
    } else {
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;
        for y in (0..rows).step_by((rows / 32).max(1)) {
            for x in (0..cols).step_by((cols / 32).max(1)) {
                let v = read_scalar(y * cols + x);
                if v.is_finite() {
                    if v < min_v {
                        min_v = v;
                    }
                    if v > max_v {
                        max_v = v;
                    }
                }
            }
        }
        if min_v.is_finite()
            && max_v.is_finite()
            && max_v > min_v
            && (max_v - min_v).is_finite()
        {
            let span = max_v - min_v;
            let mid = min_v + span * 0.5;
            if mid.is_finite() {
                (mid, span.max(1.0))
            } else {
                (40.0, 400.0)
            }
        } else {
            (40.0, 400.0)
        }
    };

    let lower = wc - ww * 0.5;
    let inv_ww = 255.0 / ww.max(1.0);

    for ty in 0..thumb_h {
        let sy = (ty * rows) / thumb_h;
        for tx in 0..thumb_w {
            let sx = (tx * cols) / thumb_w;
            let val = read_scalar(sy * cols + sx);
            let norm = ((val - lower) * inv_ww).clamp(0.0, 255.0) as u8;
            gray[ty * thumb_w + tx] = norm;
        }
    }

    let mut png_buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_buf, thumb_w as u32, thumb_h as u32);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&gray)?;
    }
    Ok(Some(png_buf))
}

struct ParsedInstance {
    study_uid: String,
    series_uid: String,
    sop_uid: String,
    sop_class_uid: String,
    instance_number: i32,
    patient_id: String,
    patient_name: String,
    accession_number: String,
    study_date: String,
    study_description: String,
    modality: String,
    body_part_examined: String,
    series_number: i32,
    series_description: String,
    study_time: Option<String>,
    institution_name: Option<String>,
    station_name: Option<String>,
    device_serial_number: Option<String>,
    manufacturer: Option<String>,
    manufacturer_model_name: Option<String>,
    scanner_software_version: Option<String>,
    protocol_name: Option<String>,
    convolution_kernel: Option<String>,
    reconstruction_method: Option<String>,
    slice_thickness_mm: Option<f64>,
    ctdi_vol: Option<f64>,
    referenced_series_uids: Vec<String>,
    sr_text: String,
    frames: Vec<FrameRecord>,
}

#[derive(Debug, Clone, Default)]
struct FunctionalGroupAttrs {
    ipp: Option<[f64; 3]>,
    iop: Option<[f64; 6]>,
    pixel_spacing: Option<(f64, f64)>,
    slice_thickness: Option<f64>,
    window_center: Option<f64>,
    window_width: Option<f64>,
    rescale_slope: Option<f64>,
    rescale_intercept: Option<f64>,
    convolution_kernel: Option<String>,
    reconstruction_method: Option<String>,
    ctdi_vol: Option<f64>,
}

fn seq_items(obj: &InMemDicomObject, tag: Tag) -> Option<&[InMemDicomObject]> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    match elem.value() {
        DicomValue::Sequence(seq) => Some(seq.items()),
        _ => None,
    }
}

fn first_seq_item(obj: &InMemDicomObject, tag: Tag) -> Option<&InMemDicomObject> {
    seq_items(obj, tag)?.first()
}

fn extract_functional_group(fg: &InMemDicomObject) -> FunctionalGroupAttrs {
    let mut attrs = FunctionalGroupAttrs::default();

    if let Some(plane_pos) = first_seq_item(fg, tags::PLANE_POSITION_SEQUENCE) {
        if let Some(ipp) = opt_f64_vec(plane_pos, tags::IMAGE_POSITION_PATIENT) {
            if ipp.len() >= 3 && ipp[..3].iter().all(|v| v.is_finite()) {
                attrs.ipp = Some([ipp[0], ipp[1], ipp[2]]);
            }
        }
    }

    if let Some(plane_orient) = first_seq_item(fg, tags::PLANE_ORIENTATION_SEQUENCE) {
        if let Some(iop) = opt_f64_vec(plane_orient, tags::IMAGE_ORIENTATION_PATIENT) {
            if iop.len() >= 6 && iop[..6].iter().all(|v| v.is_finite()) {
                attrs.iop = Some([iop[0], iop[1], iop[2], iop[3], iop[4], iop[5]]);
            }
        }
    }

    if let Some(measures) = first_seq_item(fg, tags::PIXEL_MEASURES_SEQUENCE) {
        if let Some(ps) = opt_f64_vec(measures, tags::PIXEL_SPACING) {
            if !ps.is_empty() && ps[0].is_finite() {
                let col = ps.get(1).copied().filter(|v| v.is_finite()).unwrap_or(ps[0]);
                attrs.pixel_spacing = Some((ps[0], col));
            }
        }
        attrs.slice_thickness = opt_f64_first(measures, tags::SLICE_THICKNESS)
            .or_else(|| opt_f64_first(measures, tags::SPACING_BETWEEN_SLICES));
    }

    if let Some(voi) = first_seq_item(fg, tags::FRAME_VOILUT_SEQUENCE) {
        attrs.window_center = opt_f64_first(voi, tags::WINDOW_CENTER);
        attrs.window_width = opt_f64_first(voi, tags::WINDOW_WIDTH);
    }

    if let Some(xf) = first_seq_item(fg, tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE) {
        attrs.rescale_slope = opt_f64_first(xf, tags::RESCALE_SLOPE);
        attrs.rescale_intercept = opt_f64_first(xf, tags::RESCALE_INTERCEPT);
    }

    if let Some(ct_recon) = first_seq_item(fg, Tag(0x0018, 0x9314)) {
        attrs.convolution_kernel = opt_str(ct_recon, Tag(0x0018, 0x1210));
        attrs.reconstruction_method = opt_str(ct_recon, Tag(0x0018, 0x9315));
    }

    if let Some(ct_exp) = first_seq_item(fg, Tag(0x0018, 0x9321)) {
        attrs.ctdi_vol = opt_f64_first(ct_exp, Tag(0x0018, 0x9345));
    }

    attrs
}

fn merge_functional_group(
    shared: &FunctionalGroupAttrs,
    per_frame: Option<FunctionalGroupAttrs>,
) -> FunctionalGroupAttrs {
    let pf = per_frame.unwrap_or_default();
    FunctionalGroupAttrs {
        ipp: pf.ipp.or(shared.ipp),
        iop: pf.iop.or(shared.iop),
        pixel_spacing: pf.pixel_spacing.or(shared.pixel_spacing),
        slice_thickness: pf.slice_thickness.or(shared.slice_thickness),
        window_center: pf.window_center.or(shared.window_center),
        window_width: pf.window_width.or(shared.window_width),
        rescale_slope: pf.rescale_slope.or(shared.rescale_slope),
        rescale_intercept: pf.rescale_intercept.or(shared.rescale_intercept),
        convolution_kernel: pf
            .convolution_kernel
            .or_else(|| shared.convolution_kernel.clone()),
        reconstruction_method: pf
            .reconstruction_method
            .or_else(|| shared.reconstruction_method.clone()),
        ctdi_vol: pf.ctdi_vol.or(shared.ctdi_vol),
    }
}

fn collect_series_uids_from_seq(obj: &InMemDicomObject, seq_tag: Tag, out: &mut BTreeSet<String>) {
    if let Some(items) = seq_items(obj, seq_tag) {
        for item in items {
            if let Some(uid) = opt_str(item, tags::SERIES_INSTANCE_UID) {
                out.insert(uid);
            }
        }
    }
}

/// Extracts unique referenced `SeriesInstanceUID (0020,000E)` values from top-level
/// `ReferencedSeriesSequence (0008,1115)` and SR evidence sequences (`0040,A375` / `0040,A385`).
fn extract_referenced_series_uids(ds: &InMemDicomObject) -> Vec<String> {
    let mut set = BTreeSet::new();
    collect_series_uids_from_seq(ds, Tag(0x0008, 0x1115), &mut set);
    for evidence_tag in [Tag(0x0040, 0xA375), Tag(0x0040, 0xA385)] {
        if let Some(evidence_items) = seq_items(ds, evidence_tag) {
            for ev in evidence_items {
                collect_series_uids_from_seq(ev, Tag(0x0008, 0x1115), &mut set);
            }
        }
    }
    set.extend(extract_rtstruct_referenced_series_uids(ds));
    set.into_iter().collect()
}

fn build_header_json(
    file_obj: &DefaultDicomObject,
    stored_ts: &str,
    photometric: Option<&str>,
    normalized_8bit: bool,
) -> Result<String, IngestError> {
    let mut cloned: InMemDicomObject = (**file_obj).clone();
    cloned.remove_element(tags::PIXEL_DATA);
    cloned.remove_element(TAG_ENCAPSULATED_DOCUMENT);
    let mut json_val = dicom_json::to_value(&cloned)?;
    if let Some(map) = json_val.as_object_mut() {
        map.insert(
            "00020010".to_string(),
            serde_json::json!({
                "vr": "UI",
                "Value": [stored_ts],
            }),
        );
        if let Some(photo) = photometric {
            map.insert(
                "00280004".to_string(),
                serde_json::json!({
                    "vr": "CS",
                    "Value": [photo],
                }),
            );
        }
        if normalized_8bit {
            map.insert(
                "00280100".to_string(),
                serde_json::json!({ "vr": "US", "Value": [8] }),
            );
            map.insert(
                "00280101".to_string(),
                serde_json::json!({ "vr": "US", "Value": [8] }),
            );
            map.insert(
                "00280102".to_string(),
                serde_json::json!({ "vr": "US", "Value": [7] }),
            );
            map.insert(
                "00280103".to_string(),
                serde_json::json!({ "vr": "US", "Value": [0] }),
            );
        }
    }
    Ok(serde_json::to_string(&json_val)?)
}

struct DecodedFrames {
    rows: i32,
    columns: i32,
    samples_per_pixel: i32,
    bits_allocated: i32,
    bits_stored: i32,
    high_bit: i32,
    pixel_representation: i32,
    photometric_str: String,
    normalized_8bit: bool,
    frame_buffers: Vec<Vec<u8>>,
}

fn decode_instance_frames(
    file_obj: &DefaultDicomObject,
    is_seg: bool,
) -> Result<DecodedFrames, IngestError> {
    let ds = &**file_obj;
    let raw_bits_allocated = opt_i32(ds, tags::BITS_ALLOCATED).unwrap_or(16);

    if raw_bits_allocated == 1 {
        let rows = opt_i32(ds, tags::ROWS)
            .filter(|&r| r > 0)
            .ok_or_else(|| IngestError::Invalid("missing/invalid Rows (0028,0010)".to_string()))?;
        let columns = opt_i32(ds, tags::COLUMNS)
            .filter(|&c| c > 0)
            .ok_or_else(|| {
                IngestError::Invalid("missing/invalid Columns (0028,0011)".to_string())
            })?;
        let samples_per_pixel = opt_i32(ds, tags::SAMPLES_PER_PIXEL).unwrap_or(1).max(1);
        let n_frames = opt_i32(ds, tags::NUMBER_OF_FRAMES).unwrap_or(1).max(1) as usize;
        let photometric_str = opt_str(ds, tags::PHOTOMETRIC_INTERPRETATION)
            .unwrap_or_else(|| "MONOCHROME2".to_string());

        let px_elem = ds
            .element_opt(tags::PIXEL_DATA)
            .ok()
            .flatten()
            .ok_or_else(|| IngestError::Invalid("missing PixelData (7FE0,0010)".to_string()))?;

        let frame_buffers = match px_elem.value() {
            DicomValue::Primitive(p) => {
                unpack_bitpacked_frames(&p.to_bytes(), rows as usize, columns as usize, n_frames)?
            }
            DicomValue::PixelSequence(_) => {
                let decoded = file_obj.decode_pixel_data()?;
                let raw_data = decoded.data();
                let frame_pixels = (rows as usize)
                    .checked_mul(columns as usize)
                    .ok_or_else(|| IngestError::Invalid("SEG dimension overflow".to_string()))?;
                let unpacked_len = frame_pixels
                    .checked_mul(n_frames)
                    .ok_or_else(|| IngestError::Invalid("SEG total byte overflow".to_string()))?;
                if raw_data.len() == unpacked_len {
                    raw_data
                        .chunks_exact(frame_pixels)
                        .map(|c| c.to_vec())
                        .collect()
                } else {
                    unpack_bitpacked_frames(raw_data, rows as usize, columns as usize, n_frames)?
                }
            }
            DicomValue::Sequence(_) => {
                return Err(IngestError::Invalid(
                    "invalid sequence VR for PixelData (7FE0,0010)".to_string(),
                ));
            }
        };

        return Ok(DecodedFrames {
            rows,
            columns,
            samples_per_pixel,
            bits_allocated: 8,
            bits_stored: 8,
            high_bit: 7,
            pixel_representation: 0,
            photometric_str,
            normalized_8bit: true,
            frame_buffers,
        });
    }

    let decoded = file_obj.decode_pixel_data()?;
    let rows = decoded.rows() as i32;
    let columns = decoded.columns() as i32;
    let samples_per_pixel = decoded.samples_per_pixel() as i32;
    let bits_allocated = decoded.bits_allocated() as i32;
    let bits_stored = decoded.bits_stored() as i32;
    let high_bit = decoded.high_bit() as i32;
    let pixel_representation = match decoded.pixel_representation() {
        PixelRepresentation::Signed => 1,
        PixelRepresentation::Unsigned => 0,
    };
    let photometric_str = if is_seg {
        opt_str(ds, tags::PHOTOMETRIC_INTERPRETATION)
            .unwrap_or_else(|| decoded.photometric_interpretation().as_str().to_string())
    } else {
        decoded.photometric_interpretation().as_str().to_string()
    };

    let n_frames = decoded.number_of_frames().max(1);
    let mut frame_buffers = Vec::with_capacity(n_frames as usize);
    for f_idx in 0..n_frames {
        frame_buffers.push(decoded.frame_data(f_idx)?.to_vec());
    }

    Ok(DecodedFrames {
        rows,
        columns,
        samples_per_pixel,
        bits_allocated,
        bits_stored,
        high_bit,
        pixel_representation,
        photometric_str,
        normalized_8bit: false,
        frame_buffers,
    })
}

fn parse_single_dicom(bytes: &[u8], deid: Option<&DeidConfig>) -> Result<ParsedInstance, IngestError> {
    let mut file_obj = from_reader(Cursor::new(bytes))?;
    if let Some(cfg) = deid.filter(|c| c.enabled) {
        cfg.deidentify_file_object(&mut file_obj);
    }
    let ds = &*file_obj;

    let study_uid = opt_str(ds, tags::STUDY_INSTANCE_UID)
        .ok_or_else(|| IngestError::Invalid("missing StudyInstanceUID (0020,000D)".to_string()))?;
    let series_uid = opt_str(ds, tags::SERIES_INSTANCE_UID)
        .ok_or_else(|| IngestError::Invalid("missing SeriesInstanceUID (0020,000E)".to_string()))?;
    let sop_uid = opt_str(ds, tags::SOP_INSTANCE_UID)
        .ok_or_else(|| IngestError::Invalid("missing SOPInstanceUID (0008,0018)".to_string()))?;
    let sop_class_uid = opt_str(ds, tags::SOP_CLASS_UID).unwrap_or_default();

    let patient_id = opt_str(ds, tags::PATIENT_ID).unwrap_or_else(|| "UNKNOWN".to_string());
    let patient_name = opt_str(ds, tags::PATIENT_NAME).unwrap_or_else(|| "Anonymous".to_string());
    let accession_number = opt_str(ds, tags::ACCESSION_NUMBER).unwrap_or_default();
    let study_date = opt_str(ds, tags::STUDY_DATE).unwrap_or_default();
    let study_description =
        opt_str(ds, tags::STUDY_DESCRIPTION).unwrap_or_else(|| "DICOM Study".to_string());
    let mut modality = opt_str(ds, tags::MODALITY).unwrap_or_else(|| "OT".to_string());
    let body_part_examined = opt_str(ds, tags::BODY_PART_EXAMINED).unwrap_or_default();
    let series_number = opt_i32(ds, tags::SERIES_NUMBER).unwrap_or(1);
    let series_description =
        opt_str(ds, tags::SERIES_DESCRIPTION).unwrap_or_else(|| format!("{modality} Series"));
    let instance_number = opt_i32(ds, tags::INSTANCE_NUMBER).unwrap_or(1);

    let shared_fg = first_seq_item(ds, tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE)
        .map(extract_functional_group)
        .unwrap_or_default();
    let per_frame_fgs = seq_items(ds, tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE);
    let first_per_frame_fg = per_frame_fgs
        .and_then(|items| items.first())
        .map(extract_functional_group)
        .unwrap_or_default();

    let study_time = opt_str(ds, tags::STUDY_TIME);
    let institution_name = opt_str(ds, Tag(0x0008, 0x0080));
    let station_name = opt_str(ds, Tag(0x0008, 0x1010));
    let device_serial_number = opt_str(ds, Tag(0x0018, 0x1000));
    let manufacturer = opt_str(ds, Tag(0x0008, 0x0070));
    let manufacturer_model_name = opt_str(ds, Tag(0x0008, 0x1090));
    let scanner_software_version = opt_str(ds, Tag(0x0018, 0x1020));
    let protocol_name = opt_str(ds, Tag(0x0018, 0x1030));
    let convolution_kernel = opt_str(ds, Tag(0x0018, 0x1210))
        .or_else(|| shared_fg.convolution_kernel.clone())
        .or_else(|| first_per_frame_fg.convolution_kernel.clone());
    let reconstruction_method = opt_str(ds, Tag(0x0018, 0x9315))
        .or_else(|| shared_fg.reconstruction_method.clone())
        .or_else(|| first_per_frame_fg.reconstruction_method.clone());
    let slice_thickness_mm = opt_f64_first(ds, tags::SLICE_THICKNESS)
        .or(shared_fg.slice_thickness)
        .or(first_per_frame_fg.slice_thickness)
        .filter(|v| v.is_finite() && *v > 0.0);
    let ctdi_vol = opt_f64_first(ds, Tag(0x0018, 0x9345))
        .or(shared_fg.ctdi_vol)
        .or(first_per_frame_fg.ctdi_vol)
        .filter(|v| v.is_finite() && *v >= 0.0);
    let referenced_series_uids = extract_referenced_series_uids(ds);

    let is_seg = modality == "SEG" || sop_class_uid == SEGMENTATION_STORAGE_UID;
    let is_pr = modality == "PR" || sop_class_uid == GSPS_SOP_CLASS_UID;
    let is_rtstruct = modality == "RTSTRUCT" || sop_class_uid == RTSTRUCT_SOP_CLASS_UID;
    let is_kos = modality == "KO" || sop_class_uid == KOS_SOP_CLASS_UID;
    if is_kos && modality != "KO" {
        modality = "KO".to_string();
    }
    let is_encapsulated_pdf = sop_class_uid == ENCAPSULATED_PDF_SOP_CLASS_UID;
    let encapsulated_pdf_bytes = if is_encapsulated_pdf {
        extract_encapsulated_pdf_bytes(ds)
    } else {
        None
    };

    let sr_text = if is_kos {
        if let Some(summary) = parse_kos_from_dicom_object(
            ds,
            &study_uid,
            &series_uid,
            &sop_uid,
            &series_description,
        ) {
            serde_json::to_string(&summary)?
        } else {
            extract_sr_text(ds)
        }
    } else if modality == "SR"
        || ds
            .element_opt(tags::CONTENT_SEQUENCE)
            .ok()
            .flatten()
            .is_some()
    {
        extract_sr_text(ds)
    } else if is_seg {
        extract_seg_summary_text(ds)
    } else if is_pr {
        let hdr = build_header_json(&file_obj, EXPLICIT_VR_LITTLE_ENDIAN_UID, None, false)?;
        if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(&hdr) {
            if let Some(summary) = parse_gsps_from_dicom_json(
                &series_uid,
                &sop_uid,
                &study_uid,
                &series_description,
                &json_val,
            ) {
                serde_json::to_string(&summary)?
            } else {
                hdr
            }
        } else {
            hdr
        }
    } else if is_rtstruct {
        if let Some(summary) = parse_rtstruct_from_dicom_object(
            ds,
            &study_uid,
            &series_uid,
            &sop_uid,
            &series_description,
        ) {
            serde_json::to_string(&summary)?
        } else {
            build_header_json(&file_obj, EXPLICIT_VR_LITTLE_ENDIAN_UID, None, false)?
        }
    } else if is_encapsulated_pdf {
        let summary = parse_encapsulated_pdf_summary(
            ds,
            &study_uid,
            &series_uid,
            &sop_uid,
            &series_description,
            referenced_series_uids.clone(),
            encapsulated_pdf_bytes.as_ref().map_or(0, Vec::len),
        );
        serde_json::to_string(&summary)?
    } else {
        String::new()
    };

    let has_pixels = ds.element_opt(tags::PIXEL_DATA).ok().flatten().is_some();
    let mut frames = Vec::new();

    if has_pixels {
        let decoded = decode_instance_frames(&file_obj, is_seg)?;
        let stored_ts = EXPLICIT_VR_LITTLE_ENDIAN_UID.to_string();
        let dicom_json_header = build_header_json(
            &file_obj,
            &stored_ts,
            Some(&decoded.photometric_str),
            decoded.normalized_8bit,
        )?;

        let top_rescale_slope = opt_f64_first(ds, tags::RESCALE_SLOPE);
        let top_rescale_intercept = opt_f64_first(ds, tags::RESCALE_INTERCEPT);
        let top_window_center = opt_f64_first(ds, tags::WINDOW_CENTER);
        let top_window_width = opt_f64_first(ds, tags::WINDOW_WIDTH);
        let top_slice_thickness = opt_f64_first(ds, tags::SLICE_THICKNESS)
            .or_else(|| opt_f64_first(ds, tags::SPACING_BETWEEN_SLICES));
        let top_spacing_vec = opt_f64_vec(ds, tags::PIXEL_SPACING);
        let top_iop_vec = opt_f64_vec(ds, tags::IMAGE_ORIENTATION_PATIENT);
        let top_slice_location = opt_f64_first(ds, tags::SLICE_LOCATION);
        let top_ipp_vec = opt_f64_vec(ds, tags::IMAGE_POSITION_PATIENT);

        let default_wc = if is_seg { 128.0 } else { 40.0 };
        let default_ww = if is_seg { 255.0 } else { 400.0 };

        for (f_idx, pixel_bytes) in decoded.frame_buffers.into_iter().enumerate() {
            let fg = merge_functional_group(
                &shared_fg,
                per_frame_fgs
                    .and_then(|items| items.get(f_idx))
                    .map(extract_functional_group),
            );

            let rescale_slope = fg.rescale_slope.or(top_rescale_slope).unwrap_or(1.0);
            let rescale_intercept = fg.rescale_intercept.or(top_rescale_intercept).unwrap_or(0.0);
            let window_center = fg.window_center.or(top_window_center).unwrap_or(default_wc);
            let window_width = fg.window_width.or(top_window_width).unwrap_or(default_ww);
            let slice_thickness = fg.slice_thickness.or(top_slice_thickness).unwrap_or(1.0);

            let (pixel_spacing_row_mm, pixel_spacing_col_mm) = match fg.pixel_spacing {
                Some((r, c)) => (r, c),
                None => match top_spacing_vec.as_deref() {
                    Some([r, c, ..]) => (*r, *c),
                    Some([r]) => (*r, *r),
                    _ => (1.0, 1.0),
                },
            };

            let mut iop = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
            if let Some(fg_iop) = fg.iop {
                iop = fg_iop;
            } else if let Some(vec) = top_iop_vec.as_deref() {
                if vec.len() >= 6 {
                    iop.copy_from_slice(&vec[..6]);
                }
            }

            let fg_ipp_present = fg.ipp.is_some();
            let (ipp_x, ipp_y, ipp_z) = if let Some(fg_ipp) = fg.ipp {
                (fg_ipp[0], fg_ipp[1], fg_ipp[2])
            } else if let Some(vec) = top_ipp_vec.as_deref().filter(|v| v.len() >= 3) {
                (vec[0], vec[1], vec[2])
            } else {
                (
                    0.0,
                    0.0,
                    top_slice_location
                        .unwrap_or((instance_number as f64 + f_idx as f64) * slice_thickness),
                )
            };

            let slice_location = if fg_ipp_present {
                slice_normal_projection([ipp_x, ipp_y, ipp_z], iop)
            } else {
                top_slice_location.unwrap_or(ipp_z)
            };

            frames.push(FrameRecord {
                study_instance_uid: study_uid.clone(),
                series_instance_uid: series_uid.clone(),
                sop_instance_uid: sop_uid.clone(),
                sop_class_uid: sop_class_uid.clone(),
                instance_number,
                frame_number: (f_idx + 1) as i32,
                slice_sort_index: f_idx as i32,
                rows: decoded.rows,
                columns: decoded.columns,
                samples_per_pixel: decoded.samples_per_pixel,
                bits_allocated: decoded.bits_allocated,
                bits_stored: decoded.bits_stored,
                high_bit: decoded.high_bit,
                pixel_representation: decoded.pixel_representation,
                photometric_interpretation: decoded.photometric_str.clone(),
                transfer_syntax_uid: stored_ts.clone(),
                rescale_slope,
                rescale_intercept,
                window_center,
                window_width,
                slice_location,
                slice_thickness,
                pixel_spacing_row_mm,
                pixel_spacing_col_mm,
                ipp_x,
                ipp_y,
                ipp_z,
                iop,
                dicom_json_header: dicom_json_header.clone(),
                frame_embedding: None,
                pixel_bytes,
                embedding_model: None,
            });
        }
    } else if let Some(pdf_bytes) = encapsulated_pdf_bytes {
        let dicom_json_header =
            build_header_json(&file_obj, EXPLICIT_VR_LITTLE_ENDIAN_UID, None, false)?;
        frames.push(FrameRecord {
            study_instance_uid: study_uid.clone(),
            series_instance_uid: series_uid.clone(),
            sop_instance_uid: sop_uid.clone(),
            sop_class_uid: sop_class_uid.clone(),
            instance_number,
            frame_number: 1,
            slice_sort_index: 0,
            rows: 0,
            columns: 0,
            samples_per_pixel: 0,
            bits_allocated: 8,
            bits_stored: 8,
            high_bit: 7,
            pixel_representation: 0,
            photometric_interpretation: "APPLICATION/PDF".to_string(),
            transfer_syntax_uid: EXPLICIT_VR_LITTLE_ENDIAN_UID.to_string(),
            rescale_slope: 1.0,
            rescale_intercept: 0.0,
            window_center: 40.0,
            window_width: 400.0,
            slice_location: 0.0,
            slice_thickness: 1.0,
            pixel_spacing_row_mm: 1.0,
            pixel_spacing_col_mm: 1.0,
            ipp_x: 0.0,
            ipp_y: 0.0,
            ipp_z: 0.0,
            iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            dicom_json_header,
            frame_embedding: None,
            pixel_bytes: pdf_bytes,
            embedding_model: None,
        });
    }

    Ok(ParsedInstance {
        study_uid,
        series_uid,
        sop_uid,
        sop_class_uid,
        instance_number,
        patient_id,
        patient_name,
        accession_number,
        study_date,
        study_description,
        modality,
        body_part_examined,
        series_number,
        series_description,
        study_time,
        institution_name,
        station_name,
        device_serial_number,
        manufacturer,
        manufacturer_model_name,
        scanner_software_version,
        protocol_name,
        convolution_kernel,
        reconstruction_method,
        slice_thickness_mm,
        ctdi_vol,
        referenced_series_uids,
        sr_text,
        frames,
    })
}

pub const STOW_FAILURE_PROCESSING_FAILURE: u16 = 0x0110;
pub const STOW_FAILURE_CANNOT_UNDERSTAND: u16 = 0xC000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StowInstanceRef {
    pub study_uid: String,
    pub series_uid: String,
    pub sop_uid: String,
    pub sop_class_uid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StowFailedInstance {
    pub sop_uid: Option<String>,
    pub sop_class_uid: Option<String>,
    pub failure_reason: u16,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct StowParseOutcome {
    pub ingested: Vec<IngestedSeries>,
    pub referenced: Vec<StowInstanceRef>,
    pub failed: Vec<StowFailedInstance>,
}

pub fn parse_dicom_instances(raw_files: &[Bytes]) -> Result<Vec<IngestedSeries>, IngestError> {
    parse_dicom_instances_with_deid(raw_files, None)
}

pub fn parse_dicom_instances_with_deid(
    raw_files: &[Bytes],
    deid: Option<&DeidConfig>,
) -> Result<Vec<IngestedSeries>, IngestError> {
    if raw_files.is_empty() {
        return Err(IngestError::Invalid("no DICOM files provided".to_string()));
    }

    let mut grouped: BTreeMap<(String, String), Vec<ParsedInstance>> = BTreeMap::new();
    for bytes in raw_files {
        let parsed = parse_single_dicom(bytes, deid)?;
        grouped
            .entry((parsed.study_uid.clone(), parsed.series_uid.clone()))
            .or_default()
            .push(parsed);
    }

    group_parsed_instances(grouped)
}

/// Parses a STOW-RS batch per DICOM PS3.18 §10.5.1, isolating per-part parse failures
/// (`0xC000`) and study-UID mismatches (`0x0110`) into `FailedSOPSequence` entries while
/// returning `Err` only if every part failed DICOM parsing (so malformed uploads return 400).
pub fn parse_stow_instances_with_deid(
    raw_files: &[Bytes],
    target_study_uid: Option<&str>,
    deid: Option<&DeidConfig>,
) -> Result<StowParseOutcome, IngestError> {
    if raw_files.is_empty() {
        return Err(IngestError::Invalid("no DICOM files provided".to_string()));
    }

    let mut grouped: BTreeMap<(String, String), Vec<ParsedInstance>> = BTreeMap::new();
    let mut referenced = Vec::new();
    let mut failed = Vec::new();
    let mut first_parse_err: Option<IngestError> = None;
    let mut saw_study_mismatch = false;

    for bytes in raw_files {
        match parse_single_dicom(bytes, deid) {
            Err(err) => {
                let message = err.to_string();
                if first_parse_err.is_none() {
                    first_parse_err = Some(err);
                }
                failed.push(StowFailedInstance {
                    sop_uid: None,
                    sop_class_uid: None,
                    failure_reason: STOW_FAILURE_CANNOT_UNDERSTAND,
                    message,
                });
            }
            Ok(parsed) => {
                if let Some(expected) = target_study_uid {
                    if parsed.study_uid != expected {
                        saw_study_mismatch = true;
                        let study_uid = parsed.study_uid;
                        failed.push(StowFailedInstance {
                            sop_uid: Some(parsed.sop_uid),
                            sop_class_uid: Some(parsed.sop_class_uid),
                            failure_reason: STOW_FAILURE_PROCESSING_FAILURE,
                            message: format!(
                                "StudyInstanceUID {study_uid} does not match target study {expected}"
                            ),
                        });
                        continue;
                    }
                }
                referenced.push(StowInstanceRef {
                    study_uid: parsed.study_uid.clone(),
                    series_uid: parsed.series_uid.clone(),
                    sop_uid: parsed.sop_uid.clone(),
                    sop_class_uid: parsed.sop_class_uid.clone(),
                });
                grouped
                    .entry((parsed.study_uid.clone(), parsed.series_uid.clone()))
                    .or_default()
                    .push(parsed);
            }
        }
    }

    if referenced.is_empty() && !saw_study_mismatch {
        return Err(first_parse_err
            .unwrap_or_else(|| IngestError::Invalid("no valid DICOM instances".to_string())));
    }

    Ok(StowParseOutcome {
        ingested: group_parsed_instances(grouped)?,
        referenced,
        failed,
    })
}

fn group_parsed_instances(
    grouped: BTreeMap<(String, String), Vec<ParsedInstance>>,
) -> Result<Vec<IngestedSeries>, IngestError> {

    let updated_at = now_micros();
    let mut output = Vec::with_capacity(grouped.len());

    for ((study_uid, series_uid), mut instances) in grouped {
        instances.sort_by(|a, b| {
            a.instance_number
                .cmp(&b.instance_number)
                .then_with(|| a.sop_uid.cmp(&b.sop_uid))
        });
        let instance_count = instances.len() as i32;
        let first = &instances[0];
        let patient_id = first.patient_id.clone();
        let patient_name = first.patient_name.clone();
        let accession_number = first.accession_number.clone();
        let study_date = first.study_date.clone();
        let study_description = first.study_description.clone();
        let modality = first.modality.clone();
        let body_part_examined = first.body_part_examined.clone();
        let series_number = first.series_number;
        let series_description = first.series_description.clone();
        let study_time = instances.iter().find_map(|i| i.study_time.clone());
        let institution_name = instances.iter().find_map(|i| i.institution_name.clone());
        let station_name = instances.iter().find_map(|i| i.station_name.clone());
        let device_serial_number = instances
            .iter()
            .find_map(|i| i.device_serial_number.clone());
        let manufacturer = instances.iter().find_map(|i| i.manufacturer.clone());
        let manufacturer_model_name = instances
            .iter()
            .find_map(|i| i.manufacturer_model_name.clone());
        let scanner_software_version = instances
            .iter()
            .find_map(|i| i.scanner_software_version.clone());
        let protocol_name = instances.iter().find_map(|i| i.protocol_name.clone());
        let convolution_kernel = instances.iter().find_map(|i| i.convolution_kernel.clone());
        let reconstruction_method = instances
            .iter()
            .find_map(|i| i.reconstruction_method.clone());
        let slice_thickness_mm = instances.iter().find_map(|i| i.slice_thickness_mm);
        let ctdi_vol = instances.iter().find_map(|i| i.ctdi_vol);
        let referenced_series_uids: Vec<String> = instances
            .iter()
            .flat_map(|i| i.referenced_series_uids.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let sr_parts: Vec<String> = instances
            .iter()
            .filter(|i| !i.sr_text.is_empty())
            .map(|i| i.sr_text.clone())
            .collect();
        let sr_text = sr_parts.join("\n---\n");

        let mut frames: Vec<FrameRecord> = instances
            .into_iter()
            .flat_map(|i| i.frames.into_iter())
            .collect();

        frames.sort_by(|a, b| {
            let za = slice_normal_projection([a.ipp_x, a.ipp_y, a.ipp_z], a.iop);
            let zb = slice_normal_projection([b.ipp_x, b.ipp_y, b.ipp_z], b.iop);
            za.total_cmp(&zb)
                .then_with(|| a.instance_number.cmp(&b.instance_number))
                .then_with(|| a.frame_number.cmp(&b.frame_number))
                .then_with(|| a.sop_instance_uid.cmp(&b.sop_instance_uid))
        });

        for (idx, frame) in frames.iter_mut().enumerate() {
            frame.slice_sort_index = idx as i32;
        }

        let frame_count = frames.len() as i32;
        let (rows, columns, spacing_x_mm, spacing_y_mm, spacing_z_mm, wc, ww, is_volumetric, thumb) =
            if let Some(first_f) = frames.first().filter(|f| {
                f.rows > 0 && f.columns > 0 && f.sop_class_uid != ENCAPSULATED_PDF_SOP_CLASS_UID
            }) {
                let mut diffs = Vec::new();
                for pair in frames.windows(2) {
                    let z0 = slice_normal_projection(
                        [pair[0].ipp_x, pair[0].ipp_y, pair[0].ipp_z],
                        pair[0].iop,
                    );
                    let z1 = slice_normal_projection(
                        [pair[1].ipp_x, pair[1].ipp_y, pair[1].ipp_z],
                        pair[1].iop,
                    );
                    let d = (z1 - z0).abs();
                    if d > 1e-4 {
                        diffs.push(d);
                    }
                }
                let spacing_z = if !diffs.is_empty() {
                    diffs.sort_by(|a, b| a.total_cmp(b));
                    diffs[diffs.len() / 2]
                } else {
                    first_f.slice_thickness.max(1.0)
                };

                let uniform_dims = frames.iter().all(|f| {
                    f.rows == first_f.rows
                        && f.columns == first_f.columns
                        && f.samples_per_pixel == 1
                });
                let volumetric = modality != "SEG"
                    && modality != "SM"
                    && frames.len() >= 3
                    && uniform_dims;
                let mid = &frames[frames.len() / 2];
                let thumbnail = render_thumbnail_png(mid)?;

                (
                    first_f.rows,
                    first_f.columns,
                    first_f.pixel_spacing_col_mm,
                    first_f.pixel_spacing_row_mm,
                    spacing_z,
                    first_f.window_center,
                    first_f.window_width,
                    volumetric,
                    thumbnail,
                )
            } else {
                (0, 0, 1.0, 1.0, 1.0, 40.0, 400.0, false, None)
            };

        let searchable_text = [
            patient_id.as_str(),
            patient_name.as_str(),
            accession_number.as_str(),
            study_date.as_str(),
            study_description.as_str(),
            modality.as_str(),
            body_part_examined.as_str(),
            series_description.as_str(),
            sr_text.as_str(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");

        output.push(IngestedSeries {
            series: SeriesRecord {
                study_instance_uid: study_uid,
                series_instance_uid: series_uid,
                patient_id,
                patient_name,
                accession_number,
                study_date,
                study_description,
                modality,
                body_part_examined,
                series_number,
                series_description,
                instance_count,
                frame_count,
                rows,
                columns,
                spacing_x_mm,
                spacing_y_mm,
                spacing_z_mm,
                window_center_default: wc,
                window_width_default: ww,
                is_volumetric,
                sr_text,
                searchable_text,
                series_embedding: None,
                thumbnail_png: thumb,
                updated_at_micros: updated_at,
                embedding_model: None,
                cohort_tags: Vec::new(),
                study_time,
                institution_name,
                station_name,
                device_serial_number,
                manufacturer,
                manufacturer_model_name,
                scanner_software_version,
                protocol_name,
                convolution_kernel,
                reconstruction_method,
                slice_thickness_mm,
                ctdi_vol,
                referenced_series_uids,
            },
            frames,
        });
    }

    Ok(output)
}

#[derive(Debug, Clone)]
pub struct DecodedQueryImage {
    pub frame: FrameRecord,
    pub source_kind: &'static str,
    pub width: u32,
    pub height: u32,
}

pub const MAX_QUERY_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_QUERY_IMAGE_DIM: u32 = 8192;

fn decode_dicom_query_frame(bytes: &[u8]) -> Result<DecodedQueryImage, String> {
    let series_list = parse_dicom_instances(&[Bytes::copy_from_slice(bytes)])
        .map_err(|e| format!("failed to decode DICOM query object: {e}"))?;
    for s in series_list {
        let frames: Vec<FrameRecord> = s
            .frames
            .into_iter()
            .filter(|f| !f.pixel_bytes.is_empty() && f.rows > 0 && f.columns > 0)
            .collect();
        if !frames.is_empty() {
            let mid = frames.len() / 2;
            let frame = frames.into_iter().nth(mid).expect("middle frame present");
            let width = frame.columns as u32;
            let height = frame.rows as u32;
            return Ok(DecodedQueryImage {
                frame,
                source_kind: "dicom",
                width,
                height,
            });
        }
    }
    Err("DICOM upload contained no decodable pixel frames".to_string())
}

/// Decodes an uploaded PNG/JPEG/WebP raster image or DICOM Part-10 file into a normalized `FrameRecord`
/// suitable for visual similarity embedding extraction.
pub fn decode_query_image_to_frame(bytes: &[u8]) -> Result<DecodedQueryImage, String> {
    if bytes.is_empty() {
        return Err("uploaded query image is empty".to_string());
    }
    if bytes.len() > MAX_QUERY_IMAGE_BYTES {
        return Err(format!(
            "query image exceeds maximum size of {} MiB",
            MAX_QUERY_IMAGE_BYTES / (1024 * 1024)
        ));
    }

    if bytes.len() >= 132 && &bytes[128..132] == b"DICM" {
        return decode_dicom_query_frame(bytes);
    }

    match dicom_pixeldata::image::load_from_memory(bytes) {
        Ok(img) => {
            let width = img.width();
            let height = img.height();
            if width == 0
                || height == 0
                || width > MAX_QUERY_IMAGE_DIM
                || height > MAX_QUERY_IMAGE_DIM
            {
                return Err(format!(
                    "query image dimensions {width}x{height} out of supported bounds (1..={MAX_QUERY_IMAGE_DIM})"
                ));
            }
            let luma = img.to_luma8();
            let frame = FrameRecord {
                study_instance_uid: "query".to_string(),
                series_instance_uid: "query.1".to_string(),
                sop_instance_uid: "query.1.1".to_string(),
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.7".to_string(),
                instance_number: 1,
                frame_number: 1,
                slice_sort_index: 0,
                rows: height as i32,
                columns: width as i32,
                samples_per_pixel: 1,
                bits_allocated: 8,
                bits_stored: 8,
                high_bit: 7,
                pixel_representation: 0,
                photometric_interpretation: "MONOCHROME2".to_string(),
                transfer_syntax_uid: EXPLICIT_VR_LITTLE_ENDIAN_UID.to_string(),
                rescale_slope: 1.0,
                rescale_intercept: 0.0,
                window_center: 127.5,
                window_width: 255.0,
                slice_location: 0.0,
                slice_thickness: 1.0,
                pixel_spacing_row_mm: 1.0,
                pixel_spacing_col_mm: 1.0,
                ipp_x: 0.0,
                ipp_y: 0.0,
                ipp_z: 0.0,
                iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                dicom_json_header: "{}".to_string(),
                frame_embedding: None,
                pixel_bytes: luma.into_raw(),
                embedding_model: None,
            };
            Ok(DecodedQueryImage {
                frame,
                source_kind: "image",
                width,
                height,
            })
        }
        Err(_) => decode_dicom_query_frame(bytes)
            .map_err(|_| "unsupported or corrupt image/DICOM upload".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use dicom_core::value::DataSetSequence;
    use dicom_core::{DataElement, Length, PrimitiveValue, VR};
    use dicom_dictionary_std::uids;
    use dicom_object::FileMetaTableBuilder;

    use super::*;

    fn put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: &str) {
        obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
    }

    fn put_f64(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: f64) {
        obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
    }

    fn write_part10(obj: InMemDicomObject, sop_class: &str, sop_uid: &str) -> Bytes {
        let file_obj = obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                    .media_storage_sop_class_uid(sop_class)
                    .media_storage_sop_instance_uid(sop_uid),
            )
            .expect("assemble part10 meta");
        let mut out = Vec::new();
        file_obj.write_all(&mut out).expect("serialize part10");
        Bytes::from(out)
    }

    #[test]
    fn extracts_standard_ct_acquisition_tags() {
        let mut ds = InMemDicomObject::new_empty();
        put_str(&mut ds, tags::STUDY_INSTANCE_UID, VR::UI, "1.2.840.1000.1");
        put_str(&mut ds, tags::SERIES_INSTANCE_UID, VR::UI, "1.2.840.1000.1.1");
        put_str(&mut ds, tags::SOP_INSTANCE_UID, VR::UI, "1.2.840.1000.1.1.1");
        put_str(&mut ds, tags::SOP_CLASS_UID, VR::UI, uids::CT_IMAGE_STORAGE);
        put_str(&mut ds, tags::MODALITY, VR::CS, "CT");
        put_str(&mut ds, tags::STUDY_TIME, VR::TM, "081530.250");
        put_str(&mut ds, Tag(0x0008, 0x0080), VR::LO, "Main Campus Imaging");
        put_str(&mut ds, Tag(0x0008, 0x1010), VR::SH, "MAIN_CT2");
        put_str(&mut ds, Tag(0x0018, 0x1000), VR::LO, "SN-CT2-8842");
        put_str(&mut ds, Tag(0x0008, 0x0070), VR::LO, "GE MEDICAL SYSTEMS");
        put_str(&mut ds, Tag(0x0008, 0x1090), VR::LO, "Revolution EVO");
        put_str(&mut ds, Tag(0x0018, 0x1020), VR::LO, "24HW31.5");
        put_str(&mut ds, Tag(0x0018, 0x1030), VR::LO, "HEAD STD LOW DOSE");
        put_str(&mut ds, Tag(0x0018, 0x1210), VR::SH, "BONEPLUS");
        put_str(&mut ds, Tag(0x0018, 0x9315), VR::CS, "DLIR_HIGH");
        put_str(&mut ds, tags::SLICE_THICKNESS, VR::DS, "0.625");
        put_f64(&mut ds, Tag(0x0018, 0x9345), VR::FD, 38.4);

        let raw = write_part10(ds, uids::CT_IMAGE_STORAGE, "1.2.840.1000.1.1.1");
        let parsed = parse_dicom_instances(&[raw]).expect("parse standard CT headers");
        assert_eq!(parsed.len(), 1);
        let rec = &parsed[0].series;
        assert_eq!(rec.study_time.as_deref(), Some("081530.250"));
        assert_eq!(rec.institution_name.as_deref(), Some("Main Campus Imaging"));
        assert_eq!(rec.station_name.as_deref(), Some("MAIN_CT2"));
        assert_eq!(rec.device_serial_number.as_deref(), Some("SN-CT2-8842"));
        assert_eq!(rec.manufacturer.as_deref(), Some("GE MEDICAL SYSTEMS"));
        assert_eq!(rec.manufacturer_model_name.as_deref(), Some("Revolution EVO"));
        assert_eq!(rec.scanner_software_version.as_deref(), Some("24HW31.5"));
        assert_eq!(rec.protocol_name.as_deref(), Some("HEAD STD LOW DOSE"));
        assert_eq!(rec.convolution_kernel.as_deref(), Some("BONEPLUS"));
        assert_eq!(rec.reconstruction_method.as_deref(), Some("DLIR_HIGH"));
        assert_eq!(rec.slice_thickness_mm, Some(0.625));
        assert_eq!(rec.ctdi_vol, Some(38.4));
        assert!(rec.referenced_series_uids.is_empty());
    }

    #[test]
    fn extracts_enhanced_ct_and_dbt_functional_group_tags() {
        let mut pixel_measures = InMemDicomObject::new_empty();
        put_str(&mut pixel_measures, tags::SLICE_THICKNESS, VR::DS, "1.0");

        let mut ct_recon = InMemDicomObject::new_empty();
        put_str(&mut ct_recon, Tag(0x0018, 0x1210), VR::SH, "STANDARD");
        put_str(&mut ct_recon, Tag(0x0018, 0x9315), VR::CS, "ITERATIVE");

        let mut ct_exposure = InMemDicomObject::new_empty();
        put_f64(&mut ct_exposure, Tag(0x0018, 0x9345), VR::FD, 14.25);

        let mut shared_fg_item = InMemDicomObject::new_empty();
        shared_fg_item.put_element(DataElement::new(
            tags::PIXEL_MEASURES_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![pixel_measures], Length::UNDEFINED),
        ));
        shared_fg_item.put_element(DataElement::new(
            Tag(0x0018, 0x9314),
            VR::SQ,
            DataSetSequence::new(vec![ct_recon], Length::UNDEFINED),
        ));
        shared_fg_item.put_element(DataElement::new(
            Tag(0x0018, 0x9321),
            VR::SQ,
            DataSetSequence::new(vec![ct_exposure], Length::UNDEFINED),
        ));

        let mut ds = InMemDicomObject::new_empty();
        put_str(&mut ds, tags::STUDY_INSTANCE_UID, VR::UI, "1.2.840.2000.1");
        put_str(&mut ds, tags::SERIES_INSTANCE_UID, VR::UI, "1.2.840.2000.1.1");
        put_str(&mut ds, tags::SOP_INSTANCE_UID, VR::UI, "1.2.840.2000.1.1.1");
        put_str(&mut ds, tags::SOP_CLASS_UID, VR::UI, uids::ENHANCED_CT_IMAGE_STORAGE);
        put_str(&mut ds, tags::MODALITY, VR::CS, "CT");
        put_str(&mut ds, Tag(0x0008, 0x0070), VR::LO, "HOLOGIC, Inc.");
        put_str(&mut ds, Tag(0x0018, 0x1020), VR::LO, "AWS_2.4.1");
        ds.put_element(DataElement::new(
            tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![shared_fg_item], Length::UNDEFINED),
        ));

        let raw = write_part10(ds, uids::ENHANCED_CT_IMAGE_STORAGE, "1.2.840.2000.1.1.1");
        let parsed = parse_dicom_instances(&[raw]).expect("parse enhanced CT functional groups");
        let rec = &parsed[0].series;
        assert_eq!(rec.slice_thickness_mm, Some(1.0));
        assert_eq!(rec.convolution_kernel.as_deref(), Some("STANDARD"));
        assert_eq!(rec.reconstruction_method.as_deref(), Some("ITERATIVE"));
        assert_eq!(rec.ctdi_vol, Some(14.25));
        assert_eq!(rec.scanner_software_version.as_deref(), Some("AWS_2.4.1"));
    }

    #[test]
    fn extracts_and_deduplicates_referenced_series_uids_for_sr_and_seg() {
        // 1. SR with CurrentRequestedProcedureEvidenceSequence (0040,A375) -> ReferencedSeriesSequence (0008,1115)
        let mut sr_ref_1 = InMemDicomObject::new_empty();
        put_str(&mut sr_ref_1, tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.10");
        let mut sr_ref_2 = InMemDicomObject::new_empty();
        put_str(&mut sr_ref_2, tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.20");
        let mut ev_item = InMemDicomObject::new_empty();
        ev_item.put_element(DataElement::new(
            Tag(0x0008, 0x1115),
            VR::SQ,
            DataSetSequence::new(vec![sr_ref_2, sr_ref_1], Length::UNDEFINED),
        ));

        let mut sr = InMemDicomObject::new_empty();
        put_str(&mut sr, tags::STUDY_INSTANCE_UID, VR::UI, "1.2.3");
        put_str(&mut sr, tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.99");
        put_str(&mut sr, tags::SOP_INSTANCE_UID, VR::UI, "1.2.3.99.1");
        put_str(&mut sr, tags::SOP_CLASS_UID, VR::UI, uids::COMPREHENSIVE_SR_STORAGE);
        put_str(&mut sr, tags::MODALITY, VR::CS, "SR");
        sr.put_element(DataElement::new(
            Tag(0x0040, 0xA375),
            VR::SQ,
            DataSetSequence::new(vec![ev_item], Length::UNDEFINED),
        ));

        // Duplicate SeriesInstanceUID at top-level (0008,1115) should deduplicate cleanly
        let mut top_dup = InMemDicomObject::new_empty();
        put_str(&mut top_dup, tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.10");
        sr.put_element(DataElement::new(
            Tag(0x0008, 0x1115),
            VR::SQ,
            DataSetSequence::new(vec![top_dup], Length::UNDEFINED),
        ));

        // 2. SEG with top-level ReferencedSeriesSequence (0008,1115)
        let mut seg_ref = InMemDicomObject::new_empty();
        put_str(&mut seg_ref, tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.10");
        let mut seg = InMemDicomObject::new_empty();
        put_str(&mut seg, tags::STUDY_INSTANCE_UID, VR::UI, "1.2.3");
        put_str(&mut seg, tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.98");
        put_str(&mut seg, tags::SOP_INSTANCE_UID, VR::UI, "1.2.3.98.1");
        put_str(&mut seg, tags::SOP_CLASS_UID, VR::UI, uids::SEGMENTATION_STORAGE);
        put_str(&mut seg, tags::MODALITY, VR::CS, "SEG");
        seg.put_element(DataElement::new(
            Tag(0x0008, 0x1115),
            VR::SQ,
            DataSetSequence::new(vec![seg_ref], Length::UNDEFINED),
        ));

        let sr_raw = write_part10(sr, uids::COMPREHENSIVE_SR_STORAGE, "1.2.3.99.1");
        let seg_raw = write_part10(seg, uids::SEGMENTATION_STORAGE, "1.2.3.98.1");
        let parsed = parse_dicom_instances(&[sr_raw, seg_raw]).expect("parse SR and SEG");
        assert_eq!(parsed.len(), 2);

        let seg_rec = parsed.iter().find(|s| s.series.modality == "SEG").unwrap();
        assert_eq!(seg_rec.series.referenced_series_uids, vec!["1.2.3.10"]);

        let sr_rec = parsed.iter().find(|s| s.series.modality == "SR").unwrap();
        assert_eq!(
            sr_rec.series.referenced_series_uids,
            vec!["1.2.3.10", "1.2.3.20"]
        );
    }
}
