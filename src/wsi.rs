use std::cmp::Reverse;

use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const WSI_SOP_CLASS_UID: &str = "1.2.840.10008.5.1.4.1.1.77.1.6";

// DICOM PS3.3 VL Whole Slide Microscopy tags (Group 0048)
const TAG_TOTAL_PIXEL_MATRIX_COLUMNS: Tag = Tag(0x0048, 0x0006);
const TAG_TOTAL_PIXEL_MATRIX_ROWS: Tag = Tag(0x0048, 0x0007);
const TAG_IMAGED_VOLUME_WIDTH: Tag = Tag(0x0048, 0x0001);
const TAG_IMAGED_VOLUME_HEIGHT: Tag = Tag(0x0048, 0x0002);
const TAG_DIMENSION_ORGANIZATION_TYPE: Tag = Tag(0x0020, 0x9311);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WsiLevelInfo {
    pub level_index: usize,
    pub sop_instance_uid: String,
    pub image_type: String,
    pub total_width: u32,
    pub total_height: u32,
    pub tile_width: u32,
    pub tile_height: u32,
    pub tiles_x: u32,
    pub tiles_y: u32,
    pub frame_count: u32,
    pub downsample: f64,
    pub dimension_organization_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pixel_spacing_mm: Option<[f64; 2]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WsiPyramidDescriptor {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub base_width: u32,
    pub base_height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imaged_volume_width_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imaged_volume_height_mm: Option<f64>,
    pub levels: Vec<WsiLevelInfo>,
    #[serde(default)]
    pub ancillary_images: Vec<WsiLevelInfo>,
}

fn json_str_values(obj: &Value, tag: &str) -> Vec<String> {
    let Some(arr) = obj.get(tag).and_then(|e| e.get("Value")).and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| v.as_str().map(|s| s.trim().trim_end_matches('\0').trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect()
}

fn json_str_first(obj: &Value, tag: &str) -> Option<String> {
    json_str_values(obj, tag).into_iter().next()
}

fn json_f64_values(obj: &Value, tag: &str) -> Vec<f64> {
    let Some(arr) = obj.get(tag).and_then(|e| e.get("Value")).and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        })
        .filter(|n| n.is_finite())
        .collect()
}

fn json_u32_first(obj: &Value, tag: &str) -> Option<u32> {
    json_f64_values(obj, tag)
        .into_iter()
        .next()
        .filter(|&v| v >= 0.0 && v <= u32::MAX as f64)
        .map(|v| v.round() as u32)
}

fn json_seq_items<'a>(obj: &'a Value, tag: &str) -> Option<&'a [Value]> {
    obj.get(tag)
        .and_then(|e| e.get("Value"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
}

fn classify_wsi_image_type(meta: &Value) -> String {
    let parts: Vec<String> = json_str_values(meta, "00080008")
        .into_iter()
        .map(|s| s.to_ascii_uppercase())
        .collect();
    for kind in ["THUMBNAIL", "OVERVIEW", "LABEL", "VOLUME"] {
        if parts.iter().any(|p| p == kind) {
            return kind.to_string();
        }
    }
    "VOLUME".to_string()
}

fn extract_pixel_spacing_mm(
    meta: &Value,
    imaged_w: Option<f64>,
    imaged_h: Option<f64>,
    total_w: u32,
    total_h: u32,
) -> Option<[f64; 2]> {
    // SharedFunctionalGroupsSequence (52009229) -> PixelMeasuresSequence (00289110) -> PixelSpacing (00280030)
    if let Some(shared) = json_seq_items(meta, "52009229").and_then(|s| s.first()) {
        if let Some(pm) = json_seq_items(shared, "00289110").and_then(|s| s.first()) {
            let vals = json_f64_values(pm, "00280030");
            if vals.len() >= 2 && vals[0] > 0.0 && vals[1] > 0.0 {
                return Some([vals[0], vals[1]]);
            }
        }
    }
    let root_vals = json_f64_values(meta, "00280030");
    if root_vals.len() >= 2 && root_vals[0] > 0.0 && root_vals[1] > 0.0 {
        return Some([root_vals[0], root_vals[1]]);
    }
    if let (Some(w_mm), Some(h_mm)) = (imaged_w, imaged_h) {
        if w_mm > 0.0 && h_mm > 0.0 && total_w > 0 && total_h > 0 {
            return Some([h_mm / total_h as f64, w_mm / total_w as f64]);
        }
    }
    None
}

/// Parses a [`WsiPyramidDescriptor`] from a series' PS3.18 WADO-RS metadata JSON array.
/// Returns `None` if no instance in `metadata_list` belongs to WSI (`1.2.840.10008.5.1.4.1.1.77.1.6` or `Modality = "SM"`).
pub fn parse_wsi_pyramid_from_wado_metadata(
    study_uid: &str,
    series_uid: &str,
    metadata_list: &[Value],
) -> Option<WsiPyramidDescriptor> {
    let mut volumes = Vec::new();
    let mut ancillary = Vec::new();
    let mut imaged_volume_width_mm: Option<f64> = None;
    let mut imaged_volume_height_mm: Option<f64> = None;

    for meta in metadata_list {
        let sop_class = json_str_first(meta, "00080016").unwrap_or_default();
        let modality = json_str_first(meta, "00080060")
            .unwrap_or_default()
            .to_ascii_uppercase();
        if sop_class != WSI_SOP_CLASS_UID && modality != "SM" {
            continue;
        }
        let Some(sop_uid) = json_str_first(meta, "00080018") else {
            continue;
        };

        let tile_height = json_u32_first(meta, "00280010").unwrap_or(0).max(1);
        let tile_width = json_u32_first(meta, "00280011").unwrap_or(0).max(1);
        let total_width = json_u32_first(meta, "00480006")
            .filter(|&w| w > 0)
            .unwrap_or(tile_width);
        let total_height = json_u32_first(meta, "00480007")
            .filter(|&h| h > 0)
            .unwrap_or(tile_height);
        let frame_count = json_u32_first(meta, "00280008").unwrap_or(1).max(1);
        let tiles_x = total_width.div_ceil(tile_width).max(1);
        let tiles_y = total_height.div_ceil(tile_height).max(1);
        let dim_org = json_str_first(meta, "00209311")
            .unwrap_or_else(|| "TILED_FULL".to_string())
            .to_ascii_uppercase();
        let image_type = classify_wsi_image_type(meta);

        let iw = json_f64_values(meta, "00480001")
            .into_iter()
            .next()
            .filter(|&v| v > 0.0);
        let ih = json_f64_values(meta, "00480002")
            .into_iter()
            .next()
            .filter(|&v| v > 0.0);
        if imaged_volume_width_mm.is_none() {
            imaged_volume_width_mm = iw;
        }
        if imaged_volume_height_mm.is_none() {
            imaged_volume_height_mm = ih;
        }

        let pixel_spacing_mm = extract_pixel_spacing_mm(meta, iw, ih, total_width, total_height);

        let info = WsiLevelInfo {
            level_index: 0,
            sop_instance_uid: sop_uid,
            image_type: image_type.clone(),
            total_width,
            total_height,
            tile_width,
            tile_height,
            tiles_x,
            tiles_y,
            frame_count,
            downsample: 1.0,
            dimension_organization_type: dim_org,
            pixel_spacing_mm,
        };

        if image_type == "VOLUME" {
            volumes.push(info);
        } else {
            ancillary.push(info);
        }
    }

    if volumes.is_empty() && ancillary.is_empty() {
        return None;
    }

    // If a slide only contains ancillary images (e.g. standalone overview/thumbnail), promote the largest.
    if volumes.is_empty() {
        ancillary.sort_by_key(|l| Reverse((l.total_width as u64) * (l.total_height as u64)));
        volumes.push(ancillary.remove(0));
    }

    volumes.sort_by_key(|l| Reverse((l.total_width, l.total_height)));
    let base_width = volumes[0].total_width.max(1);
    let base_height = volumes[0].total_height.max(1);
    for (idx, lvl) in volumes.iter_mut().enumerate() {
        lvl.level_index = idx;
        lvl.downsample = base_width as f64 / lvl.total_width.max(1) as f64;
    }
    for (idx, anc) in ancillary.iter_mut().enumerate() {
        anc.level_index = idx;
        anc.downsample = base_width as f64 / anc.total_width.max(1) as f64;
    }

    Some(WsiPyramidDescriptor {
        study_instance_uid: study_uid.to_string(),
        series_instance_uid: series_uid.to_string(),
        base_width,
        base_height,
        imaged_volume_width_mm,
        imaged_volume_height_mm,
        levels: volumes,
        ancillary_images: ancillary,
    })
}

/// Resolves the 1-based DICOM `FrameNumber` for tile `(col, row)` inside `level`.
///
/// Supports both `TILED_SPARSE` (via `PerFrameFunctionalGroupsSequence (52009230)` ->
/// `PlanePositionSlideSequence (0048021A)`) and `TILED_FULL` (row-major raster order).
pub fn resolve_wsi_tile_frame_number(
    level: &WsiLevelInfo,
    instance_meta: &Value,
    col: u32,
    row: u32,
) -> Option<i32> {
    if col >= level.tiles_x || row >= level.tiles_y || level.tile_width == 0 || level.tile_height == 0
    {
        return None;
    }

    if let Some(per_frame_items) = json_seq_items(instance_meta, "52009230") {
        let mut saw_slide_pos = false;
        for (idx, fg_item) in per_frame_items.iter().enumerate() {
            if let Some(pos_item) = json_seq_items(fg_item, "0048021A").and_then(|s| s.first()) {
                if let (Some(col_px), Some(row_px)) = (
                    json_u32_first(pos_item, "0048021E"),
                    json_u32_first(pos_item, "0048021F"),
                ) {
                    saw_slide_pos = true;
                    let tile_col = col_px.saturating_sub(1) / level.tile_width;
                    let tile_row = row_px.saturating_sub(1) / level.tile_height;
                    if tile_col == col && tile_row == row {
                        return Some((idx + 1) as i32);
                    }
                }
            }
        }
        if saw_slide_pos || level.dimension_organization_type.eq_ignore_ascii_case("TILED_SPARSE") {
            return None;
        }
    } else if level.dimension_organization_type.eq_ignore_ascii_case("TILED_SPARSE") {
        return None;
    }

    let frame_idx = row
        .checked_mul(level.tiles_x)?
        .checked_add(col)?
        .checked_add(1)?;
    if frame_idx <= level.frame_count {
        Some(frame_idx as i32)
    } else {
        None
    }
}

fn put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: &str) {
    obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
}

/// Generates valid DICOM PS3.3 multi-frame RGB 8-bit `VL Whole Slide Microscopy Image Storage`
/// (`1.2.840.10008.5.1.4.1.1.77.1.6`) Part-10 files for testing and demos — one SOP per `(tiles_x, tiles_y)` level.
pub fn build_synthetic_wsi_pyramid_part10(
    study_uid: &str,
    series_uid: &str,
    tile_size: u32,
    level_grids: &[(u32, u32)],
) -> Result<Vec<Vec<u8>>, String> {
    if tile_size == 0 || level_grids.is_empty() {
        return Err("WSI pyramid requires tile_size > 0 and at least one level".to_string());
    }
    let mut outputs = Vec::with_capacity(level_grids.len());

    for (lvl_idx, &(tiles_x, tiles_y)) in level_grids.iter().enumerate() {
        if tiles_x == 0 || tiles_y == 0 {
            return Err("WSI level grid dimensions must be > 0".to_string());
        }
        let frame_count = tiles_x
            .checked_mul(tiles_y)
            .ok_or_else(|| "WSI tile count overflow".to_string())?;
        let total_w = tiles_x
            .checked_mul(tile_size)
            .ok_or_else(|| "WSI matrix width overflow".to_string())?;
        let total_h = tiles_y
            .checked_mul(tile_size)
            .ok_or_else(|| "WSI matrix height overflow".to_string())?;
        let sop_uid = format!("{series_uid}.{}", lvl_idx + 1);

        // Generate H&E-inspired synthetic RGB tissue tiles (distinct per level/tile).
        let tile_bytes = (tile_size as usize) * (tile_size as usize) * 3;
        let mut pixel_buf = Vec::with_capacity(tile_bytes * frame_count as usize);
        for row in 0..tiles_y {
            for col in 0..tiles_x {
                for y in 0..tile_size {
                    for x in 0..tile_size {
                        let gx = (col * tile_size + x) as f32 / total_w.max(1) as f32;
                        let gy = (row * tile_size + y) as f32 / total_h.max(1) as f32;
                        let r = (180.0 + 60.0 * gx).clamp(0.0, 255.0) as u8;
                        let g = (90.0 + 80.0 * (1.0 - gy)).clamp(0.0, 255.0) as u8;
                        let b = (150.0 + 70.0 * ((lvl_idx as f32 * 0.25 + gx + gy) % 1.0))
                            .clamp(0.0, 255.0) as u8;
                        pixel_buf.push(r);
                        pixel_buf.push(g);
                        pixel_buf.push(b);
                    }
                }
            }
        }

        let mut ds = InMemDicomObject::new_empty();
        put_str(&mut ds, tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192");
        put_str(&mut ds, tags::IMAGE_TYPE, VR::CS, "ORIGINAL\\PRIMARY\\VOLUME\\NONE");
        put_str(&mut ds, tags::PATIENT_ID, VR::LO, "WSI-DEMO-1");
        put_str(&mut ds, tags::PATIENT_NAME, VR::PN, "SLIDE^PATHOLOGY");
        put_str(&mut ds, tags::STUDY_DATE, VR::DA, "20261231");
        put_str(&mut ds, tags::STUDY_DESCRIPTION, VR::LO, "Digital Pathology Slide");
        put_str(&mut ds, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
        put_str(&mut ds, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
        put_str(&mut ds, tags::SOP_CLASS_UID, VR::UI, WSI_SOP_CLASS_UID);
        put_str(&mut ds, tags::SOP_INSTANCE_UID, VR::UI, &sop_uid);
        put_str(&mut ds, tags::MODALITY, VR::CS, "SM");
        put_str(&mut ds, tags::SERIES_NUMBER, VR::IS, "1");
        put_str(&mut ds, tags::SERIES_DESCRIPTION, VR::LO, "H&E Whole Slide");
        put_str(
            &mut ds,
            tags::INSTANCE_NUMBER,
            VR::IS,
            &(lvl_idx + 1).to_string(),
        );
        put_str(&mut ds, TAG_DIMENSION_ORGANIZATION_TYPE, VR::CS, "TILED_FULL");
        ds.put_element(DataElement::new(
            TAG_IMAGED_VOLUME_WIDTH,
            VR::FL,
            PrimitiveValue::from(10.0f32),
        ));
        ds.put_element(DataElement::new(
            TAG_IMAGED_VOLUME_HEIGHT,
            VR::FL,
            PrimitiveValue::from(10.0f32),
        ));
        ds.put_element(DataElement::new(
            TAG_TOTAL_PIXEL_MATRIX_COLUMNS,
            VR::UL,
            PrimitiveValue::from(total_w),
        ));
        ds.put_element(DataElement::new(
            TAG_TOTAL_PIXEL_MATRIX_ROWS,
            VR::UL,
            PrimitiveValue::from(total_h),
        ));
        ds.put_element(DataElement::new(
            tags::SAMPLES_PER_PIXEL,
            VR::US,
            PrimitiveValue::from(3u16),
        ));
        put_str(&mut ds, tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "RGB");
        ds.put_element(DataElement::new(
            tags::PLANAR_CONFIGURATION,
            VR::US,
            PrimitiveValue::from(0u16),
        ));
        put_str(
            &mut ds,
            tags::NUMBER_OF_FRAMES,
            VR::IS,
            &frame_count.to_string(),
        );
        ds.put_element(DataElement::new(
            tags::ROWS,
            VR::US,
            PrimitiveValue::from(tile_size as u16),
        ));
        ds.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(tile_size as u16),
        ));
        ds.put_element(DataElement::new(
            tags::BITS_ALLOCATED,
            VR::US,
            PrimitiveValue::from(8u16),
        ));
        ds.put_element(DataElement::new(
            tags::BITS_STORED,
            VR::US,
            PrimitiveValue::from(8u16),
        ));
        ds.put_element(DataElement::new(
            tags::HIGH_BIT,
            VR::US,
            PrimitiveValue::from(7u16),
        ));
        ds.put_element(DataElement::new(
            tags::PIXEL_REPRESENTATION,
            VR::US,
            PrimitiveValue::from(0u16),
        ));
        ds.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OB,
            PrimitiveValue::U8(pixel_buf.into()),
        ));

        let meta = FileMetaTableBuilder::new()
            .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
            .media_storage_sop_class_uid(WSI_SOP_CLASS_UID)
            .media_storage_sop_instance_uid(&sop_uid)
            .implementation_class_uid("2.25.8622019001")
            .implementation_version_name("TOMO")
            .build()
            .map_err(|e| format!("failed building WSI file meta: {e}"))?;

        let file_obj = ds.with_exact_meta(meta);
        let mut out = Vec::new();
        file_obj
            .write_all(&mut out)
            .map_err(|e| format!("failed encoding WSI Part-10 bytes: {e}"))?;
        outputs.push(out);
    }

    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn wsi_pyramid_parse_and_tiled_full_frame_resolution() {
        let meta = vec![
            json!({
                "00080008": { "vr": "CS", "Value": ["ORIGINAL", "PRIMARY", "VOLUME", "NONE"] },
                "00080016": { "vr": "UI", "Value": [WSI_SOP_CLASS_UID] },
                "00080018": { "vr": "UI", "Value": ["1.2.3.low"] },
                "00080060": { "vr": "CS", "Value": ["SM"] },
                "00209311": { "vr": "CS", "Value": ["TILED_FULL"] },
                "00280008": { "vr": "IS", "Value": ["1"] },
                "00280010": { "vr": "US", "Value": [256] },
                "00280011": { "vr": "US", "Value": [256] },
                "00480006": { "vr": "UL", "Value": [256] },
                "00480007": { "vr": "UL", "Value": [256] }
            }),
            json!({
                "00080008": { "vr": "CS", "Value": ["ORIGINAL", "PRIMARY", "VOLUME", "NONE"] },
                "00080016": { "vr": "UI", "Value": [WSI_SOP_CLASS_UID] },
                "00080018": { "vr": "UI", "Value": ["1.2.3.high"] },
                "00080060": { "vr": "CS", "Value": ["SM"] },
                "00209311": { "vr": "CS", "Value": ["TILED_FULL"] },
                "00280008": { "vr": "IS", "Value": ["4"] },
                "00280010": { "vr": "US", "Value": [256] },
                "00280011": { "vr": "US", "Value": [256] },
                "00480006": { "vr": "UL", "Value": [512] },
                "00480007": { "vr": "UL", "Value": [512] },
                "00480001": { "vr": "FL", "Value": [10.24] },
                "00480002": { "vr": "FL", "Value": [10.24] }
            }),
            json!({
                "00080008": { "vr": "CS", "Value": ["ORIGINAL", "PRIMARY", "THUMBNAIL", "NONE"] },
                "00080016": { "vr": "UI", "Value": [WSI_SOP_CLASS_UID] },
                "00080018": { "vr": "UI", "Value": ["1.2.3.thumb"] },
                "00080060": { "vr": "CS", "Value": ["SM"] },
                "00280010": { "vr": "US", "Value": [64] },
                "00280011": { "vr": "US", "Value": [64] }
            }),
        ];

        let pyr = parse_wsi_pyramid_from_wado_metadata("1.2", "1.2.3", &meta).expect("pyramid");
        assert_eq!(pyr.base_width, 512);
        assert_eq!(pyr.base_height, 512);
        assert_eq!(pyr.levels.len(), 2);
        assert_eq!(pyr.ancillary_images.len(), 1);
        assert_eq!(pyr.levels[0].sop_instance_uid, "1.2.3.high");
        assert_eq!(pyr.levels[0].downsample, 1.0);
        assert_eq!(pyr.levels[1].sop_instance_uid, "1.2.3.low");
        assert_eq!(pyr.levels[1].downsample, 2.0);
        assert_eq!(pyr.levels[0].pixel_spacing_mm, Some([0.02, 0.02]));

        assert_eq!(resolve_wsi_tile_frame_number(&pyr.levels[0], &meta[1], 0, 0), Some(1));
        assert_eq!(resolve_wsi_tile_frame_number(&pyr.levels[0], &meta[1], 1, 0), Some(2));
        assert_eq!(resolve_wsi_tile_frame_number(&pyr.levels[0], &meta[1], 0, 1), Some(3));
        assert_eq!(resolve_wsi_tile_frame_number(&pyr.levels[0], &meta[1], 1, 1), Some(4));
        assert_eq!(resolve_wsi_tile_frame_number(&pyr.levels[0], &meta[1], 2, 0), None);
    }

    #[test]
    fn wsi_tiled_sparse_plane_position_slide_resolution() {
        let sparse_meta = json!({
            "00080008": { "vr": "CS", "Value": ["ORIGINAL", "PRIMARY", "VOLUME", "NONE"] },
            "00080016": { "vr": "UI", "Value": [WSI_SOP_CLASS_UID] },
            "00080018": { "vr": "UI", "Value": ["1.2.3.sparse"] },
            "00080060": { "vr": "CS", "Value": ["SM"] },
            "00209311": { "vr": "CS", "Value": ["TILED_SPARSE"] },
            "00280008": { "vr": "IS", "Value": ["2"] },
            "00280010": { "vr": "US", "Value": [256] },
            "00280011": { "vr": "US", "Value": [256] },
            "00480006": { "vr": "UL", "Value": [512] },
            "00480007": { "vr": "UL", "Value": [512] },
            "52009230": {
                "vr": "SQ",
                "Value": [
                    {
                        "0048021A": {
                            "vr": "SQ",
                            "Value": [{
                                "0048021E": { "vr": "SL", "Value": [257] },
                                "0048021F": { "vr": "SL", "Value": [1] }
                            }]
                        }
                    },
                    {
                        "0048021A": {
                            "vr": "SQ",
                            "Value": [{
                                "0048021E": { "vr": "SL", "Value": [1] },
                                "0048021F": { "vr": "SL", "Value": [257] }
                            }]
                        }
                    }
                ]
            }
        });

        let pyr = parse_wsi_pyramid_from_wado_metadata(
            "1.2",
            "1.2.3",
            std::slice::from_ref(&sparse_meta),
        )
        .expect("sparse pyramid");
        let lvl = &pyr.levels[0];
        assert_eq!(resolve_wsi_tile_frame_number(lvl, &sparse_meta, 1, 0), Some(1));
        assert_eq!(resolve_wsi_tile_frame_number(lvl, &sparse_meta, 0, 1), Some(2));
        // Missing sparse tiles return None (HTTP 204 No Content)
        assert_eq!(resolve_wsi_tile_frame_number(lvl, &sparse_meta, 0, 0), None);
        assert_eq!(resolve_wsi_tile_frame_number(lvl, &sparse_meta, 1, 1), None);
    }

    #[test]
    fn wsi_synthetic_part10_builder_generates_valid_multi_level_sm_series() {
        let files =
            build_synthetic_wsi_pyramid_part10("1.2.826.0.1.99", "1.2.826.0.1.99.1", 64, &[(2, 2), (1, 1)])
                .expect("build WSI");
        assert_eq!(files.len(), 2);
        let obj0 = dicom_object::from_reader(Cursor::new(&files[0])).expect("parse level 0");
        assert_eq!(obj0.meta().media_storage_sop_class_uid().trim(), WSI_SOP_CLASS_UID);
        assert_eq!(obj0.element(tags::MODALITY).unwrap().to_str().unwrap().trim(), "SM");
        assert_eq!(
            obj0.element(TAG_TOTAL_PIXEL_MATRIX_COLUMNS)
                .unwrap()
                .to_int::<u32>()
                .unwrap(),
            128
        );
        assert_eq!(
            obj0.element(tags::NUMBER_OF_FRAMES)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "4"
        );
    }
}
