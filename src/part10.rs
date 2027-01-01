use std::cmp::Ordering;
use std::collections::BTreeMap;

use dicom_core::header::Header;
use dicom_core::value::PixelFragmentSequence;
use dicom_core::{DataElement, Length, PrimitiveValue, VR};
use dicom_dictionary_std::tags;
use dicom_object::{FileDicomObject, FileMetaTableBuilder, InMemDicomObject};

use crate::codecs::{
    encode_rle_lossless_frame, split_quoted_aware, unquote, TS_DEFLATED_EXPLICIT_VR_LE,
    TS_EXPLICIT_VR_LE, TS_IMPLICIT_VR_LE, TS_RLE_LOSSLESS,
};
use crate::dimse::{IMPL_CLASS_UID, IMPL_VERSION_NAME};
use crate::encapsulated_pdf::{
    ENCAPSULATED_PDF_SOP_CLASS_UID, PDF_MIME_TYPE, TAG_ENCAPSULATED_DOCUMENT,
    TAG_ENCAPSULATED_DOCUMENT_LENGTH, TAG_MIME_TYPE_OF_ENCAPSULATED_DOCUMENT,
};

pub const SUPPORTED_WADO_INSTANCE_TRANSFER_SYNTAXES: &[&str] = &[
    TS_EXPLICIT_VR_LE,
    TS_IMPLICIT_VR_LE,
    TS_DEFLATED_EXPLICIT_VR_LE,
    TS_RLE_LOSSLESS,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part10TransferSyntax {
    ExplicitVrLittleEndian,
    ImplicitVrLittleEndian,
    DeflatedExplicitVrLittleEndian,
    RleLossless,
}

impl Part10TransferSyntax {
    pub fn uid(self) -> &'static str {
        match self {
            Self::ExplicitVrLittleEndian => TS_EXPLICIT_VR_LE,
            Self::ImplicitVrLittleEndian => TS_IMPLICIT_VR_LE,
            Self::DeflatedExplicitVrLittleEndian => TS_DEFLATED_EXPLICIT_VR_LE,
            Self::RleLossless => TS_RLE_LOSSLESS,
        }
    }

    pub fn from_uid(uid: &str) -> Option<Self> {
        match uid.trim() {
            TS_EXPLICIT_VR_LE => Some(Self::ExplicitVrLittleEndian),
            TS_IMPLICIT_VR_LE => Some(Self::ImplicitVrLittleEndian),
            TS_DEFLATED_EXPLICIT_VR_LE => Some(Self::DeflatedExplicitVrLittleEndian),
            TS_RLE_LOSSLESS => Some(Self::RleLossless),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct InstanceReconstructionInput {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
    pub dicom_json_header: String,
    pub rows: i32,
    pub columns: i32,
    pub samples_per_pixel: i32,
    pub bits_allocated: i32,
    pub frames: Vec<Vec<u8>>,
}

/// Rebuilds a complete DICOM `FileDicomObject` from stored `dicom_json_header` metadata and decoded frame blobs.
pub fn build_dicom_object_from_stored(
    input: &InstanceReconstructionInput,
    syntax: Part10TransferSyntax,
) -> Result<FileDicomObject<InMemDicomObject>, String> {
    let mut obj: InMemDicomObject = dicom_json::from_str(&input.dicom_json_header)
        .map_err(|e| format!("failed parsing stored dicom_json_header: {e}"))?;

    // Group 0002 belongs exclusively in the PS3.10 File Meta Information table.
    obj.retain(|elem| elem.tag().0 != 0x0002);
    obj.remove_element(tags::PIXEL_DATA);

    let sop_class = if !input.sop_class_uid.trim().is_empty() {
        input.sop_class_uid.trim().to_string()
    } else {
        obj.element_opt(tags::SOP_CLASS_UID)
            .ok()
            .flatten()
            .and_then(|e| e.to_str().ok())
            .map(|s| s.trim().trim_end_matches('\0').to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing SOPClassUID for Part-10 reconstruction".to_string())?
    };

    let sop_inst = if !input.sop_instance_uid.trim().is_empty() {
        input.sop_instance_uid.trim().to_string()
    } else {
        obj.element_opt(tags::SOP_INSTANCE_UID)
            .ok()
            .flatten()
            .and_then(|e| e.to_str().ok())
            .map(|s| s.trim().trim_end_matches('\0').to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing SOPInstanceUID for Part-10 reconstruction".to_string())?
    };

    obj.put_element(DataElement::new(
        tags::SOP_CLASS_UID,
        VR::UI,
        PrimitiveValue::from(sop_class.as_str()),
    ));
    obj.put_element(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(sop_inst.as_str()),
    ));

    if input.frames.len() > 1 {
        obj.put_element(DataElement::new(
            tags::NUMBER_OF_FRAMES,
            VR::IS,
            PrimitiveValue::from(input.frames.len().to_string()),
        ));
    }

    if sop_class == ENCAPSULATED_PDF_SOP_CLASS_UID {
        let raw = input.frames.first().cloned().unwrap_or_default();
        obj.put_element(DataElement::new(
            TAG_MIME_TYPE_OF_ENCAPSULATED_DOCUMENT,
            VR::LO,
            PrimitiveValue::from(PDF_MIME_TYPE),
        ));
        if let Ok(len_u32) = u32::try_from(raw.len()) {
            obj.put_element(DataElement::new(
                TAG_ENCAPSULATED_DOCUMENT_LENGTH,
                VR::UL,
                PrimitiveValue::from(len_u32),
            ));
        }
        let mut padded = raw;
        if padded.len() % 2 == 1 {
            padded.push(0x00);
        }
        obj.put_element(DataElement::new(
            TAG_ENCAPSULATED_DOCUMENT,
            VR::OB,
            PrimitiveValue::U8(padded.into()),
        ));
    } else if !input.frames.is_empty() {
        let rows = usize::try_from(input.rows)
            .ok()
            .filter(|&r| r > 0)
            .ok_or_else(|| format!("invalid Rows for Part-10 reconstruction: {}", input.rows))?;
        let cols = usize::try_from(input.columns)
            .ok()
            .filter(|&c| c > 0)
            .ok_or_else(|| {
                format!(
                    "invalid Columns for Part-10 reconstruction: {}",
                    input.columns
                )
            })?;
        let spp = usize::try_from(input.samples_per_pixel)
            .ok()
            .filter(|&s| s > 0)
            .ok_or_else(|| {
                format!(
                    "invalid SamplesPerPixel for Part-10 reconstruction: {}",
                    input.samples_per_pixel
                )
            })?;
        let bits = usize::try_from(input.bits_allocated)
            .ok()
            .filter(|&b| b > 0)
            .ok_or_else(|| {
                format!(
                    "invalid BitsAllocated for Part-10 reconstruction: {}",
                    input.bits_allocated
                )
            })?;

        match syntax {
            Part10TransferSyntax::RleLossless => {
                let mut fragments = Vec::with_capacity(input.frames.len());
                for frame in &input.frames {
                    let mut encoded = encode_rle_lossless_frame(frame, rows, cols, spp, bits)?;
                    if encoded.len() % 2 == 1 {
                        encoded.push(0x00);
                    }
                    fragments.push(encoded);
                }
                let mut offset_table = Vec::new();
                if fragments.len() > 1 {
                    offset_table.reserve(fragments.len());
                    let mut offset: u32 = 0;
                    for frag in &fragments {
                        offset_table.push(offset);
                        let item_bytes = u32::try_from(frag.len().saturating_add(8))
                            .map_err(|_| "RLE fragment exceeds u32 offset table".to_string())?;
                        offset = offset
                            .checked_add(item_bytes)
                            .ok_or_else(|| "RLE offset table overflow".to_string())?;
                    }
                }
                obj.put_element(DataElement::new_with_len(
                    tags::PIXEL_DATA,
                    VR::OB,
                    Length::UNDEFINED,
                    PixelFragmentSequence::new(offset_table, fragments),
                ));
            }
            Part10TransferSyntax::ExplicitVrLittleEndian
            | Part10TransferSyntax::ImplicitVrLittleEndian
            | Part10TransferSyntax::DeflatedExplicitVrLittleEndian => {
                let is_binary_seg = sop_class == crate::seg::SEGMENTATION_STORAGE_UID
                    && bits == 8
                    && obj
                        .element_opt(tags::SEGMENTATION_TYPE)
                        .ok()
                        .flatten()
                        .and_then(|e| e.to_str().ok())
                        .is_some_and(|s| s.trim().trim_end_matches('\0').eq_ignore_ascii_case("BINARY"));
                let frame_pixels = rows.checked_mul(cols);
                let can_repack_1bit = is_binary_seg
                    && frame_pixels.is_some_and(|fp| input.frames.iter().all(|f| f.len() == fp));

                if can_repack_1bit {
                    let fp = frame_pixels.unwrap();
                    let total_bits = input.frames.len() * fp;
                    let mut packed = vec![0u8; total_bits.div_ceil(8)];
                    let mut bit_idx = 0usize;
                    for frame in &input.frames {
                        for &px in frame {
                            if px != 0 {
                                packed[bit_idx / 8] |= 1u8 << (bit_idx % 8);
                            }
                            bit_idx += 1;
                        }
                    }
                    if packed.len() % 2 == 1 {
                        packed.push(0x00);
                    }
                    obj.put_element(DataElement::new(
                        tags::BITS_ALLOCATED,
                        VR::US,
                        PrimitiveValue::from(1u16),
                    ));
                    obj.put_element(DataElement::new(
                        tags::BITS_STORED,
                        VR::US,
                        PrimitiveValue::from(1u16),
                    ));
                    obj.put_element(DataElement::new(
                        tags::HIGH_BIT,
                        VR::US,
                        PrimitiveValue::from(0u16),
                    ));
                    obj.put_element(DataElement::new(
                        tags::PIXEL_REPRESENTATION,
                        VR::US,
                        PrimitiveValue::from(0u16),
                    ));
                    obj.put_element(DataElement::new(
                        tags::PIXEL_DATA,
                        VR::OB,
                        PrimitiveValue::U8(packed.into()),
                    ));
                } else {
                    let total_bytes: usize = input.frames.iter().map(Vec::len).sum();
                    let mut raw_pixels = Vec::with_capacity(total_bytes + 1);
                    for frame in &input.frames {
                        raw_pixels.extend_from_slice(frame);
                    }
                    if raw_pixels.len() % 2 == 1 {
                        raw_pixels.push(0x00);
                    }
                    if bits > 8 {
                        let word_count = raw_pixels.len() / 2;
                        let mut words = Vec::with_capacity(word_count);
                        for i in 0..word_count {
                            words.push(u16::from_le_bytes([
                                raw_pixels[2 * i],
                                raw_pixels[2 * i + 1],
                            ]));
                        }
                        obj.put_element(DataElement::new(
                            tags::PIXEL_DATA,
                            VR::OW,
                            PrimitiveValue::U16(words.into()),
                        ));
                    } else {
                        obj.put_element(DataElement::new(
                            tags::PIXEL_DATA,
                            VR::OB,
                            PrimitiveValue::U8(raw_pixels.into()),
                        ));
                    }
                }
            }
        }
    }

    obj.with_meta(
        FileMetaTableBuilder::new()
            .transfer_syntax(syntax.uid())
            .media_storage_sop_class_uid(&sop_class)
            .media_storage_sop_instance_uid(&sop_inst)
            .implementation_class_uid(IMPL_CLASS_UID)
            .implementation_version_name(IMPL_VERSION_NAME),
    )
    .map_err(|e| format!("failed attaching DICOM file meta table: {e}"))
}

/// Encodes a stored DICOM instance into PS3.10 bytes (`128`-byte preamble + `DICM` + Group `0002` + dataset).
pub fn encode_reconstructed_part10(
    input: &InstanceReconstructionInput,
    syntax: Part10TransferSyntax,
) -> Result<Vec<u8>, String> {
    let file_obj = build_dicom_object_from_stored(input, syntax)?;
    let mut out = Vec::new();
    file_obj
        .write_all(&mut out)
        .map_err(|e| format!("failed encoding DICOM Part-10 object: {e}"))?;
    Ok(out)
}

/// Encodes a stored DICOM instance into PS3.10 bytes, optionally applying deterministic PS3.15
/// de-identification, and returns `(bytes, study_uid, series_uid, sop_uid)` from the final header.
pub fn encode_reconstructed_part10_with_deid(
    input: &InstanceReconstructionInput,
    syntax: Part10TransferSyntax,
    deid: Option<&crate::deid::DeidConfig>,
) -> Result<(Vec<u8>, String, String, String), String> {
    let mut file_obj = build_dicom_object_from_stored(input, syntax)?;
    if let Some(cfg) = deid {
        if cfg.enabled {
            cfg.deidentify_file_object(&mut file_obj);
        }
    }
    let read_tag = |tag| {
        file_obj
            .element_opt(tag)
            .ok()
            .flatten()
            .and_then(|e| e.to_str().ok())
            .map(|s| s.trim().trim_end_matches('\0').trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let study_uid = read_tag(tags::STUDY_INSTANCE_UID).unwrap_or_default();
    let series_uid = read_tag(tags::SERIES_INSTANCE_UID).unwrap_or_default();
    let sop_uid = read_tag(tags::SOP_INSTANCE_UID).unwrap_or_else(|| input.sop_instance_uid.clone());

    let mut out = Vec::new();
    file_obj
        .write_all(&mut out)
        .map_err(|e| format!("failed encoding DICOM Part-10 object: {e}"))?;
    Ok((out, study_uid, series_uid, sop_uid))
}

/// Encodes a stored DICOM instance as a raw dataset payload (no Group `0002`) for DIMSE `C-STORE` sub-operations.
pub fn encode_reconstructed_dimse_dataset(
    input: &InstanceReconstructionInput,
    syntax: Part10TransferSyntax,
) -> Result<Vec<u8>, String> {
    let file_obj = build_dicom_object_from_stored(input, syntax)?;
    let mut out = Vec::new();
    file_obj
        .write_dataset(&mut out)
        .map_err(|e| format!("failed encoding DICOM DIMSE dataset: {e}"))?;
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedInstanceFormat {
    pub syntax: Part10TransferSyntax,
    pub multipart: bool,
    pub part_content_type: String,
}

#[derive(Debug, Clone)]
struct InstanceCandidate {
    q: f32,
    specificity: u8,
    order: usize,
    format: NegotiatedInstanceFormat,
}

fn default_instance_format(multipart: bool) -> NegotiatedInstanceFormat {
    NegotiatedInstanceFormat {
        syntax: Part10TransferSyntax::ExplicitVrLittleEndian,
        multipart,
        part_content_type: format!("application/dicom; transfer-syntax={TS_EXPLICIT_VR_LE}"),
    }
}

fn match_instance_media_range(
    base_type: &str,
    params: &BTreeMap<String, String>,
    force_multipart: bool,
) -> Option<(u8, NegotiatedInstanceFormat)> {
    let (slash_l, slash_r) = base_type.split_once('/')?;
    if slash_l.is_empty() || slash_r.is_empty() || slash_r.contains('/') {
        return None;
    }

    let is_multipart = base_type == "multipart/related";
    let eff_type = if is_multipart {
        params
            .get("type")
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| "*/*".to_string())
    } else {
        base_type.to_string()
    };

    let ts_param = params.get("transfer-syntax").map(String::as_str);

    let multipart_flag = if is_multipart {
        let valid_type = matches!(
            eff_type.as_str(),
            "application/dicom" | "application/*" | "*/*"
        );
        if !valid_type {
            return None;
        }
        true
    } else if base_type == "application/dicom" {
        if force_multipart {
            return None;
        }
        false
    } else if matches!(base_type, "*/*" | "multipart/*" | "application/*") {
        force_multipart || base_type != "application/*"
    } else {
        return None;
    };

    let (ts_specificity, syntax) = match ts_param {
        Some("*") | None => (0u8, Part10TransferSyntax::ExplicitVrLittleEndian),
        Some(uid) => (2u8, Part10TransferSyntax::from_uid(uid)?),
    };

    let media_specificity = if eff_type == "application/dicom" || base_type == "application/dicom" {
        1u8
    } else {
        0u8
    };

    Some((
        media_specificity + ts_specificity,
        NegotiatedInstanceFormat {
            syntax,
            multipart: multipart_flag,
            part_content_type: format!("application/dicom; transfer-syntax={}", syntax.uid()),
        },
    ))
}

/// Negotiates PS3.18 WADO-RS instance retrieve `Accept` headers (single-part `application/dicom` or `multipart/related`).
pub fn negotiate_wado_instance_accept(
    accept_header: Option<&str>,
    force_multipart: bool,
) -> Result<NegotiatedInstanceFormat, String> {
    let raw = match accept_header.map(str::trim).filter(|s| !s.is_empty()) {
        Some(h) => h,
        None => return Ok(default_instance_format(true)),
    };

    let mut candidates = Vec::new();
    for (order, range_str) in split_quoted_aware(raw, ',').into_iter().enumerate() {
        if range_str.is_empty() {
            continue;
        }
        let segments = split_quoted_aware(&range_str, ';');
        let Some(base_raw) = segments.first() else {
            continue;
        };
        let base_type = unquote(base_raw).to_ascii_lowercase();
        if base_type.is_empty() {
            continue;
        }

        let mut q = 1.0f32;
        let mut invalid_q = false;
        let mut params = BTreeMap::new();
        for param_raw in segments.iter().skip(1) {
            if let Some((k, v)) = param_raw.split_once('=') {
                let key = k.trim().to_ascii_lowercase();
                let val = unquote(v);
                if key == "q" {
                    match val.parse::<f32>() {
                        Ok(parsed) if (0.0..=1.0).contains(&parsed) => q = parsed,
                        _ => {
                            invalid_q = true;
                            break;
                        }
                    }
                } else if !key.is_empty() {
                    params.insert(key, val);
                }
            }
        }
        if invalid_q || q <= 0.0 {
            continue;
        }

        if let Some((specificity, format)) =
            match_instance_media_range(&base_type, &params, force_multipart)
        {
            candidates.push(InstanceCandidate {
                q,
                specificity,
                order,
                format,
            });
        }
    }

    candidates.sort_by(|a, b| {
        b.q.total_cmp(&a.q)
            .then_with(|| b.specificity.cmp(&a.specificity))
            .then_with(|| a.order.cmp(&b.order))
            .then_with(|| Ordering::Equal)
    });

    candidates.into_iter().next().map(|c| c.format).ok_or_else(|| {
        format!(
            "unsupported Accept header {raw:?} for WADO-RS Part-10 retrieve; supported transfer syntaxes: {}",
            SUPPORTED_WADO_INSTANCE_TRANSFER_SYNTAXES.join(", ")
        )
    })
}

#[derive(Debug, Clone)]
pub struct ZipEntryInput {
    pub path: String,
    pub bytes: Vec<u8>,
}

fn validate_zip_relative_path(raw: &str) -> Result<Vec<u8>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains('\\') {
        return Err(format!("invalid ZIP entry path {raw:?}"));
    }
    if trimmed.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..") {
        return Err(format!("invalid ZIP entry path {raw:?}"));
    }
    if trimmed.len() > u16::MAX as usize {
        return Err(format!("ZIP entry path exceeds u16 length: {raw:?}"));
    }
    Ok(trimmed.as_bytes().to_vec())
}

/// Builds a standard PKZIP 2.0 archive using existing `flate2` Deflate (or Store when smaller) with verified CRC-32.
pub fn build_zip_archive(entries: &[ZipEntryInput]) -> Result<Vec<u8>, String> {
    use std::io::Write as _;

    struct CentralDirEntry {
        name: Vec<u8>,
        method: u16,
        crc32: u32,
        comp_size: u32,
        uncomp_size: u32,
        local_offset: u32,
    }

    if entries.len() > u16::MAX as usize {
        return Err(format!("ZIP archive exceeds max {} entries", u16::MAX));
    }

    let mut out = Vec::with_capacity(entries.iter().map(|e| e.bytes.len() + 96).sum());
    let mut cd_entries = Vec::with_capacity(entries.len());

    for entry in entries {
        let name = validate_zip_relative_path(&entry.path)?;
        let uncomp_size = u32::try_from(entry.bytes.len())
            .map_err(|_| format!("ZIP entry exceeds 4 GiB limit: {}", entry.path))?;

        let mut crc = flate2::Crc::new();
        crc.update(&entry.bytes);
        let crc32 = crc.sum();

        let mut encoder = flate2::write::DeflateEncoder::new(
            Vec::with_capacity(entry.bytes.len()),
            flate2::Compression::fast(),
        );
        encoder
            .write_all(&entry.bytes)
            .map_err(|e| format!("ZIP deflate write failed: {e}"))?;
        let deflated = encoder
            .finish()
            .map_err(|e| format!("ZIP deflate finish failed: {e}"))?;

        let (method, payload): (u16, &[u8]) = if deflated.len() < entry.bytes.len() {
            (8, &deflated)
        } else {
            (0, &entry.bytes)
        };
        let comp_size = u32::try_from(payload.len())
            .map_err(|_| format!("ZIP compressed entry exceeds 4 GiB limit: {}", entry.path))?;

        let local_offset = u32::try_from(out.len())
            .map_err(|_| "ZIP archive offset exceeds 4 GiB limit".to_string())?;
        let name_len = name.len() as u16;

        // Local File Header (30 bytes + filename)
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0x5421u16.to_le_bytes()); // mod date (deterministic)
        out.extend_from_slice(&crc32.to_le_bytes());
        out.extend_from_slice(&comp_size.to_le_bytes());
        out.extend_from_slice(&uncomp_size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&name);
        out.extend_from_slice(payload);

        cd_entries.push(CentralDirEntry {
            name,
            method,
            crc32,
            comp_size,
            uncomp_size,
            local_offset,
        });
    }

    let cd_offset = u32::try_from(out.len())
        .map_err(|_| "ZIP central directory offset exceeds 4 GiB limit".to_string())?;

    for cd in &cd_entries {
        let name_len = cd.name.len() as u16;
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version made by
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&cd.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0x5421u16.to_le_bytes()); // mod date
        out.extend_from_slice(&cd.crc32.to_le_bytes());
        out.extend_from_slice(&cd.comp_size.to_le_bytes());
        out.extend_from_slice(&cd.uncomp_size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk number
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        out.extend_from_slice(&cd.local_offset.to_le_bytes());
        out.extend_from_slice(&cd.name);
    }

    let cd_size = u32::try_from(out.len().saturating_sub(cd_offset as usize))
        .map_err(|_| "ZIP central directory size exceeds 4 GiB limit".to_string())?;
    let entry_count = cd_entries.len() as u16;

    // End of Central Directory (22 bytes)
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(out)
}

fn read_le_u16(bytes: &[u8], off: usize) -> Result<u16, String> {
    let slice = bytes
        .get(off..off + 2)
        .ok_or_else(|| "truncated ZIP u16".to_string())?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_le_u32(bytes: &[u8], off: usize) -> Result<u32, String> {
    let slice = bytes
        .get(off..off + 4)
        .ok_or_else(|| "truncated ZIP u32".to_string())?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Parses a standard PKZIP archive, decompressing entries and verifying CRC-32 checksums.
pub fn parse_zip_and_verify(zip_bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    use std::io::Read as _;

    if zip_bytes.len() < 22 {
        return Err("ZIP buffer shorter than EOCD record".to_string());
    }
    let min_search = zip_bytes.len().saturating_sub(22 + u16::MAX as usize);
    let eocd_off = (min_search..=zip_bytes.len() - 22)
        .rev()
        .find(|&pos| zip_bytes.get(pos..pos + 4) == Some(&0x0605_4b50u32.to_le_bytes()))
        .ok_or_else(|| "ZIP End of Central Directory signature not found".to_string())?;

    let entry_count = read_le_u16(zip_bytes, eocd_off + 10)? as usize;
    let cd_offset = read_le_u32(zip_bytes, eocd_off + 16)? as usize;

    let mut pos = cd_offset;
    let mut results = Vec::with_capacity(entry_count);

    for _ in 0..entry_count {
        if read_le_u32(zip_bytes, pos)? != 0x0201_4b50 {
            return Err("invalid ZIP central directory header signature".to_string());
        }
        let method = read_le_u16(zip_bytes, pos + 10)?;
        let expected_crc = read_le_u32(zip_bytes, pos + 16)?;
        let comp_size = read_le_u32(zip_bytes, pos + 20)? as usize;
        let uncomp_size = read_le_u32(zip_bytes, pos + 24)? as usize;
        let name_len = read_le_u16(zip_bytes, pos + 28)? as usize;
        let extra_len = read_le_u16(zip_bytes, pos + 30)? as usize;
        let comment_len = read_le_u16(zip_bytes, pos + 32)? as usize;
        let local_off = read_le_u32(zip_bytes, pos + 42)? as usize;

        let name_bytes = zip_bytes
            .get(pos + 46..pos + 46 + name_len)
            .ok_or_else(|| "truncated ZIP filename in central directory".to_string())?;
        let name = String::from_utf8(name_bytes.to_vec())
            .map_err(|e| format!("non-UTF8 ZIP filename: {e}"))?;
        pos += 46 + name_len + extra_len + comment_len;

        if read_le_u32(zip_bytes, local_off)? != 0x0403_4b50 {
            return Err(format!("invalid local file header for ZIP entry {name}"));
        }
        let local_name_len = read_le_u16(zip_bytes, local_off + 26)? as usize;
        let local_extra_len = read_le_u16(zip_bytes, local_off + 28)? as usize;
        let local_name_bytes = zip_bytes
            .get(local_off + 30..local_off + 30 + local_name_len)
            .ok_or_else(|| format!("truncated ZIP local filename for {name}"))?;
        if local_name_bytes != name_bytes {
            return Err(format!("ZIP local filename mismatch for {name}"));
        }
        let data_start = local_off + 30 + local_name_len + local_extra_len;
        let data_end = data_start
            .checked_add(comp_size)
            .ok_or_else(|| "ZIP entry size overflow".to_string())?;
        let payload = zip_bytes
            .get(data_start..data_end)
            .ok_or_else(|| format!("truncated ZIP payload for {name}"))?;

        let decoded = match method {
            0 => payload.to_vec(),
            8 => {
                let mut decoder = flate2::read::DeflateDecoder::new(payload);
                let mut buf = Vec::with_capacity(uncomp_size);
                decoder
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("ZIP inflate failed for {name}: {e}"))?;
                buf
            }
            other => return Err(format!("unsupported ZIP compression method {other}")),
        };

        if decoded.len() != uncomp_size {
            return Err(format!(
                "ZIP uncompressed size mismatch for {name}: expected {uncomp_size}, got {}",
                decoded.len()
            ));
        }
        let mut crc = flate2::Crc::new();
        crc.update(&decoded);
        let actual_crc = crc.sum();
        if actual_crc != expected_crc {
            return Err(format!(
                "ZIP CRC-32 mismatch for {name}: expected 0x{expected_crc:08x}, got 0x{actual_crc:08x}"
            ));
        }
        results.push((name, decoded));
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encapsulated_pdf::extract_encapsulated_pdf_bytes;

    #[test]
    fn part10_reconstructs_encapsulated_pdf_losslessly_without_pixel_data() {
        let pdf_bytes = b"%PDF-1.4\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n"; // odd length (45 bytes)
        let header = serde_json::json!({
            "00080016": { "vr": "UI", "Value": [ENCAPSULATED_PDF_SOP_CLASS_UID] },
            "00080018": { "vr": "UI", "Value": ["2.25.99990001"] },
            "00080060": { "vr": "CS", "Value": ["DOC"] },
            "00420010": { "vr": "ST", "Value": ["Discharge Summary"] }
        })
        .to_string();
        let input = InstanceReconstructionInput {
            sop_class_uid: ENCAPSULATED_PDF_SOP_CLASS_UID.to_string(),
            sop_instance_uid: "2.25.99990001".to_string(),
            dicom_json_header: header,
            rows: 0,
            columns: 0,
            samples_per_pixel: 0,
            bits_allocated: 8,
            frames: vec![pdf_bytes.to_vec()],
        };
        let obj =
            build_dicom_object_from_stored(&input, Part10TransferSyntax::ExplicitVrLittleEndian)
                .expect("reconstruct encapsulated PDF");
        assert!(obj.element_opt(tags::PIXEL_DATA).unwrap().is_none());
        let extracted = extract_encapsulated_pdf_bytes(&obj).expect("extract reconstructed PDF");
        assert_eq!(extracted.as_slice(), pdf_bytes);
    }
}
