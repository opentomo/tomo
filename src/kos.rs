use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, DicomValue, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::SeriesSummary;

/// DICOM Key Object Selection Document Storage SOP Class UID.
pub const KOS_SOP_CLASS_UID: &str = "1.2.840.10008.5.1.4.1.1.88.59";

/// Standard DICOM CID 7010 Key Object Selection Document Title codes
/// `(code_value, coding_scheme_designator, code_meaning)`.
pub const CID7010_KEY_OBJECT_TITLES: &[(&str, &str, &str)] = &[
    ("113000", "DCM", "Of Interest"),
    ("113001", "DCM", "Rejected for Quality Reasons"),
    ("113002", "DCM", "For Referring Provider"),
    ("113003", "DCM", "For Surgery"),
    ("113004", "DCM", "For Teaching"),
    ("113005", "DCM", "For Conference"),
    ("113006", "DCM", "For Therapy"),
    ("113007", "DCM", "For Patient"),
    ("113008", "DCM", "For Peer Review"),
    ("113009", "DCM", "For Research"),
    ("113010", "DCM", "Quality Issue"),
    ("113013", "DCM", "Best In Set"),
    ("113018", "DCM", "For Printing"),
    ("113020", "DCM", "For Report Attachment"),
    ("113030", "DCM", "Manifest"),
    ("113031", "DCM", "Signed Manifest"),
];

// DICOM PS3.3 Key Object Selection Document (TID 2010) tags
const TAG_VALUE_TYPE: Tag = Tag(0x0040, 0xA040);
const TAG_CONCEPT_NAME_CODE_SEQ: Tag = Tag(0x0040, 0xA043);
const TAG_CONTINUITY_OF_CONTENT: Tag = Tag(0x0040, 0xA050);
const TAG_RELATIONSHIP_TYPE: Tag = Tag(0x0040, 0xA010);
const TAG_TEXT_VALUE: Tag = Tag(0x0040, 0xA160);
const TAG_CONTENT_SEQUENCE: Tag = Tag(0x0040, 0xA730);
const TAG_CURRENT_REQUESTED_PROCEDURE_EVIDENCE_SEQ: Tag = Tag(0x0040, 0xA375);
const TAG_REFERENCED_SERIES_SEQ: Tag = Tag(0x0008, 0x1115);
const TAG_REFERENCED_SOP_SEQ: Tag = Tag(0x0008, 0x1199);
const TAG_REFERENCED_SOP_CLASS_UID: Tag = Tag(0x0008, 0x1150);
const TAG_REFERENCED_SOP_INSTANCE_UID: Tag = Tag(0x0008, 0x1155);
const TAG_REFERENCED_FRAME_NUMBER: Tag = Tag(0x0008, 0x1160);
const TAG_RETRIEVE_AE_TITLE: Tag = Tag(0x0008, 0x0054);
const TAG_CODE_VALUE: Tag = Tag(0x0008, 0x0100);
const TAG_CODING_SCHEME_DESIGNATOR: Tag = Tag(0x0008, 0x0102);
const TAG_CODE_MEANING: Tag = Tag(0x0008, 0x0104);

const KEY_OBJECT_DESCRIPTION_CODE: &str = "113012";
const KEY_OBJECT_DESCRIPTION_MEANING: &str = "Key Object Description";
const DEFAULT_REFERENCED_SOP_CLASS_UID: &str = "1.2.840.10008.5.1.4.1.1.2";

static KOS_UID_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KosTitleCode {
    pub code_value: String,
    pub coding_scheme_designator: String,
    pub code_meaning: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KosReferencedObject {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub sop_class_uid: String,
    #[serde(default)]
    pub frame_numbers: Vec<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KosSummary {
    pub study_instance_uid: String,
    pub kos_series_instance_uid: String,
    pub kos_sop_instance_uid: String,
    pub series_description: String,
    pub content_date: String,
    pub content_time: String,
    pub title: KosTitleCode,
    pub description: String,
    #[serde(default)]
    pub retrieve_ae_title: Option<String>,
    pub referenced_series_uids: Vec<String>,
    pub referenced_objects: Vec<KosReferencedObject>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateKosReferenceInput {
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    #[serde(default)]
    pub sop_class_uid: Option<String>,
    #[serde(default)]
    pub frame_numbers: Vec<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateKosRequest {
    #[serde(default)]
    pub title_code: Option<String>,
    #[serde(default)]
    pub title_meaning: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub series_description: Option<String>,
    #[serde(default)]
    pub retrieve_ae_title: Option<String>,
    #[serde(default)]
    pub references: Vec<CreateKosReferenceInput>,
    #[serde(default)]
    pub deidentify: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct GeneratedKos {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_instance_uid: String,
    pub dcm_bytes: Vec<u8>,
    pub summary: KosSummary,
}

fn new_kos_uid(kind: &str, seed: &str) -> String {
    let seq = KOS_UID_SEQ.fetch_add(1, Ordering::Relaxed);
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

fn seq_items(obj: &InMemDicomObject, tag: Tag) -> Option<&[InMemDicomObject]> {
    match obj.element_opt(tag).ok().flatten()?.value() {
        DicomValue::Sequence(seq) => Some(seq.items()),
        _ => None,
    }
}

fn parse_frame_numbers(obj: &InMemDicomObject) -> Vec<i32> {
    let Ok(Some(elem)) = obj.element_opt(TAG_REFERENCED_FRAME_NUMBER) else {
        return Vec::new();
    };
    let mut frames: Vec<i32> = if let Ok(vals) = elem.to_multi_int::<i32>() {
        vals
    } else if let Ok(raw) = elem.to_str() {
        raw.split('\\')
            .filter_map(|p| p.trim().trim_end_matches('\0').parse::<i32>().ok())
            .collect()
    } else {
        Vec::new()
    };
    frames.retain(|&n| n > 0);
    frames
}

fn parse_code_item(obj: &InMemDicomObject) -> Option<KosTitleCode> {
    let code_value = opt_str(obj, TAG_CODE_VALUE)?;
    let coding_scheme_designator =
        opt_str(obj, TAG_CODING_SCHEME_DESIGNATOR).unwrap_or_else(|| "DCM".to_string());
    let code_meaning = opt_str(obj, TAG_CODE_MEANING).unwrap_or_else(|| code_value.clone());
    Some(KosTitleCode {
        code_value,
        coding_scheme_designator,
        code_meaning,
    })
}

fn build_code_item(code_value: &str, scheme: &str, meaning: &str) -> InMemDicomObject {
    let mut item = InMemDicomObject::new_empty();
    put_str(&mut item, TAG_CODE_VALUE, VR::SH, code_value);
    put_str(&mut item, TAG_CODING_SCHEME_DESIGNATOR, VR::SH, scheme);
    put_str(&mut item, TAG_CODE_MEANING, VR::LO, meaning);
    item
}

/// Resolves a CID 7010 Key Object Selection document title by code value or
/// case-insensitive meaning. Falls back to `113000 / DCM / Of Interest`.
pub fn resolve_cid7010_title(title_code: Option<&str>, title_meaning: Option<&str>) -> KosTitleCode {
    let raw_code = title_code.map(str::trim).filter(|s| !s.is_empty());
    let raw_meaning = title_meaning.map(str::trim).filter(|s| !s.is_empty());

    if let Some(code) = raw_code {
        if let Some(&(cv, scheme, meaning)) = CID7010_KEY_OBJECT_TITLES
            .iter()
            .find(|&&(cv, _, m)| cv == code || m.eq_ignore_ascii_case(code))
        {
            return KosTitleCode {
                code_value: cv.to_string(),
                coding_scheme_designator: scheme.to_string(),
                code_meaning: meaning.to_string(),
            };
        }
        return KosTitleCode {
            code_value: code.chars().filter(|c| !c.is_control()).take(16).collect(),
            coding_scheme_designator: "DCM".to_string(),
            code_meaning: raw_meaning.unwrap_or(code).to_string(),
        };
    }

    if let Some(meaning_query) = raw_meaning {
        if let Some(&(cv, scheme, meaning)) = CID7010_KEY_OBJECT_TITLES
            .iter()
            .find(|&&(_, _, m)| m.eq_ignore_ascii_case(meaning_query))
        {
            return KosTitleCode {
                code_value: cv.to_string(),
                coding_scheme_designator: scheme.to_string(),
                code_meaning: meaning.to_string(),
            };
        }
    }

    KosTitleCode {
        code_value: "113000".to_string(),
        coding_scheme_designator: "DCM".to_string(),
        code_meaning: "Of Interest".to_string(),
    }
}

/// Parses a DICOM PS3.3 Key Object Selection Document (`1.2.840.10008.5.1.4.1.1.88.59`)
/// dataset into a [`KosSummary`].
pub fn parse_kos_from_dicom_object(
    ds: &InMemDicomObject,
    study_uid: &str,
    series_uid: &str,
    sop_uid: &str,
    series_description: &str,
) -> Option<KosSummary> {
    let title = seq_items(ds, TAG_CONCEPT_NAME_CODE_SEQ)
        .and_then(|items| items.first())
        .and_then(parse_code_item)
        .unwrap_or_else(|| resolve_cid7010_title(None, None));

    let content_date = opt_str(ds, tags::CONTENT_DATE)
        .or_else(|| opt_str(ds, tags::STUDY_DATE))
        .unwrap_or_default();
    let content_time = opt_str(ds, tags::CONTENT_TIME)
        .or_else(|| opt_str(ds, tags::STUDY_TIME))
        .unwrap_or_default();

    // Map referenced SOP Instance UID -> (StudyInstanceUID, SeriesInstanceUID, SOPClassUID)
    let mut evidence_map: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    let mut evidence_order: Vec<KosReferencedObject> = Vec::new();
    let mut referenced_series_set: BTreeSet<String> = BTreeSet::new();
    let mut retrieve_ae_title: Option<String> = None;

    if let Some(study_items) = seq_items(ds, TAG_CURRENT_REQUESTED_PROCEDURE_EVIDENCE_SEQ) {
        for study_item in study_items {
            let ev_study = opt_str(study_item, tags::STUDY_INSTANCE_UID)
                .unwrap_or_else(|| study_uid.to_string());
            if let Some(series_items) = seq_items(study_item, TAG_REFERENCED_SERIES_SEQ) {
                for series_item in series_items {
                    let ev_series = opt_str(series_item, tags::SERIES_INSTANCE_UID)
                        .unwrap_or_default();
                    if !ev_series.is_empty() {
                        referenced_series_set.insert(ev_series.clone());
                    }
                    if retrieve_ae_title.is_none() {
                        retrieve_ae_title = opt_str(series_item, TAG_RETRIEVE_AE_TITLE);
                    }
                    if let Some(sop_items) = seq_items(series_item, TAG_REFERENCED_SOP_SEQ) {
                        for sop_item in sop_items {
                            let Some(ev_sop) = opt_str(sop_item, TAG_REFERENCED_SOP_INSTANCE_UID)
                            else {
                                continue;
                            };
                            let ev_class = opt_str(sop_item, TAG_REFERENCED_SOP_CLASS_UID)
                                .unwrap_or_else(|| DEFAULT_REFERENCED_SOP_CLASS_UID.to_string());
                            if retrieve_ae_title.is_none() {
                                retrieve_ae_title = opt_str(sop_item, TAG_RETRIEVE_AE_TITLE);
                            }
                            evidence_map.insert(
                                ev_sop.clone(),
                                (ev_study.clone(), ev_series.clone(), ev_class.clone()),
                            );
                            evidence_order.push(KosReferencedObject {
                                study_instance_uid: ev_study.clone(),
                                series_instance_uid: ev_series.clone(),
                                sop_instance_uid: ev_sop,
                                sop_class_uid: ev_class,
                                frame_numbers: Vec::new(),
                            });
                        }
                    }
                }
            }
        }
    }

    let mut preferred_descriptions: Vec<String> = Vec::new();
    let mut fallback_descriptions: Vec<String> = Vec::new();
    let mut referenced_objects: Vec<KosReferencedObject> = Vec::new();

    if let Some(content_items) = seq_items(ds, TAG_CONTENT_SEQUENCE) {
        for item in content_items {
            let value_type = opt_str(item, TAG_VALUE_TYPE)
                .unwrap_or_default()
                .to_ascii_uppercase();
            match value_type.as_str() {
                "TEXT" => {
                    if let Some(text) = opt_str(item, TAG_TEXT_VALUE) {
                        let is_ko_desc = seq_items(item, TAG_CONCEPT_NAME_CODE_SEQ)
                            .and_then(|c| c.first())
                            .and_then(|c| opt_str(c, TAG_CODE_VALUE))
                            .is_some_and(|cv| cv == KEY_OBJECT_DESCRIPTION_CODE);
                        if is_ko_desc {
                            preferred_descriptions.push(text);
                        } else {
                            fallback_descriptions.push(text);
                        }
                    }
                }
                "IMAGE" | "COMPOSITE" | "WAVEFORM" => {
                    if let Some(sop_items) = seq_items(item, TAG_REFERENCED_SOP_SEQ) {
                        for sop_item in sop_items {
                            let Some(ref_sop) = opt_str(sop_item, TAG_REFERENCED_SOP_INSTANCE_UID)
                            else {
                                continue;
                            };
                            let (ref_study, ref_series, ev_class) = evidence_map
                                .get(&ref_sop)
                                .cloned()
                                .unwrap_or_else(|| {
                                    (
                                        study_uid.to_string(),
                                        String::new(),
                                        DEFAULT_REFERENCED_SOP_CLASS_UID.to_string(),
                                    )
                                });
                            if !ref_series.is_empty() {
                                referenced_series_set.insert(ref_series.clone());
                            }
                            let ref_class =
                                opt_str(sop_item, TAG_REFERENCED_SOP_CLASS_UID).unwrap_or(ev_class);
                            let frame_numbers = parse_frame_numbers(sop_item);
                            referenced_objects.push(KosReferencedObject {
                                study_instance_uid: ref_study,
                                series_instance_uid: ref_series,
                                sop_instance_uid: ref_sop,
                                sop_class_uid: ref_class,
                                frame_numbers,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Minimal IHE XDS-I.b manifests may populate only CurrentRequestedProcedureEvidenceSequence.
    if referenced_objects.is_empty() && !evidence_order.is_empty() {
        referenced_objects = evidence_order;
    }

    let description = if !preferred_descriptions.is_empty() {
        preferred_descriptions.join("\n")
    } else {
        fallback_descriptions.join("\n")
    };

    let referenced_series_uids: Vec<String> = referenced_series_set
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();

    Some(KosSummary {
        study_instance_uid: study_uid.to_string(),
        kos_series_instance_uid: series_uid.to_string(),
        kos_sop_instance_uid: sop_uid.to_string(),
        series_description: series_description.to_string(),
        content_date,
        content_time,
        title,
        description,
        retrieve_ae_title,
        referenced_series_uids,
        referenced_objects,
    })
}

fn encode_kos_part10(study_parent: &SeriesSummary, summary: &KosSummary) -> Result<Vec<u8>, String> {
    let mut ds = InMemDicomObject::new_empty();
    put_str(&mut ds, tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192");
    put_str(&mut ds, tags::SOP_CLASS_UID, VR::UI, KOS_SOP_CLASS_UID);
    put_str(
        &mut ds,
        tags::SOP_INSTANCE_UID,
        VR::UI,
        &summary.kos_sop_instance_uid,
    );
    put_str(&mut ds, tags::MODALITY, VR::CS, "KO");
    put_str(
        &mut ds,
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        &study_parent.study_instance_uid,
    );
    put_str(
        &mut ds,
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        &summary.kos_series_instance_uid,
    );
    put_str(&mut ds, tags::SERIES_NUMBER, VR::IS, "905");
    put_str(&mut ds, tags::INSTANCE_NUMBER, VR::IS, "1");
    put_str(
        &mut ds,
        tags::SERIES_DESCRIPTION,
        VR::LO,
        &summary.series_description,
    );
    put_str(&mut ds, tags::PATIENT_ID, VR::LO, &study_parent.patient_id);
    put_str(
        &mut ds,
        tags::PATIENT_NAME,
        VR::PN,
        &study_parent.patient_name,
    );
    put_str(
        &mut ds,
        tags::ACCESSION_NUMBER,
        VR::SH,
        &study_parent.accession_number,
    );
    put_str(&mut ds, tags::STUDY_DATE, VR::DA, &study_parent.study_date);
    put_str(
        &mut ds,
        tags::STUDY_DESCRIPTION,
        VR::LO,
        &study_parent.study_description,
    );
    put_str(&mut ds, tags::CONTENT_DATE, VR::DA, &summary.content_date);
    put_str(&mut ds, tags::CONTENT_TIME, VR::TM, &summary.content_time);
    put_str(&mut ds, tags::MANUFACTURER, VR::LO, "Tomo");

    put_str(&mut ds, TAG_VALUE_TYPE, VR::CS, "CONTAINER");
    put_str(&mut ds, TAG_CONTINUITY_OF_CONTENT, VR::CS, "SEPARATE");
    ds.put_element(DataElement::new(
        TAG_CONCEPT_NAME_CODE_SEQ,
        VR::SQ,
        DataSetSequence::new(
            vec![build_code_item(
                &summary.title.code_value,
                &summary.title.coding_scheme_designator,
                &summary.title.code_meaning,
            )],
            Length::UNDEFINED,
        ),
    ));

    // Group referenced objects by Study -> Series -> unique SOP Instance UIDs for
    // CurrentRequestedProcedureEvidenceSequence (0040,A375).
    let mut by_study: BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>> =
        BTreeMap::new();
    for obj in &summary.referenced_objects {
        by_study
            .entry(obj.study_instance_uid.clone())
            .or_default()
            .entry(obj.series_instance_uid.clone())
            .or_default()
            .entry(obj.sop_instance_uid.clone())
            .or_insert_with(|| obj.sop_class_uid.clone());
    }

    let mut ev_study_items = Vec::new();
    for (ev_study_uid, series_map) in by_study {
        let mut ev_series_items = Vec::new();
        for (ev_series_uid, sop_map) in series_map {
            let mut ev_sop_items = Vec::new();
            for (ev_sop_uid, ev_class_uid) in sop_map {
                let mut sop_item = InMemDicomObject::new_empty();
                put_str(
                    &mut sop_item,
                    TAG_REFERENCED_SOP_CLASS_UID,
                    VR::UI,
                    &ev_class_uid,
                );
                put_str(
                    &mut sop_item,
                    TAG_REFERENCED_SOP_INSTANCE_UID,
                    VR::UI,
                    &ev_sop_uid,
                );
                ev_sop_items.push(sop_item);
            }
            let mut series_item = InMemDicomObject::new_empty();
            put_str(
                &mut series_item,
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                &ev_series_uid,
            );
            if let Some(ae) = summary.retrieve_ae_title.as_deref() {
                let trimmed = ae.trim();
                if !trimmed.is_empty() {
                    put_str(&mut series_item, TAG_RETRIEVE_AE_TITLE, VR::AE, trimmed);
                }
            }
            series_item.put_element(DataElement::new(
                TAG_REFERENCED_SOP_SEQ,
                VR::SQ,
                DataSetSequence::new(ev_sop_items, Length::UNDEFINED),
            ));
            ev_series_items.push(series_item);
        }
        let mut study_item = InMemDicomObject::new_empty();
        put_str(
            &mut study_item,
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            &ev_study_uid,
        );
        study_item.put_element(DataElement::new(
            TAG_REFERENCED_SERIES_SEQ,
            VR::SQ,
            DataSetSequence::new(ev_series_items, Length::UNDEFINED),
        ));
        ev_study_items.push(study_item);
    }

    ds.put_element(DataElement::new(
        TAG_CURRENT_REQUESTED_PROCEDURE_EVIDENCE_SEQ,
        VR::SQ,
        DataSetSequence::new(ev_study_items, Length::UNDEFINED),
    ));

    // ContentSequence (0040,A730): optional Key Object Description TEXT + IMAGE references
    let mut content_items = Vec::new();
    if !summary.description.is_empty() {
        let mut text_item = InMemDicomObject::new_empty();
        put_str(&mut text_item, TAG_RELATIONSHIP_TYPE, VR::CS, "CONTAINS");
        put_str(&mut text_item, TAG_VALUE_TYPE, VR::CS, "TEXT");
        text_item.put_element(DataElement::new(
            TAG_CONCEPT_NAME_CODE_SEQ,
            VR::SQ,
            DataSetSequence::new(
                vec![build_code_item(
                    KEY_OBJECT_DESCRIPTION_CODE,
                    "DCM",
                    KEY_OBJECT_DESCRIPTION_MEANING,
                )],
                Length::UNDEFINED,
            ),
        ));
        put_str(&mut text_item, TAG_TEXT_VALUE, VR::UT, &summary.description);
        content_items.push(text_item);
    }

    for obj in &summary.referenced_objects {
        let mut sop_item = InMemDicomObject::new_empty();
        put_str(
            &mut sop_item,
            TAG_REFERENCED_SOP_CLASS_UID,
            VR::UI,
            &obj.sop_class_uid,
        );
        put_str(
            &mut sop_item,
            TAG_REFERENCED_SOP_INSTANCE_UID,
            VR::UI,
            &obj.sop_instance_uid,
        );
        if !obj.frame_numbers.is_empty() {
            let joined = obj
                .frame_numbers
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join("\\");
            put_str(&mut sop_item, TAG_REFERENCED_FRAME_NUMBER, VR::IS, &joined);
        }

        let mut img_item = InMemDicomObject::new_empty();
        put_str(&mut img_item, TAG_RELATIONSHIP_TYPE, VR::CS, "CONTAINS");
        put_str(&mut img_item, TAG_VALUE_TYPE, VR::CS, "IMAGE");
        img_item.put_element(DataElement::new(
            TAG_REFERENCED_SOP_SEQ,
            VR::SQ,
            DataSetSequence::new(vec![sop_item], Length::UNDEFINED),
        ));
        content_items.push(img_item);
    }

    ds.put_element(DataElement::new(
        TAG_CONTENT_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(content_items, Length::UNDEFINED),
    ));

    let meta = FileMetaTableBuilder::new()
        .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
        .media_storage_sop_class_uid(KOS_SOP_CLASS_UID)
        .media_storage_sop_instance_uid(&summary.kos_sop_instance_uid)
        .implementation_class_uid("2.25.8622019001")
        .implementation_version_name("TOMO")
        .build()
        .map_err(|e| format!("failed building KOS file meta: {e}"))?;

    let file_obj = ds.with_exact_meta(meta);
    let mut dcm_bytes = Vec::new();
    file_obj
        .write_all(&mut dcm_bytes)
        .map_err(|e| format!("failed encoding KOS Part-10 bytes: {e}"))?;
    Ok(dcm_bytes)
}

/// Validates inputs and builds a new DICOM Part-10 Key Object Selection Document.
pub fn build_kos_part10(
    study_parent: &SeriesSummary,
    req: &CreateKosRequest,
    resolved_refs: &[KosReferencedObject],
) -> Result<GeneratedKos, String> {
    if resolved_refs.is_empty() {
        return Err("KOS must reference at least one DICOM object".to_string());
    }

    let mut referenced_series_set = BTreeSet::new();
    for obj in resolved_refs {
        if obj.series_instance_uid.trim().is_empty() {
            return Err("KOS reference series_instance_uid must be non-empty".to_string());
        }
        if obj.sop_instance_uid.trim().is_empty() {
            return Err("KOS reference sop_instance_uid must be non-empty".to_string());
        }
        if obj.frame_numbers.iter().any(|&f| f < 1) {
            return Err("KOS reference frame_numbers must all be >= 1".to_string());
        }
        referenced_series_set.insert(obj.series_instance_uid.clone());
    }

    let title = resolve_cid7010_title(req.title_code.as_deref(), req.title_meaning.as_deref());
    let (content_date, content_time) = utc_date_time_compact();
    let series_description = req
        .series_description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("KOS: {}", title.code_meaning));
    let description = req
        .description
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let retrieve_ae_title = req
        .retrieve_ae_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().filter(|c| !c.is_control()).take(16).collect());

    let kos_series_uid = new_kos_uid("kos-series", &study_parent.study_instance_uid);
    let kos_sop_uid = new_kos_uid("kos-sop", &kos_series_uid);

    let summary = KosSummary {
        study_instance_uid: study_parent.study_instance_uid.clone(),
        kos_series_instance_uid: kos_series_uid.clone(),
        kos_sop_instance_uid: kos_sop_uid.clone(),
        series_description,
        content_date,
        content_time,
        title,
        description,
        retrieve_ae_title,
        referenced_series_uids: referenced_series_set.into_iter().collect(),
        referenced_objects: resolved_refs.to_vec(),
    };

    let dcm_bytes = encode_kos_part10(study_parent, &summary)?;

    Ok(GeneratedKos {
        study_instance_uid: study_parent.study_instance_uid.clone(),
        series_instance_uid: kos_series_uid,
        sop_instance_uid: kos_sop_uid,
        dcm_bytes,
        summary,
    })
}

/// Re-encodes an existing [`KosSummary`] into a standards-compliant DICOM Part-10 `.dcm`
/// preserving exact stored UIDs, dates, title, description, and references.
pub fn rebuild_kos_part10(
    kos_series: &SeriesSummary,
    summary: &KosSummary,
) -> Result<Vec<u8>, String> {
    encode_kos_part10(kos_series, summary)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use dicom_object::from_reader;

    use super::*;

    fn sample_parent_series() -> SeriesSummary {
        SeriesSummary {
            study_instance_uid: "1.2.826.0.1.3680043.10.900".to_string(),
            series_instance_uid: "1.2.826.0.1.3680043.10.900.1".to_string(),
            patient_id: "PAT-KOS-1".to_string(),
            patient_name: "Doe^Jane".to_string(),
            accession_number: "ACC-KOS-1".to_string(),
            study_date: "20261120".to_string(),
            study_description: "CT Chest Follow-up".to_string(),
            modality: "CT".to_string(),
            body_part_examined: "CHEST".to_string(),
            series_number: 1,
            series_description: "Axial Lung".to_string(),
            instance_count: 10,
            frame_count: 10,
            rows: 512,
            columns: 512,
            spacing_x_mm: 0.7,
            spacing_y_mm: 0.7,
            spacing_z_mm: 2.5,
            window_center_default: -600.0,
            window_width_default: 1500.0,
            is_volumetric: true,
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

    #[test]
    fn resolves_cid7010_titles_by_code_meaning_default_and_custom() {
        let by_code = resolve_cid7010_title(Some("113004"), None);
        assert_eq!(by_code.code_value, "113004");
        assert_eq!(by_code.code_meaning, "For Teaching");

        let by_meaning = resolve_cid7010_title(Some("manifest"), None);
        assert_eq!(by_meaning.code_value, "113030");
        assert_eq!(by_meaning.code_meaning, "Manifest");

        let by_meaning_arg = resolve_cid7010_title(None, Some("best in set"));
        assert_eq!(by_meaning_arg.code_value, "113013");
        assert_eq!(by_meaning_arg.code_meaning, "Best In Set");

        let fallback = resolve_cid7010_title(None, None);
        assert_eq!(fallback.code_value, "113000");
        assert_eq!(fallback.code_meaning, "Of Interest");

        let custom = resolve_cid7010_title(Some("999001"), Some("Tumor Board"));
        assert_eq!(custom.code_value, "999001");
        assert_eq!(custom.coding_scheme_designator, "DCM");
        assert_eq!(custom.code_meaning, "Tumor Board");
    }

    #[test]
    fn build_parse_and_rebuild_kos_round_trip() {
        let parent = sample_parent_series();
        let req = CreateKosRequest {
            title_code: Some("113030".to_string()),
            description: Some("IHE XDS-I.b sharing manifest".to_string()),
            retrieve_ae_title: Some("TOMO_PACS".to_string()),
            ..Default::default()
        };
        let refs = vec![
            KosReferencedObject {
                study_instance_uid: parent.study_instance_uid.clone(),
                series_instance_uid: "1.2.826.0.1.3680043.10.900.1".to_string(),
                sop_instance_uid: "1.2.826.0.1.3680043.10.900.1.1".to_string(),
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                frame_numbers: vec![1, 5],
            },
            KosReferencedObject {
                study_instance_uid: parent.study_instance_uid.clone(),
                series_instance_uid: "1.2.826.0.1.3680043.10.900.2".to_string(),
                sop_instance_uid: "1.2.826.0.1.3680043.10.900.2.1".to_string(),
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.66.4".to_string(),
                frame_numbers: Vec::new(),
            },
        ];

        let generated = build_kos_part10(&parent, &req, &refs).unwrap();
        let obj = from_reader(Cursor::new(&generated.dcm_bytes)).unwrap();
        assert_eq!(
            opt_str(&obj, tags::SOP_CLASS_UID).as_deref(),
            Some(KOS_SOP_CLASS_UID)
        );
        assert_eq!(opt_str(&obj, tags::MODALITY).as_deref(), Some("KO"));

        let parsed = parse_kos_from_dicom_object(
            &obj,
            &parent.study_instance_uid,
            &generated.series_instance_uid,
            &generated.sop_instance_uid,
            &generated.summary.series_description,
        )
        .unwrap();

        assert_eq!(parsed.title.code_value, "113030");
        assert_eq!(parsed.title.code_meaning, "Manifest");
        assert_eq!(parsed.description, "IHE XDS-I.b sharing manifest");
        assert_eq!(parsed.retrieve_ae_title.as_deref(), Some("TOMO_PACS"));
        assert_eq!(parsed.referenced_series_uids.len(), 2);
        assert_eq!(parsed.referenced_objects.len(), 2);
        assert_eq!(parsed.referenced_objects[0].frame_numbers, vec![1, 5]);
        assert!(parsed.referenced_objects[1].frame_numbers.is_empty());

        let rebuilt = rebuild_kos_part10(&parent, &parsed).unwrap();
        let rebuilt_obj = from_reader(Cursor::new(&rebuilt)).unwrap();
        assert_eq!(
            opt_str(&rebuilt_obj, tags::SERIES_INSTANCE_UID).as_deref(),
            Some(generated.series_instance_uid.as_str())
        );
        assert_eq!(
            opt_str(&rebuilt_obj, tags::SOP_INSTANCE_UID).as_deref(),
            Some(generated.sop_instance_uid.as_str())
        );
    }

    #[test]
    fn rejects_empty_references_and_invalid_frame_number() {
        let parent = sample_parent_series();
        let req = CreateKosRequest::default();
        assert!(build_kos_part10(&parent, &req, &[]).is_err());

        let bad_ref = vec![KosReferencedObject {
            study_instance_uid: parent.study_instance_uid.clone(),
            series_instance_uid: parent.series_instance_uid.clone(),
            sop_instance_uid: "1.2.3.4".to_string(),
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
            frame_numbers: vec![0],
        }];
        assert!(build_kos_part10(&parent, &req, &bad_ref).is_err());
    }
}
