use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::SeriesSummary;

pub const ENCAPSULATED_PDF_SOP_CLASS_UID: &str = "1.2.840.10008.5.1.4.1.1.104.1";
pub const PDF_MIME_TYPE: &str = "application/pdf";
pub const MAX_ENCAPSULATED_PDF_BYTES: usize = 64 * 1024 * 1024;

// DICOM PS3.3 Encapsulated Document Module tags (Group 0042)
pub const TAG_DOCUMENT_TITLE: Tag = Tag(0x0042, 0x0010);
pub const TAG_ENCAPSULATED_DOCUMENT: Tag = Tag(0x0042, 0x0011);
pub const TAG_MIME_TYPE_OF_ENCAPSULATED_DOCUMENT: Tag = Tag(0x0042, 0x0012);
pub const TAG_ENCAPSULATED_DOCUMENT_LENGTH: Tag = Tag(0x0042, 0x0015);

static PDF_UID_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncapsulatedPdfSummary {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub document_title: String,
    pub mime_type: String,
    pub byte_length: usize,
    pub content_date: String,
    pub series_description: String,
    #[serde(default)]
    pub referenced_series_uids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct GeneratedEncapsulatedPdf {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub dcm_bytes: Vec<u8>,
    pub summary: EncapsulatedPdfSummary,
}

fn new_pdf_uid(kind: &str, seed: &str) -> String {
    let seq = PDF_UID_SEQ.fetch_add(1, Ordering::Relaxed);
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

/// Validates that `bytes` is a non-empty PDF payload within [`MAX_ENCAPSULATED_PDF_BYTES`].
pub fn validate_pdf_bytes(bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("PDF payload must not be empty".to_string());
    }
    if bytes.len() > MAX_ENCAPSULATED_PDF_BYTES {
        return Err(format!(
            "PDF payload exceeds maximum size of {MAX_ENCAPSULATED_PDF_BYTES} bytes"
        ));
    }
    if !bytes.starts_with(b"%PDF-") {
        return Err("payload does not start with %PDF- magic header".to_string());
    }
    Ok(())
}

/// Extracts exact raw PDF bytes from `EncapsulatedDocument (0042,0011)`, trimming DICOM even-length padding.
pub fn extract_encapsulated_pdf_bytes(ds: &InMemDicomObject) -> Option<Vec<u8>> {
    let elem = ds.element_opt(TAG_ENCAPSULATED_DOCUMENT).ok().flatten()?;
    let raw = elem.to_bytes().ok()?;
    if raw.is_empty() {
        return None;
    }

    let declared_len = ds
        .element_opt(TAG_ENCAPSULATED_DOCUMENT_LENGTH)
        .ok()
        .flatten()
        .and_then(|e| {
            e.to_int::<u32>()
                .ok()
                .or_else(|| e.to_str().ok()?.trim().parse::<u32>().ok())
        })
        .map(|n| n as usize);

    let slice = if let Some(len) = declared_len {
        if len > 0 && len <= raw.len() {
            &raw[..len]
        } else {
            &raw[..]
        }
    } else if raw.len().is_multiple_of(2) && raw.last() == Some(&0) && raw.starts_with(b"%PDF-") {
        &raw[..raw.len() - 1]
    } else {
        &raw[..]
    };

    if slice.is_empty() {
        None
    } else {
        Some(slice.to_vec())
    }
}

/// Extracts [`EncapsulatedPdfSummary`] metadata from a parsed DICOM Encapsulated PDF dataset.
pub fn parse_encapsulated_pdf_summary(
    ds: &InMemDicomObject,
    study_uid: &str,
    series_uid: &str,
    sop_uid: &str,
    series_description: &str,
    referenced_series_uids: Vec<String>,
    byte_length: usize,
) -> EncapsulatedPdfSummary {
    let document_title = opt_str(ds, TAG_DOCUMENT_TITLE)
        .unwrap_or_else(|| series_description.trim().to_string());
    let mime_type =
        opt_str(ds, TAG_MIME_TYPE_OF_ENCAPSULATED_DOCUMENT).unwrap_or_else(|| PDF_MIME_TYPE.to_string());
    let content_date = opt_str(ds, tags::CONTENT_DATE)
        .or_else(|| opt_str(ds, tags::STUDY_DATE))
        .unwrap_or_default();

    EncapsulatedPdfSummary {
        study_instance_uid: study_uid.to_string(),
        series_instance_uid: series_uid.to_string(),
        sop_instance_uid: sop_uid.to_string(),
        document_title,
        mime_type,
        byte_length,
        content_date,
        series_description: series_description.to_string(),
        referenced_series_uids,
    }
}

/// Produces a safe ASCII download filename ending in `.pdf`.
pub fn sanitize_pdf_filename(title: &str, fallback_sop: &str) -> String {
    let mut cleaned: String = title
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    while cleaned.contains("__") {
        cleaned = cleaned.replace("__", "_");
    }
    let cleaned = cleaned.trim_matches(|c| matches!(c, '_' | '.' | '-'));
    let stem = if cleaned.is_empty() {
        let safe_sop: String = fallback_sop
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
            .collect();
        if safe_sop.is_empty() {
            "document".to_string()
        } else {
            safe_sop
        }
    } else {
        cleaned.to_string()
    };
    if stem.to_ascii_lowercase().ends_with(".pdf") {
        stem
    } else {
        format!("{stem}.pdf")
    }
}

/// Wraps raw PDF bytes into a DICOM PS3.3 Encapsulated PDF (`1.2.840.10008.5.1.4.1.1.104.1`) Part-10 object.
pub fn build_encapsulated_pdf_part10(
    parent: &SeriesSummary,
    document_title: &str,
    pdf_bytes: &[u8],
    description: Option<&str>,
) -> Result<GeneratedEncapsulatedPdf, String> {
    validate_pdf_bytes(pdf_bytes)?;
    let title = document_title.trim();
    if title.is_empty() {
        return Err("Encapsulated PDF document_title must not be empty".to_string());
    }

    let series_desc = description
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("PDF: {title}"));

    let (content_date, content_time) = utc_date_time_compact();
    let acq_dt = format!("{content_date}{content_time}");
    let doc_series_uid = new_pdf_uid("pdf-series", &parent.series_instance_uid);
    let doc_sop_uid = new_pdf_uid("pdf-sop", &doc_series_uid);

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
    put_str(&mut ds, tags::CONVERSION_TYPE, VR::CS, "WSD");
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
    put_str(&mut ds, tags::SERIES_INSTANCE_UID, VR::UI, &doc_series_uid);
    put_str(
        &mut ds,
        tags::SOP_CLASS_UID,
        VR::UI,
        ENCAPSULATED_PDF_SOP_CLASS_UID,
    );
    put_str(&mut ds, tags::SOP_INSTANCE_UID, VR::UI, &doc_sop_uid);
    put_str(&mut ds, tags::MODALITY, VR::CS, "DOC");
    put_str(&mut ds, tags::SERIES_NUMBER, VR::IS, "920");
    put_str(&mut ds, tags::SERIES_DESCRIPTION, VR::LO, &series_desc);
    put_str(&mut ds, tags::INSTANCE_NUMBER, VR::IS, "1");
    put_str(&mut ds, tags::CONTENT_DATE, VR::DA, &content_date);
    put_str(&mut ds, tags::CONTENT_TIME, VR::TM, &content_time);
    put_str(&mut ds, tags::ACQUISITION_DATE_TIME, VR::DT, &acq_dt);
    put_str(&mut ds, Tag(0x0028, 0x0301), VR::CS, "YES"); // BurnedInAnnotation

    // Link back to parent series via ReferencedSeriesSequence (0008,1115)
    let mut ref_series_item = InMemDicomObject::new_empty();
    put_str(
        &mut ref_series_item,
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        &parent.series_instance_uid,
    );
    ds.put_element(DataElement::new(
        Tag(0x0008, 0x1115),
        VR::SQ,
        DataSetSequence::new(vec![ref_series_item], Length::UNDEFINED),
    ));

    put_str(&mut ds, TAG_DOCUMENT_TITLE, VR::ST, title);
    put_str(
        &mut ds,
        TAG_MIME_TYPE_OF_ENCAPSULATED_DOCUMENT,
        VR::LO,
        PDF_MIME_TYPE,
    );
    if let Ok(len_u32) = u32::try_from(pdf_bytes.len()) {
        ds.put_element(DataElement::new(
            TAG_ENCAPSULATED_DOCUMENT_LENGTH,
            VR::UL,
            PrimitiveValue::from(len_u32),
        ));
    }

    let mut padded = pdf_bytes.to_vec();
    if padded.len() % 2 == 1 {
        padded.push(0x00);
    }
    ds.put_element(DataElement::new(
        TAG_ENCAPSULATED_DOCUMENT,
        VR::OB,
        PrimitiveValue::U8(padded.into()),
    ));

    let meta = FileMetaTableBuilder::new()
        .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
        .media_storage_sop_class_uid(ENCAPSULATED_PDF_SOP_CLASS_UID)
        .media_storage_sop_instance_uid(&doc_sop_uid)
        .implementation_class_uid("2.25.8622019001")
        .implementation_version_name("TOMO")
        .build()
        .map_err(|e| format!("failed building Encapsulated PDF file meta: {e}"))?;

    let file_obj = ds.with_exact_meta(meta);
    let mut dcm_bytes = Vec::new();
    file_obj
        .write_all(&mut dcm_bytes)
        .map_err(|e| format!("failed encoding Encapsulated PDF Part-10 bytes: {e}"))?;

    let summary = EncapsulatedPdfSummary {
        study_instance_uid: parent.study_instance_uid.clone(),
        series_instance_uid: doc_series_uid.clone(),
        sop_instance_uid: doc_sop_uid.clone(),
        document_title: title.to_string(),
        mime_type: PDF_MIME_TYPE.to_string(),
        byte_length: pdf_bytes.len(),
        content_date,
        series_description: series_desc,
        referenced_series_uids: vec![parent.series_instance_uid.clone()],
    };

    Ok(GeneratedEncapsulatedPdf {
        study_instance_uid: parent.study_instance_uid.clone(),
        series_instance_uid: doc_series_uid,
        sop_instance_uid: doc_sop_uid,
        dcm_bytes,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample_parent() -> SeriesSummary {
        SeriesSummary {
            study_instance_uid: "1.2.826.0.1.3680043.20.1".to_string(),
            series_instance_uid: "1.2.826.0.1.3680043.20.1.1".to_string(),
            patient_id: "PAT-PDF-1".to_string(),
            patient_name: "DOE^BOB".to_string(),
            accession_number: "ACC-PDF-1".to_string(),
            study_date: "20261231".to_string(),
            study_description: "CT CHEST".to_string(),
            modality: "CT".to_string(),
            series_number: 1,
            series_description: "Axial CT".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn encapsulated_pdf_build_and_extract_roundtrip_odd_and_even_lengths() {
        let parent = sample_parent();
        let odd_pdf = b"%PDF-1.4\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n"; // 45 bytes (odd)
        let even_pdf = b"%PDF-1.4\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n "; // 46 bytes (even)
        assert_eq!(odd_pdf.len() % 2, 1);
        assert_eq!(even_pdf.len() % 2, 0);

        for (title, raw) in [
            ("Odd Report", odd_pdf.as_slice()),
            ("Even Report", even_pdf.as_slice()),
        ] {
            let gen =
                build_encapsulated_pdf_part10(&parent, title, raw, None).expect("build PDF Part-10");
            assert_eq!(&gen.dcm_bytes[128..132], b"DICM");
            assert_eq!(gen.summary.byte_length, raw.len());
            assert_eq!(gen.summary.mime_type, PDF_MIME_TYPE);

            let obj = dicom_object::from_reader(Cursor::new(&gen.dcm_bytes)).expect("read Part-10");
            assert_eq!(
                obj.meta().media_storage_sop_class_uid().trim(),
                ENCAPSULATED_PDF_SOP_CLASS_UID
            );
            let extracted = extract_encapsulated_pdf_bytes(&obj).expect("extract PDF");
            assert_eq!(extracted.as_slice(), raw);

            let parsed = parse_encapsulated_pdf_summary(
                &obj,
                &parent.study_instance_uid,
                &gen.series_instance_uid,
                &gen.sop_instance_uid,
                &gen.summary.series_description,
                vec![parent.series_instance_uid.clone()],
                extracted.len(),
            );
            assert_eq!(parsed.document_title, title);
            assert_eq!(parsed.byte_length, raw.len());
        }
    }

    #[test]
    fn encapsulated_pdf_validation_rejects_non_pdf_empty_and_oversized() {
        assert!(validate_pdf_bytes(b"").is_err());
        assert!(validate_pdf_bytes(b"not a pdf").is_err());
        assert!(validate_pdf_bytes(b"%PDF-1.7\n%%EOF").is_ok());

        let parent = sample_parent();
        assert!(build_encapsulated_pdf_part10(&parent, "   ", b"%PDF-1.4\n", None).is_err());
        assert!(build_encapsulated_pdf_part10(&parent, "Bad", b"PNG\x89", None).is_err());
    }

    #[test]
    fn sanitize_pdf_filename_strips_unsafe_chars() {
        assert_eq!(
            sanitize_pdf_filename("Oncology / Summary (2026)!", "1.2.3"),
            "Oncology_Summary_2026.pdf"
        );
        assert_eq!(
            sanitize_pdf_filename("../evil/report.pdf", "1.2.3"),
            "evil_report.pdf"
        );
        assert_eq!(sanitize_pdf_filename("///", "1.2.3.4"), "1.2.3.4.pdf");
    }
}
