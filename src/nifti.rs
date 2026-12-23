use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};

use crate::seg::{fallback_segment_rgba, rgb_to_dicom_cielab, SEGMENTATION_STORAGE_UID};
use crate::store::SeriesSummary;

pub const NIFTI_HEADER_SIZE: usize = 348;
pub const NIFTI_VOX_OFFSET: usize = 352;
pub const MAX_NIFTI_DECOMPRESSED_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_NIFTI_VOXELS: usize = 64 * 1024 * 1024;

pub const DT_UINT8: i16 = 2;
pub const DT_INT16: i16 = 4;
pub const DT_INT32: i16 = 8;
pub const DT_FLOAT32: i16 = 16;
pub const DT_UINT16: i16 = 512;

static NEXT_SEG_UID_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, thiserror::Error)]
pub enum NiftiError {
    #[error("invalid NIfTI volume: {0}")]
    Invalid(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("dicom write error: {0}")]
    DicomWrite(Box<dicom_object::WriteError>),
    #[error("dicom meta error: {0}")]
    DicomMeta(#[from] dicom_object::meta::Error),
    #[error("with_meta error: {0}")]
    DicomWithMeta(#[from] dicom_object::WithMetaError),
}

impl From<dicom_object::WriteError> for NiftiError {
    fn from(err: dicom_object::WriteError) -> Self {
        Self::DicomWrite(Box::new(err))
    }
}

#[derive(Debug, Clone)]
pub struct NiftiSliceInput {
    pub sop_instance_uid: String,
    pub sop_class_uid: String,
    pub rows: i32,
    pub columns: i32,
    pub samples_per_pixel: i32,
    pub bits_allocated: i32,
    pub pixel_representation: i32,
    pub rescale_slope: f64,
    pub rescale_intercept: f64,
    pub pixel_spacing_row_mm: f64,
    pub pixel_spacing_col_mm: f64,
    pub slice_thickness: f64,
    pub ipp: [f64; 3],
    pub iop: [f64; 6],
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NiftiGeometry {
    pub dims: [usize; 3],
    pub pixdim: [f32; 3],
    pub qfac: f32,
    pub quatern: [f32; 3],
    pub qoffset: [f32; 3],
    pub srow_x: [f32; 4],
    pub srow_y: [f32; 4],
    pub srow_z: [f32; 4],
}

#[derive(Debug, Clone)]
pub struct DecodedNiftiVolume {
    pub dims: [usize; 3],
    pub pixdim: [f32; 3],
    pub datatype: i16,
    pub scl_slope: f32,
    pub scl_inter: f32,
    pub srow_x: [f32; 4],
    pub srow_y: [f32; 4],
    pub srow_z: [f32; 4],
    pub voxels_f32: Vec<f32>,
}

#[derive(Debug, Clone, Default)]
pub struct NiftiSegImportOptions {
    pub series_description: Option<String>,
    pub labels: BTreeMap<u16, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NiftiSegImportResult {
    pub seg_series_instance_uid: String,
    pub seg_sop_instance_uid: String,
    pub referenced_series_uid: String,
    pub series_description: String,
    pub segments_created: usize,
    pub seg_frames_written: usize,
}

fn norm3(v: [f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

fn normalize3(v: [f64; 3], fallback: [f64; 3]) -> [f64; 3] {
    let n = norm3(v);
    if n.is_finite() && n > 1e-6 {
        [v[0] / n, v[1] / n, v[2] / n]
    } else {
        fallback
    }
}

fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn rotation_to_nifti_quaternion(r0: [f64; 3], r1: [f64; 3], mut r2: [f64; 3]) -> (f32, [f32; 3]) {
    let det = r0[0] * (r1[1] * r2[2] - r2[1] * r1[2])
        - r1[0] * (r0[1] * r2[2] - r2[1] * r0[2])
        + r2[0] * (r0[1] * r1[2] - r1[1] * r0[2]);
    let qfac = if det < 0.0 {
        r2 = [-r2[0], -r2[1], -r2[2]];
        -1.0_f32
    } else {
        1.0_f32
    };

    // Standard NIfTI R -> (a, b, c, d) quaternion extraction with a >= 0
    let r11 = r0[0];
    let r12 = r1[0];
    let r13 = r2[0];
    let r21 = r0[1];
    let r22 = r1[1];
    let r23 = r2[1];
    let r31 = r0[2];
    let r32 = r1[2];
    let r33 = r2[2];

    let trace = r11 + r22 + r33 + 1.0;
    let (a, mut b, mut c, mut d);
    if trace > 0.5 {
        a = 0.5 * trace.sqrt();
        b = 0.25 * (r32 - r23) / a;
        c = 0.25 * (r13 - r31) / a;
        d = 0.25 * (r21 - r12) / a;
    } else if r11 >= r22 && r11 >= r33 {
        let s = (1.0 + r11 - r22 - r33).max(1e-12).sqrt();
        b = 0.5 * s;
        a = 0.25 * (r32 - r23) / b;
        c = 0.25 * (r12 + r21) / b;
        d = 0.25 * (r13 + r31) / b;
    } else if r22 >= r11 && r22 >= r33 {
        let s = (1.0 + r22 - r11 - r33).max(1e-12).sqrt();
        c = 0.5 * s;
        a = 0.25 * (r13 - r31) / c;
        b = 0.25 * (r12 + r21) / c;
        d = 0.25 * (r23 + r32) / c;
    } else {
        let s = (1.0 + r33 - r11 - r22).max(1e-12).sqrt();
        d = 0.5 * s;
        a = 0.25 * (r21 - r12) / d;
        b = 0.25 * (r13 + r31) / d;
        c = 0.25 * (r23 + r32) / d;
    }

    if a < 0.0 {
        b = -b;
        c = -c;
        d = -d;
    }

    (qfac, [b as f32, c as f32, d as f32])
}

/// Computes the NIfTI-1 RAS affine (`srow_*`) and quaternion (`qform`) from ordered DICOM slices.
pub fn compute_ras_affine(slices: &[NiftiSliceInput]) -> Result<NiftiGeometry, NiftiError> {
    let first = slices
        .first()
        .ok_or_else(|| NiftiError::Invalid("at least one slice is required".to_string()))?;
    let nx = usize::try_from(first.columns)
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| NiftiError::Invalid(format!("invalid columns: {}", first.columns)))?;
    let ny = usize::try_from(first.rows)
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| NiftiError::Invalid(format!("invalid rows: {}", first.rows)))?;
    let nz = slices.len();

    let row_dir = normalize3([first.iop[0], first.iop[1], first.iop[2]], [1.0, 0.0, 0.0]);
    let col_dir = normalize3([first.iop[3], first.iop[4], first.iop[5]], [0.0, 1.0, 0.0]);
    let normal_dir = normalize3(cross3(row_dir, col_dir), [0.0, 0.0, 1.0]);

    let dx = if first.pixel_spacing_col_mm.is_finite() && first.pixel_spacing_col_mm > 0.0 {
        first.pixel_spacing_col_mm
    } else {
        1.0
    };
    let dy = if first.pixel_spacing_row_mm.is_finite() && first.pixel_spacing_row_mm > 0.0 {
        first.pixel_spacing_row_mm
    } else {
        1.0
    };
    let dz_fallback = if first.slice_thickness.is_finite() && first.slice_thickness > 0.0 {
        first.slice_thickness
    } else {
        1.0
    };

    let col0_lps = [row_dir[0] * dx, row_dir[1] * dx, row_dir[2] * dx];
    let col1_lps = [col_dir[0] * dy, col_dir[1] * dy, col_dir[2] * dy];
    let col2_lps = if nz > 1 {
        let last = &slices[nz - 1];
        let step = [
            (last.ipp[0] - first.ipp[0]) / ((nz - 1) as f64),
            (last.ipp[1] - first.ipp[1]) / ((nz - 1) as f64),
            (last.ipp[2] - first.ipp[2]) / ((nz - 1) as f64),
        ];
        if norm3(step) > 1e-6 && step.iter().all(|v| v.is_finite()) {
            step
        } else {
            [
                normal_dir[0] * dz_fallback,
                normal_dir[1] * dz_fallback,
                normal_dir[2] * dz_fallback,
            ]
        }
    } else {
        [
            normal_dir[0] * dz_fallback,
            normal_dir[1] * dz_fallback,
            normal_dir[2] * dz_fallback,
        ]
    };

    let dz = norm3(col2_lps).max(1e-6);

    // Convert DICOM LPS -> NIfTI RAS by negating X and Y axes.
    let col0_ras = [-col0_lps[0], -col0_lps[1], col0_lps[2]];
    let col1_ras = [-col1_lps[0], -col1_lps[1], col1_lps[2]];
    let col2_ras = [-col2_lps[0], -col2_lps[1], col2_lps[2]];
    let origin_ras = [-first.ipp[0], -first.ipp[1], first.ipp[2]];

    let srow_x = [
        col0_ras[0] as f32,
        col1_ras[0] as f32,
        col2_ras[0] as f32,
        origin_ras[0] as f32,
    ];
    let srow_y = [
        col0_ras[1] as f32,
        col1_ras[1] as f32,
        col2_ras[1] as f32,
        origin_ras[1] as f32,
    ];
    let srow_z = [
        col0_ras[2] as f32,
        col1_ras[2] as f32,
        col2_ras[2] as f32,
        origin_ras[2] as f32,
    ];

    let u0 = normalize3(col0_ras, [-1.0, 0.0, 0.0]);
    let u1 = normalize3(col1_ras, [0.0, -1.0, 0.0]);
    let u2 = normalize3(col2_ras, [0.0, 0.0, 1.0]);
    let (qfac, quatern) = rotation_to_nifti_quaternion(u0, u1, u2);

    Ok(NiftiGeometry {
        dims: [nx, ny, nz],
        pixdim: [dx as f32, dy as f32, dz as f32],
        qfac,
        quatern,
        qoffset: [origin_ras[0] as f32, origin_ras[1] as f32, origin_ras[2] as f32],
        srow_x,
        srow_y,
        srow_z,
    })
}

fn write_f32_slice(buf: &mut [u8], offset: usize, vals: &[f32]) {
    for (idx, val) in vals.iter().enumerate() {
        let start = offset + idx * 4;
        buf[start..start + 4].copy_from_slice(&val.to_le_bytes());
    }
}

fn write_i16_slice(buf: &mut [u8], offset: usize, vals: &[i16]) {
    for (idx, val) in vals.iter().enumerate() {
        let start = offset + idx * 2;
        buf[start..start + 2].copy_from_slice(&val.to_le_bytes());
    }
}

fn build_nifti1_header(
    geom: &NiftiGeometry,
    datatype: i16,
    bitpix: i16,
    scl_slope: f32,
    scl_inter: f32,
) -> Result<[u8; NIFTI_VOX_OFFSET], NiftiError> {
    let nx = i16::try_from(geom.dims[0])
        .map_err(|_| NiftiError::Invalid(format!("columns exceed i16 max: {}", geom.dims[0])))?;
    let ny = i16::try_from(geom.dims[1])
        .map_err(|_| NiftiError::Invalid(format!("rows exceed i16 max: {}", geom.dims[1])))?;
    let nz = i16::try_from(geom.dims[2])
        .map_err(|_| NiftiError::Invalid(format!("slices exceed i16 max: {}", geom.dims[2])))?;

    let mut hdr = [0u8; NIFTI_VOX_OFFSET];
    hdr[0..4].copy_from_slice(&(NIFTI_HEADER_SIZE as i32).to_le_bytes());
    write_i16_slice(&mut hdr, 40, &[3, nx, ny, nz, 1, 1, 1, 1]);
    hdr[70..72].copy_from_slice(&datatype.to_le_bytes());
    hdr[72..74].copy_from_slice(&bitpix.to_le_bytes());
    write_f32_slice(
        &mut hdr,
        76,
        &[
            geom.qfac,
            geom.pixdim[0],
            geom.pixdim[1],
            geom.pixdim[2],
            0.0,
            0.0,
            0.0,
            0.0,
        ],
    );
    hdr[108..112].copy_from_slice(&(NIFTI_VOX_OFFSET as f32).to_le_bytes());
    hdr[112..116].copy_from_slice(&scl_slope.to_le_bytes());
    hdr[116..120].copy_from_slice(&scl_inter.to_le_bytes());
    hdr[123] = 2; // NIFTI_UNITS_MM

    let descrip = b"Tomo NIfTI-1";
    hdr[148..148 + descrip.len()].copy_from_slice(descrip);

    hdr[252..254].copy_from_slice(&1i16.to_le_bytes()); // qform_code = 1 (scanner anat)
    hdr[254..256].copy_from_slice(&1i16.to_le_bytes()); // sform_code = 1 (scanner anat)
    write_f32_slice(&mut hdr, 256, &geom.quatern);
    write_f32_slice(&mut hdr, 268, &geom.qoffset);
    write_f32_slice(&mut hdr, 280, &geom.srow_x);
    write_f32_slice(&mut hdr, 296, &geom.srow_y);
    write_f32_slice(&mut hdr, 312, &geom.srow_z);
    hdr[344..348].copy_from_slice(b"n+1\0");
    // 348..352 remains [0, 0, 0, 0] extender
    Ok(hdr)
}

fn expected_slice_byte_len(slice: &NiftiSliceInput) -> Result<usize, NiftiError> {
    let rows = usize::try_from(slice.rows)
        .map_err(|_| NiftiError::Invalid(format!("invalid rows: {}", slice.rows)))?;
    let cols = usize::try_from(slice.columns)
        .map_err(|_| NiftiError::Invalid(format!("invalid columns: {}", slice.columns)))?;
    let bytes_per_sample = match slice.bits_allocated {
        8 => 1usize,
        16 => 2usize,
        other => {
            return Err(NiftiError::Invalid(format!(
                "unsupported bits_allocated={other} for NIfTI export (expected 8 or 16)"
            )))
        }
    };
    rows.checked_mul(cols)
        .and_then(|px| px.checked_mul(bytes_per_sample))
        .ok_or_else(|| NiftiError::Invalid("slice byte size overflow".to_string()))
}

pub fn slice_to_rescaled_f32(slice: &NiftiSliceInput) -> Result<Vec<f32>, NiftiError> {
    let expected = expected_slice_byte_len(slice)?;
    if slice.bytes.len() < expected {
        return Err(NiftiError::Invalid(format!(
            "truncated pixel buffer for {}: got {} bytes, need {expected}",
            slice.sop_instance_uid,
            slice.bytes.len()
        )));
    }
    let px_count = (slice.rows as usize) * (slice.columns as usize);
    let slope = if slice.rescale_slope.is_finite() && slice.rescale_slope != 0.0 {
        slice.rescale_slope
    } else {
        1.0
    };
    let intercept = if slice.rescale_intercept.is_finite() {
        slice.rescale_intercept
    } else {
        0.0
    };

    let mut out = Vec::with_capacity(px_count);
    match slice.bits_allocated {
        8 => {
            for &b in &slice.bytes[..px_count] {
                let raw = if slice.pixel_representation == 1 {
                    f64::from(b as i8)
                } else {
                    f64::from(b)
                };
                out.push((raw * slope + intercept) as f32);
            }
        }
        16 => {
            for i in 0..px_count {
                let bits = u16::from_le_bytes([slice.bytes[i * 2], slice.bytes[i * 2 + 1]]);
                let raw = if slice.pixel_representation == 1 {
                    f64::from(bits as i16)
                } else {
                    f64::from(bits)
                };
                out.push((raw * slope + intercept) as f32);
            }
        }
        other => {
            return Err(NiftiError::Invalid(format!(
                "unsupported bits_allocated={other}"
            )))
        }
    }
    Ok(out)
}

/// Encodes ordered grayscale DICOM slices into a NIfTI-1 (`.nii` or `.nii.gz`) binary volume.
pub fn encode_nifti_volume(slices: &[NiftiSliceInput], gzip: bool) -> Result<Vec<u8>, NiftiError> {
    if slices.is_empty() {
        return Err(NiftiError::Invalid(
            "cannot export NIfTI volume from zero frames".to_string(),
        ));
    }

    let first = &slices[0];
    if first.samples_per_pixel != 1 {
        return Err(NiftiError::Invalid(format!(
            "NIfTI export requires single-channel grayscale pixels (got samples_per_pixel={})",
            first.samples_per_pixel
        )));
    }

    let geom = compute_ras_affine(slices)?;
    let slice_pixels = geom.dims[0]
        .checked_mul(geom.dims[1])
        .ok_or_else(|| NiftiError::Invalid("frame dimensions overflow".to_string()))?;
    let total_voxels = slice_pixels
        .checked_mul(geom.dims[2])
        .ok_or_else(|| NiftiError::Invalid("volume dimensions overflow".to_string()))?;
    if total_voxels > MAX_NIFTI_VOXELS {
        return Err(NiftiError::Invalid(format!(
            "volume voxel count {total_voxels} exceeds limit ({MAX_NIFTI_VOXELS})"
        )));
    }

    let mut homogeneous_native = true;
    for s in slices {
        if s.samples_per_pixel != 1 {
            return Err(NiftiError::Invalid(format!(
                "mixed samples_per_pixel={} in series",
                s.samples_per_pixel
            )));
        }
        if s.rows != first.rows || s.columns != first.columns {
            return Err(NiftiError::Invalid(format!(
                "inconsistent frame geometry: expected {}x{}, got {}x{}",
                first.columns, first.rows, s.columns, s.rows
            )));
        }
        let expected = expected_slice_byte_len(s)?;
        if s.bytes.len() < expected {
            return Err(NiftiError::Invalid(format!(
                "truncated pixel buffer for {}: got {} bytes, need {expected}",
                s.sop_instance_uid,
                s.bytes.len()
            )));
        }
        if s.bits_allocated != first.bits_allocated
            || s.pixel_representation != first.pixel_representation
            || (s.rescale_slope - first.rescale_slope).abs() > 1e-6
            || (s.rescale_intercept - first.rescale_intercept).abs() > 1e-6
        {
            homogeneous_native = false;
        }
    }

    let (datatype, bitpix, scl_slope, scl_inter) = if homogeneous_native {
        let slope = if first.rescale_slope.is_finite() && first.rescale_slope != 0.0 {
            first.rescale_slope as f32
        } else {
            1.0
        };
        let inter = if first.rescale_intercept.is_finite() {
            first.rescale_intercept as f32
        } else {
            0.0
        };
        match (first.bits_allocated, first.pixel_representation) {
            (8, 0) => (DT_UINT8, 8, slope, inter),
            (16, 1) => (DT_INT16, 16, slope, inter),
            (16, 0) => (DT_UINT16, 16, slope, inter),
            _ => (DT_FLOAT32, 32, 1.0, 0.0),
        }
    } else {
        (DT_FLOAT32, 32, 1.0, 0.0)
    };

    let hdr = build_nifti1_header(&geom, datatype, bitpix, scl_slope, scl_inter)?;
    let bytes_per_voxel = usize::try_from(bitpix / 8).unwrap_or(4);
    let payload_len = total_voxels
        .checked_mul(bytes_per_voxel)
        .ok_or_else(|| NiftiError::Invalid("NIfTI payload size overflow".to_string()))?;

    let mut raw = Vec::with_capacity(NIFTI_VOX_OFFSET + payload_len);
    raw.extend_from_slice(&hdr);

    if datatype != DT_FLOAT32 {
        let slice_bytes = slice_pixels * bytes_per_voxel;
        for s in slices {
            raw.extend_from_slice(&s.bytes[..slice_bytes]);
        }
    } else {
        for s in slices {
            for val in slice_to_rescaled_f32(s)? {
                raw.extend_from_slice(&val.to_le_bytes());
            }
        }
    }

    if gzip {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&raw)?;
        Ok(encoder.finish()?)
    } else {
        Ok(raw)
    }
}

fn read_i16(buf: &[u8], off: usize, big_endian: bool) -> i16 {
    let b = [buf[off], buf[off + 1]];
    if big_endian {
        i16::from_be_bytes(b)
    } else {
        i16::from_le_bytes(b)
    }
}

fn read_u16(buf: &[u8], off: usize, big_endian: bool) -> u16 {
    let b = [buf[off], buf[off + 1]];
    if big_endian {
        u16::from_be_bytes(b)
    } else {
        u16::from_le_bytes(b)
    }
}

fn read_i32(buf: &[u8], off: usize, big_endian: bool) -> i32 {
    let b = [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]];
    if big_endian {
        i32::from_be_bytes(b)
    } else {
        i32::from_le_bytes(b)
    }
}

fn read_f32(buf: &[u8], off: usize, big_endian: bool) -> f32 {
    let b = [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]];
    if big_endian {
        f32::from_be_bytes(b)
    } else {
        f32::from_le_bytes(b)
    }
}

fn decompress_if_gzip(raw: &[u8]) -> Result<Vec<u8>, NiftiError> {
    if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        let decoder = GzDecoder::new(Cursor::new(raw));
        let mut limited = decoder.take((MAX_NIFTI_DECOMPRESSED_BYTES as u64) + 1);
        let mut out = Vec::new();
        limited.read_to_end(&mut out)?;
        if out.len() > MAX_NIFTI_DECOMPRESSED_BYTES {
            return Err(NiftiError::Invalid(format!(
                "decompressed NIfTI stream exceeds {} MiB limit",
                MAX_NIFTI_DECOMPRESSED_BYTES / (1024 * 1024)
            )));
        }
        Ok(out)
    } else {
        if raw.len() > MAX_NIFTI_DECOMPRESSED_BYTES {
            return Err(NiftiError::Invalid(format!(
                "NIfTI payload exceeds {} MiB limit",
                MAX_NIFTI_DECOMPRESSED_BYTES / (1024 * 1024)
            )));
        }
        Ok(raw.to_vec())
    }
}

/// Decodes a NIfTI-1 (`.nii` or `.nii.gz`) binary volume into normalized `f32` voxels.
pub fn decode_nifti_volume(raw: &[u8]) -> Result<DecodedNiftiVolume, NiftiError> {
    let data = decompress_if_gzip(raw)?;
    if data.len() < NIFTI_HEADER_SIZE {
        return Err(NiftiError::Invalid(format!(
            "truncated NIfTI header: got {} bytes, need {NIFTI_HEADER_SIZE}",
            data.len()
        )));
    }

    let le_hdr = i32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let be_hdr = i32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    let big_endian = if le_hdr == NIFTI_HEADER_SIZE as i32 {
        false
    } else if be_hdr == NIFTI_HEADER_SIZE as i32 {
        true
    } else {
        return Err(NiftiError::Invalid(format!(
            "invalid NIfTI sizeof_hdr ({le_hdr} LE / {be_hdr} BE, expected {NIFTI_HEADER_SIZE})"
        )));
    };

    let ndim = read_i16(&data, 40, big_endian);
    if !(1..=7).contains(&ndim) {
        return Err(NiftiError::Invalid(format!("invalid NIfTI ndim={ndim}")));
    }

    let nx = usize::try_from(read_i16(&data, 42, big_endian))
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| NiftiError::Invalid("NIfTI dim[1] must be positive".to_string()))?;
    let ny = usize::try_from(read_i16(&data, 44, big_endian))
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| NiftiError::Invalid("NIfTI dim[2] must be positive".to_string()))?;
    let nz_raw = if ndim >= 3 {
        read_i16(&data, 46, big_endian)
    } else {
        1
    };
    let nz = usize::try_from(nz_raw.max(1))
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| NiftiError::Invalid("NIfTI dim[3] must be positive".to_string()))?;
    for extra_axis in 3..usize::from(ndim as u16) {
        let d = read_i16(&data, 42 + extra_axis * 2, big_endian);
        if d > 1 {
            return Err(NiftiError::Invalid(format!(
                "unsupported higher-dimensional NIfTI axis dim[{}]={d}",
                extra_axis + 1
            )));
        }
    }

    let total_voxels = nx
        .checked_mul(ny)
        .and_then(|v| v.checked_mul(nz))
        .ok_or_else(|| NiftiError::Invalid("NIfTI dimensions overflow".to_string()))?;
    if total_voxels > MAX_NIFTI_VOXELS {
        return Err(NiftiError::Invalid(format!(
            "NIfTI voxel count {total_voxels} exceeds limit ({MAX_NIFTI_VOXELS})"
        )));
    }

    let datatype = read_i16(&data, 70, big_endian);
    let pixdim = [
        read_f32(&data, 80, big_endian),
        read_f32(&data, 84, big_endian),
        read_f32(&data, 88, big_endian),
    ];

    let vox_offset_raw = read_f32(&data, 108, big_endian);
    let vox_offset = if vox_offset_raw.is_finite() && vox_offset_raw >= NIFTI_HEADER_SIZE as f32 {
        vox_offset_raw as usize
    } else {
        NIFTI_VOX_OFFSET
    };

    let scl_slope = read_f32(&data, 112, big_endian);
    let scl_inter = read_f32(&data, 116, big_endian);

    let srow_x = [
        read_f32(&data, 280, big_endian),
        read_f32(&data, 284, big_endian),
        read_f32(&data, 288, big_endian),
        read_f32(&data, 292, big_endian),
    ];
    let srow_y = [
        read_f32(&data, 296, big_endian),
        read_f32(&data, 300, big_endian),
        read_f32(&data, 304, big_endian),
        read_f32(&data, 308, big_endian),
    ];
    let srow_z = [
        read_f32(&data, 312, big_endian),
        read_f32(&data, 316, big_endian),
        read_f32(&data, 320, big_endian),
        read_f32(&data, 324, big_endian),
    ];

    let bytes_per_voxel = match datatype {
        DT_UINT8 => 1usize,
        DT_INT16 | DT_UINT16 => 2usize,
        DT_INT32 | DT_FLOAT32 => 4usize,
        other => {
            return Err(NiftiError::Invalid(format!(
                "unsupported NIfTI datatype={other} (supported: UINT8, INT16, UINT16, INT32, FLOAT32)"
            )))
        }
    };

    let expected_end = vox_offset
        .checked_add(
            total_voxels
                .checked_mul(bytes_per_voxel)
                .ok_or_else(|| NiftiError::Invalid("voxel byte length overflow".to_string()))?,
        )
        .ok_or_else(|| NiftiError::Invalid("vox_offset overflow".to_string()))?;

    if data.len() < expected_end {
        return Err(NiftiError::Invalid(format!(
            "truncated NIfTI voxel buffer: got {} bytes, need {expected_end}",
            data.len()
        )));
    }

    let payload = &data[vox_offset..expected_end];
    let mut voxels_f32 = Vec::with_capacity(total_voxels);
    match datatype {
        DT_UINT8 => {
            for &b in payload {
                voxels_f32.push(f32::from(b));
            }
        }
        DT_INT16 => {
            for i in 0..total_voxels {
                voxels_f32.push(f32::from(read_i16(payload, i * 2, big_endian)));
            }
        }
        DT_UINT16 => {
            for i in 0..total_voxels {
                voxels_f32.push(f32::from(read_u16(payload, i * 2, big_endian)));
            }
        }
        DT_INT32 => {
            for i in 0..total_voxels {
                voxels_f32.push(read_i32(payload, i * 4, big_endian) as f32);
            }
        }
        DT_FLOAT32 => {
            for i in 0..total_voxels {
                voxels_f32.push(read_f32(payload, i * 4, big_endian));
            }
        }
        _ => unreachable!(),
    }

    Ok(DecodedNiftiVolume {
        dims: [nx, ny, nz],
        pixdim,
        datatype,
        scl_slope,
        scl_inter,
        srow_x,
        srow_y,
        srow_z,
        voxels_f32,
    })
}

fn next_unique_uid(suffix: u64) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let seq = NEXT_SEG_UID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("2.25.{nanos}{seq}{suffix}")
}

fn put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: &str) {
    obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
}

fn put_u16(obj: &mut InMemDicomObject, tag: Tag, val: u16) {
    obj.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(val)));
}

fn put_u16_slice(obj: &mut InMemDicomObject, tag: Tag, vals: &[u16]) {
    obj.put_element(DataElement::new(
        tag,
        VR::US,
        PrimitiveValue::U16(vals.to_vec().into()),
    ));
}

/// Converts a NIfTI-1 segmentation mask aligned to `ref_slices` into a bit-packed Part-10 DICOM `SEG`.
pub fn build_dicom_seg_from_nifti_mask(
    mask: &DecodedNiftiVolume,
    ref_series: &SeriesSummary,
    ref_slices: &[NiftiSliceInput],
    opts: &NiftiSegImportOptions,
) -> Result<(Vec<u8>, NiftiSegImportResult), NiftiError> {
    let cols = usize::try_from(ref_series.columns)
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| NiftiError::Invalid("reference series has invalid columns".to_string()))?;
    let rows = usize::try_from(ref_series.rows)
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| NiftiError::Invalid("reference series has invalid rows".to_string()))?;
    let nz = ref_slices.len();

    if mask.dims != [cols, rows, nz] {
        return Err(NiftiError::Invalid(format!(
            "NIfTI mask dims {:?} do not match reference series dims [{cols}, {rows}, {nz}]",
            mask.dims
        )));
    }

    let slope = if mask.scl_slope.is_finite() && mask.scl_slope != 0.0 {
        f64::from(mask.scl_slope)
    } else {
        1.0
    };
    let inter = if mask.scl_inter.is_finite() {
        f64::from(mask.scl_inter)
    } else {
        0.0
    };

    let mut integer_voxels = Vec::with_capacity(mask.voxels_f32.len());
    let mut unique_labels = BTreeSet::<u16>::new();
    for &raw_val in &mask.voxels_f32 {
        if !raw_val.is_finite() {
            return Err(NiftiError::Invalid(
                "NIfTI mask contains non-finite NaN/Inf values".to_string(),
            ));
        }
        let scaled = (f64::from(raw_val) * slope + inter).round();
        if !(0.0..=255.0).contains(&scaled) {
            return Err(NiftiError::Invalid(format!(
                "NIfTI mask contains out-of-range label value {scaled} (expected discrete integer labels 0..=255)"
            )));
        }
        let label = scaled as u16;
        if label > 0 {
            unique_labels.insert(label);
        }
        integer_voxels.push(label);
    }

    if unique_labels.is_empty() {
        return Err(NiftiError::Invalid(
            "NIfTI mask contains no positive foreground labels (1..=255)".to_string(),
        ));
    }

    let slice_pixels = cols * rows;
    let labels_vec: Vec<u16> = unique_labels.into_iter().collect();

    // Re-index sparse segment numbers sequentially 1..=N while preserving custom label lookup.
    let mut segment_items = Vec::with_capacity(labels_vec.len());
    let mut frame_specs: Vec<(u16, u16, usize)> = Vec::new();
    for (seg_idx, &src_label) in labels_vec.iter().enumerate() {
        let seg_num = (seg_idx + 1) as u16;
        let label_name = opts
            .labels
            .get(&src_label)
            .cloned()
            .unwrap_or_else(|| format!("NIfTI Segment {src_label}"));
        let rgba = fallback_segment_rgba(seg_num);
        let mut seg_item = InMemDicomObject::new_empty();
        put_u16(&mut seg_item, tags::SEGMENT_NUMBER, seg_num);
        put_str(&mut seg_item, tags::SEGMENT_LABEL, VR::LO, &label_name);
        put_str(
            &mut seg_item,
            tags::SEGMENT_DESCRIPTION,
            VR::ST,
            &format!("Imported from NIfTI-1 mask label {src_label}"),
        );
        put_u16_slice(
            &mut seg_item,
            tags::RECOMMENDED_DISPLAY_CIE_LAB_VALUE,
            &rgb_to_dicom_cielab(rgba[0], rgba[1], rgba[2]),
        );
        segment_items.push(seg_item);

        for z_idx in 0..nz {
            let start = z_idx * slice_pixels;
            let end = start + slice_pixels;
            if integer_voxels[start..end].contains(&src_label) {
                frame_specs.push((seg_num, src_label, z_idx));
            }
        }
    }

    let seg_series_uid = next_unique_uid(1);
    let seg_sop_uid = next_unique_uid(2);
    let series_desc = opts
        .series_description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Imported NIfTI Segmentation")
        .to_string();

    let mut seg = InMemDicomObject::new_empty();
    put_str(&mut seg, tags::PATIENT_ID, VR::LO, &ref_series.patient_id);
    put_str(
        &mut seg,
        tags::PATIENT_NAME,
        VR::PN,
        &ref_series.patient_name,
    );
    put_str(
        &mut seg,
        tags::ACCESSION_NUMBER,
        VR::SH,
        &ref_series.accession_number,
    );
    put_str(&mut seg, tags::STUDY_DATE, VR::DA, &ref_series.study_date);
    put_str(
        &mut seg,
        tags::STUDY_DESCRIPTION,
        VR::LO,
        &ref_series.study_description,
    );
    put_str(
        &mut seg,
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        &ref_series.study_instance_uid,
    );
    put_str(&mut seg, tags::SERIES_INSTANCE_UID, VR::UI, &seg_series_uid);
    put_str(&mut seg, tags::MODALITY, VR::CS, "SEG");
    if !ref_series.body_part_examined.trim().is_empty() {
        put_str(
            &mut seg,
            tags::BODY_PART_EXAMINED,
            VR::CS,
            &ref_series.body_part_examined,
        );
    }
    put_str(
        &mut seg,
        tags::SERIES_NUMBER,
        VR::IS,
        &(ref_series.series_number.saturating_add(100)).to_string(),
    );
    put_str(&mut seg, tags::SERIES_DESCRIPTION, VR::LO, &series_desc);
    put_str(&mut seg, tags::INSTANCE_NUMBER, VR::IS, "1");
    put_str(&mut seg, tags::SEGMENTATION_TYPE, VR::CS, "BINARY");
    put_str(
        &mut seg,
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        "MONOCHROME2",
    );
    put_u16(&mut seg, tags::SAMPLES_PER_PIXEL, 1);
    put_u16(&mut seg, tags::ROWS, rows as u16);
    put_u16(&mut seg, tags::COLUMNS, cols as u16);
    put_u16(&mut seg, tags::BITS_ALLOCATED, 1);
    put_u16(&mut seg, tags::BITS_STORED, 1);
    put_u16(&mut seg, tags::HIGH_BIT, 0);
    put_u16(&mut seg, tags::PIXEL_REPRESENTATION, 0);
    put_str(
        &mut seg,
        tags::NUMBER_OF_FRAMES,
        VR::IS,
        &frame_specs.len().to_string(),
    );
    put_str(&mut seg, tags::SOP_CLASS_UID, VR::UI, SEGMENTATION_STORAGE_UID);
    put_str(&mut seg, tags::SOP_INSTANCE_UID, VR::UI, &seg_sop_uid);

    let mut ref_series_item = InMemDicomObject::new_empty();
    put_str(
        &mut ref_series_item,
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        &ref_series.series_instance_uid,
    );
    seg.put_element(DataElement::new(
        tags::REFERENCED_SERIES_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![ref_series_item], Length::UNDEFINED),
    ));
    seg.put_element(DataElement::new(
        tags::SEGMENT_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(segment_items, Length::UNDEFINED),
    ));

    let first_slice = &ref_slices[0];
    let mut shared_item = InMemDicomObject::new_empty();
    let mut plane_orient = InMemDicomObject::new_empty();
    put_str(
        &mut plane_orient,
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        &format!(
            "{:.6}\\{:.6}\\{:.6}\\{:.6}\\{:.6}\\{:.6}",
            first_slice.iop[0],
            first_slice.iop[1],
            first_slice.iop[2],
            first_slice.iop[3],
            first_slice.iop[4],
            first_slice.iop[5],
        ),
    );
    shared_item.put_element(DataElement::new(
        tags::PLANE_ORIENTATION_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![plane_orient], Length::UNDEFINED),
    ));
    let mut px_measures = InMemDicomObject::new_empty();
    put_str(
        &mut px_measures,
        tags::PIXEL_SPACING,
        VR::DS,
        &format!(
            "{:.6}\\{:.6}",
            first_slice.pixel_spacing_row_mm.max(0.001),
            first_slice.pixel_spacing_col_mm.max(0.001)
        ),
    );
    put_str(
        &mut px_measures,
        tags::SLICE_THICKNESS,
        VR::DS,
        &format!("{:.6}", first_slice.slice_thickness.max(0.001)),
    );
    shared_item.put_element(DataElement::new(
        tags::PIXEL_MEASURES_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![px_measures], Length::UNDEFINED),
    ));
    seg.put_element(DataElement::new(
        tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![shared_item], Length::UNDEFINED),
    ));

    let total_bits = frame_specs.len() * slice_pixels;
    let mut packed_pixels = vec![0u8; total_bits.div_ceil(8)];
    let mut bit_idx = 0usize;
    let mut per_frame_items = Vec::with_capacity(frame_specs.len());

    for &(seg_num, src_label, z_idx) in &frame_specs {
        let slice_meta = &ref_slices[z_idx];
        let start = z_idx * slice_pixels;
        for &vox in &integer_voxels[start..start + slice_pixels] {
            if vox == src_label {
                packed_pixels[bit_idx / 8] |= 1u8 << (bit_idx % 8);
            }
            bit_idx += 1;
        }

        let mut fg = InMemDicomObject::new_empty();
        let mut plane_pos = InMemDicomObject::new_empty();
        put_str(
            &mut plane_pos,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            &format!(
                "{:.4}\\{:.4}\\{:.4}",
                slice_meta.ipp[0], slice_meta.ipp[1], slice_meta.ipp[2]
            ),
        );
        fg.put_element(DataElement::new(
            tags::PLANE_POSITION_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![plane_pos], Length::UNDEFINED),
        ));

        let mut seg_id = InMemDicomObject::new_empty();
        put_u16(&mut seg_id, tags::REFERENCED_SEGMENT_NUMBER, seg_num);
        fg.put_element(DataElement::new(
            tags::SEGMENT_IDENTIFICATION_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![seg_id], Length::UNDEFINED),
        ));

        let mut src_img = InMemDicomObject::new_empty();
        let ref_sop_class = if slice_meta.sop_class_uid.trim().is_empty() {
            uids::SECONDARY_CAPTURE_IMAGE_STORAGE
        } else {
            slice_meta.sop_class_uid.as_str()
        };
        put_str(&mut src_img, tags::REFERENCED_SOP_CLASS_UID, VR::UI, ref_sop_class);
        put_str(
            &mut src_img,
            tags::REFERENCED_SOP_INSTANCE_UID,
            VR::UI,
            &slice_meta.sop_instance_uid,
        );
        let mut deriv = InMemDicomObject::new_empty();
        deriv.put_element(DataElement::new(
            tags::SOURCE_IMAGE_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![src_img], Length::UNDEFINED),
        ));
        fg.put_element(DataElement::new(
            tags::DERIVATION_IMAGE_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![deriv], Length::UNDEFINED),
        ));
        per_frame_items.push(fg);
    }

    seg.put_element(DataElement::new(
        tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(per_frame_items, Length::UNDEFINED),
    ));
    seg.put_element(DataElement::new(
        tags::PIXEL_DATA,
        VR::OB,
        PrimitiveValue::from(packed_pixels),
    ));

    let file_obj = seg.with_meta(
        FileMetaTableBuilder::new()
            .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
            .media_storage_sop_class_uid(SEGMENTATION_STORAGE_UID)
            .media_storage_sop_instance_uid(&seg_sop_uid),
    )?;
    let mut dcm_bytes = Vec::new();
    file_obj.write_all(&mut dcm_bytes)?;

    let result = NiftiSegImportResult {
        seg_series_instance_uid: seg_series_uid,
        seg_sop_instance_uid: seg_sop_uid,
        referenced_series_uid: ref_series.series_instance_uid.clone(),
        series_description: series_desc,
        segments_created: labels_vec.len(),
        seg_frames_written: frame_specs.len(),
    };
    Ok((dcm_bytes, result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_slices(bits: i32, rep: i32, slope: f64, inter: f64) -> Vec<NiftiSliceInput> {
        let mut slices = Vec::new();
        for z in 0..3 {
            let mut bytes = Vec::new();
            for y in 0..4 {
                for x in 0..4 {
                    let v = (z * 16 + y * 4 + x + 1) as i16;
                    if bits == 8 {
                        bytes.push(v as u8);
                    } else if rep == 1 {
                        bytes.extend_from_slice(&(v - 20).to_le_bytes());
                    } else {
                        bytes.extend_from_slice(&(v as u16).to_le_bytes());
                    }
                }
            }
            slices.push(NiftiSliceInput {
                sop_instance_uid: format!("1.2.3.{z}"),
                sop_class_uid: uids::CT_IMAGE_STORAGE.to_string(),
                rows: 4,
                columns: 4,
                samples_per_pixel: 1,
                bits_allocated: bits,
                pixel_representation: rep,
                rescale_slope: slope,
                rescale_intercept: inter,
                pixel_spacing_row_mm: 1.5,
                pixel_spacing_col_mm: 1.25,
                slice_thickness: 2.5,
                ipp: [-10.0, -20.0, -5.0 + (z as f64) * 2.5],
                iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                bytes,
            });
        }
        slices
    }

    #[test]
    fn nifti_roundtrip_int16_and_lps_to_ras_affine() {
        let slices = sample_slices(16, 1, 1.0, -1024.0);
        let nii_gz = encode_nifti_volume(&slices, true).expect("encode nii.gz");
        assert_eq!(&nii_gz[..2], &[0x1f, 0x8b]);

        let decoded = decode_nifti_volume(&nii_gz).expect("decode nii.gz");
        assert_eq!(decoded.dims, [4, 4, 3]);
        assert_eq!(decoded.datatype, DT_INT16);
        assert!((decoded.pixdim[0] - 1.25).abs() < 1e-4);
        assert!((decoded.pixdim[1] - 1.50).abs() < 1e-4);
        assert!((decoded.pixdim[2] - 2.50).abs() < 1e-4);
        assert!((decoded.scl_inter - (-1024.0)).abs() < 1e-3);
        // LPS (+1, +1, +1) -> RAS (-1, -1, +1) and origin (-10, -20, -5) -> (+10, +20, -5)
        assert_eq!(decoded.srow_x, [-1.25, 0.0, 0.0, 10.0]);
        assert_eq!(decoded.srow_y, [0.0, -1.5, 0.0, 20.0]);
        assert_eq!(decoded.srow_z, [0.0, 0.0, 2.5, -5.0]);
        assert_eq!(decoded.voxels_f32.len(), 48);
        assert_eq!(decoded.voxels_f32[0], -19.0);
    }

    #[test]
    fn nifti_mixed_rescale_falls_back_to_float32() {
        let mut slices = sample_slices(16, 0, 1.0, 0.0);
        slices[1].rescale_intercept = 100.0;
        let nii = encode_nifti_volume(&slices, false).expect("encode uncompressed nii");
        let decoded = decode_nifti_volume(&nii).expect("decode nii");
        assert_eq!(decoded.datatype, DT_FLOAT32);
        assert_eq!(decoded.voxels_f32[0], 1.0);
        assert_eq!(decoded.voxels_f32[16], 117.0);
    }

    #[test]
    fn nifti_seg_build_packs_multiple_labels() {
        let slices = sample_slices(8, 0, 1.0, 0.0);
        let ref_series = SeriesSummary {
            study_instance_uid: "1.2.3".to_string(),
            series_instance_uid: "1.2.3.1".to_string(),
            patient_id: "PAT-1".to_string(),
            patient_name: "Doe^Jane".to_string(),
            accession_number: "ACC-1".to_string(),
            study_date: "20261206".to_string(),
            study_description: "CT Chest".to_string(),
            modality: "CT".to_string(),
            body_part_examined: "CHEST".to_string(),
            series_number: 1,
            series_description: "Axial CT".to_string(),
            instance_count: 3,
            frame_count: 3,
            rows: 4,
            columns: 4,
            spacing_x_mm: 1.25,
            spacing_y_mm: 1.5,
            spacing_z_mm: 2.5,
            window_center_default: 40.0,
            window_width_default: 400.0,
            is_volumetric: true,
            sr_text: String::new(),
            cohort_tags: vec![],
            thumbnail_url: None,
            score: None,
            ..Default::default()
        };
        let mut voxels = vec![0.0_f32; 48];
        voxels[0] = 1.0; // slice 0 -> segment label 1
        voxels[17] = 2.0; // slice 1 -> segment label 2
        voxels[33] = 2.0; // slice 2 -> segment label 2
        let mask = DecodedNiftiVolume {
            dims: [4, 4, 3],
            pixdim: [1.25, 1.5, 2.5],
            datatype: DT_UINT8,
            scl_slope: 1.0,
            scl_inter: 0.0,
            srow_x: [-1.25, 0.0, 0.0, 10.0],
            srow_y: [0.0, -1.5, 0.0, 20.0],
            srow_z: [0.0, 0.0, 2.5, -5.0],
            voxels_f32: voxels,
        };
        let mut labels = BTreeMap::new();
        labels.insert(1, "Solid Core".to_string());
        labels.insert(2, "GGO Halo".to_string());
        let (dcm_bytes, res) = build_dicom_seg_from_nifti_mask(
            &mask,
            &ref_series,
            &slices,
            &NiftiSegImportOptions {
                series_description: Some("MONAI TotalSegmentator".to_string()),
                labels,
            },
        )
        .expect("build DICOM SEG");
        assert_eq!(res.segments_created, 2);
        assert_eq!(res.seg_frames_written, 3);
        let parsed = crate::dicom_ingest::parse_dicom_instances(&[bytes::Bytes::from(dcm_bytes)])
            .expect("parse generated SEG");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].series.modality, "SEG");
        assert_eq!(parsed[0].frames.len(), 3);
    }
}
