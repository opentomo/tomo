use std::collections::BTreeSet;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::encapsulated_pdf::EncapsulatedPdfSummary;
use crate::kos::KosSummary;
use crate::store::{SeriesSummary, StudySummary};
use crate::ups::{
    ChangeUpsStateRequest, CreateUpsWorkitemRequest, UpsPriority, UpsState, UpsWorkitem,
};

pub const FHIR_JSON_CONTENT_TYPE: &str = "application/fhir+json; charset=utf-8";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FhirPatientRecord {
    pub patient_id: String,
    pub patient_name: String,
    pub birth_date: Option<String>,
    pub sex: Option<String>,
}

/// Returns a deterministic, valid HL7 FHIR R4 logical `id` (`[A-Za-z0-9\-\.]{1,64}`)
/// for a DICOM `PatientID`. Clean IDs are preserved verbatim.
pub fn fhir_patient_logical_id(patient_id: &str) -> String {
    let trimmed = patient_id.trim();
    if !trimmed.is_empty()
        && trimmed.len() <= 64
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return trimmed.to_string();
    }

    let mut prefix = String::new();
    let mut prev_dash = false;
    for b in trimmed.bytes() {
        if b.is_ascii_alphanumeric() || b == b'.' {
            prefix.push(b as char);
            prev_dash = false;
        } else if !prev_dash {
            prefix.push('-');
            prev_dash = true;
        }
    }
    let clean = prefix.trim_matches(['-', '.']);
    let capped: String = clean.chars().take(40).collect();
    let base = if capped.is_empty() {
        "pat"
    } else {
        capped.trim_end_matches(['-', '.'])
    };
    let digest = Sha256::digest(trimmed.as_bytes());
    format!(
        "{base}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    )
}

/// Converts DICOM `PatientSex (0010,0040)` (`M`/`F`/`O`/`U`) to FHIR R4 `AdministrativeGender`.
pub fn dicom_sex_to_fhir_gender(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "m" | "male" => Some("male"),
        "f" | "female" => Some("female"),
        "o" | "other" => Some("other"),
        "u" | "unknown" => Some("unknown"),
        _ => None,
    }
}

/// Parses a DICOM `PN` (`Family^Given^Middle^Prefix^Suffix=Ideographic=Phonetic`) string
/// into an HL7 FHIR R4 `HumanName` object.
pub fn parse_dicom_pn_to_fhir_human_name(raw_pn: &str) -> Option<Value> {
    let trimmed = raw_pn.trim();
    if trimmed.is_empty() {
        return None;
    }
    let alpha = trimmed
        .split('=')
        .map(str::trim)
        .find(|s| !s.is_empty())?;
    let has_carets = alpha.contains('^');
    let parts: Vec<&str> = alpha.split('^').map(str::trim).collect();
    let family = parts.first().copied().unwrap_or("");
    let given_first = parts.get(1).copied().unwrap_or("");
    let given_middle = parts.get(2).copied().unwrap_or("");
    let prefix = parts.get(3).copied().unwrap_or("");
    let suffix = parts.get(4).copied().unwrap_or("");

    let text = if has_carets {
        let joined: Vec<&str> = [prefix, given_first, given_middle, family, suffix]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        if joined.is_empty() {
            alpha.to_string()
        } else {
            joined.join(" ")
        }
    } else {
        alpha.to_string()
    };

    let mut obj = serde_json::Map::new();
    obj.insert("use".to_string(), Value::String("official".to_string()));
    obj.insert("text".to_string(), Value::String(text));
    if has_carets {
        if !family.is_empty() {
            obj.insert("family".to_string(), Value::String(family.to_string()));
        }
        let given: Vec<Value> = [given_first, given_middle]
            .into_iter()
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_string()))
            .collect();
        if !given.is_empty() {
            obj.insert("given".to_string(), Value::Array(given));
        }
        if !prefix.is_empty() {
            obj.insert("prefix".to_string(), json!([prefix]));
        }
        if !suffix.is_empty() {
            obj.insert("suffix".to_string(), json!([suffix]));
        }
    }
    Some(Value::Object(obj))
}

fn build_patient_reference(patient_id: &str, patient_name: &str) -> Value {
    let mut obj = json!({
        "identifier": {
            "value": patient_id,
        },
        "display": patient_name,
    });
    if !patient_id.trim().is_empty() {
        if let Some(map) = obj.as_object_mut() {
            map.insert(
                "reference".to_string(),
                Value::String(format!("Patient/{}", fhir_patient_logical_id(patient_id))),
            );
        }
    }
    obj
}

/// Converts a `FhirPatientRecord` into an HL7 FHIR R4 `Patient` resource.
pub fn build_patient(record: &FhirPatientRecord) -> Value {
    let mut out = json!({
        "resourceType": "Patient",
        "id": fhir_patient_logical_id(&record.patient_id),
        "active": true,
        "identifier": [{
            "use": "official",
            "type": {
                "coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/v2-0203",
                    "code": "MR",
                    "display": "Medical record number"
                }]
            },
            "value": record.patient_id,
        }]
    });

    if let Some(map) = out.as_object_mut() {
        if let Some(hn) = parse_dicom_pn_to_fhir_human_name(&record.patient_name) {
            map.insert("name".to_string(), Value::Array(vec![hn]));
        }
        if let Some(gender) = record.sex.as_deref().and_then(dicom_sex_to_fhir_gender) {
            map.insert("gender".to_string(), Value::String(gender.to_string()));
        }
        if let Some(bd) = record.birth_date.as_deref().and_then(dicom_date_to_fhir) {
            map.insert("birthDate".to_string(), Value::String(bd));
        }
    }

    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateCmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Converts a DICOM `DA` (`YYYYMMDD`) date string to HL7 FHIR `date` (`YYYY-MM-DD`).
pub fn dicom_date_to_fhir(yyyymmdd: &str) -> Option<String> {
    let trimmed = yyyymmdd.trim();
    if trimmed.len() == 8 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let month: u8 = trimmed[4..6].parse().ok()?;
        let day: u8 = trimmed[6..8].parse().ok()?;
        if (1..=12).contains(&month) && (1..=31).contains(&day) {
            return Some(format!(
                "{}-{}-{}",
                &trimmed[0..4],
                &trimmed[4..6],
                &trimmed[6..8]
            ));
        }
    } else if trimmed.len() == 10
        && trimmed.as_bytes()[4] == b'-'
        && trimmed.as_bytes()[7] == b'-'
        && trimmed[0..4].bytes().all(|b| b.is_ascii_digit())
        && trimmed[5..7].bytes().all(|b| b.is_ascii_digit())
        && trimmed[8..10].bytes().all(|b| b.is_ascii_digit())
    {
        return Some(trimmed.to_string());
    }
    None
}

fn normalize_fhir_date_bounds(raw: &str) -> Result<(String, String), String> {
    let s = raw.trim();
    if s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) {
        return Ok((format!("{s}0101"), format!("{s}1231")));
    }
    if s.len() == 7
        && s.as_bytes()[4] == b'-'
        && s[0..4].bytes().all(|b| b.is_ascii_digit())
        && s[5..7].bytes().all(|b| b.is_ascii_digit())
    {
        let month: u8 = s[5..7].parse().map_err(|_| format!("invalid date {raw:?}"))?;
        if !(1..=12).contains(&month) {
            return Err(format!("invalid month in FHIR date {raw:?}"));
        }
        let ym = format!("{}{}", &s[0..4], &s[5..7]);
        return Ok((format!("{ym}01"), format!("{ym}31")));
    }
    if let Some(norm) = dicom_date_to_fhir(s) {
        let compact = norm.replace('-', "");
        return Ok((compact.clone(), compact));
    }
    Err(format!(
        "invalid FHIR date {raw:?}: expected YYYY, YYYY-MM, YYYY-MM-DD, or YYYYMMDD"
    ))
}

/// Evaluates an HL7 FHIR R4 date search parameter (`[eq|ne|lt|le|gt|ge]<date>`)
/// against a stored DICOM `StudyDate` (`YYYYMMDD`).
pub fn match_fhir_date_param(study_date_yyyymmdd: &str, param: &str) -> Result<bool, String> {
    let trimmed = param.trim();
    if trimmed.is_empty() {
        return Ok(true);
    }

    let (cmp, rest) = if let Some(r) = trimmed.strip_prefix("eq") {
        (DateCmp::Eq, r)
    } else if let Some(r) = trimmed.strip_prefix("ne") {
        (DateCmp::Ne, r)
    } else if let Some(r) = trimmed.strip_prefix("lt") {
        (DateCmp::Lt, r)
    } else if let Some(r) = trimmed.strip_prefix("le") {
        (DateCmp::Le, r)
    } else if let Some(r) = trimmed.strip_prefix("gt") {
        (DateCmp::Gt, r)
    } else if let Some(r) = trimmed.strip_prefix("ge") {
        (DateCmp::Ge, r)
    } else {
        (DateCmp::Eq, trimmed)
    };

    let (lo, hi) = normalize_fhir_date_bounds(rest)?;
    let Some(study_iso) = dicom_date_to_fhir(study_date_yyyymmdd) else {
        return Ok(cmp == DateCmp::Ne);
    };
    let study_compact = study_iso.replace('-', "");

    Ok(match cmp {
        DateCmp::Eq => study_compact >= lo && study_compact <= hi,
        DateCmp::Ne => study_compact < lo || study_compact > hi,
        DateCmp::Lt => study_compact < lo,
        DateCmp::Le => study_compact <= hi,
        DateCmp::Gt => study_compact > hi,
        DateCmp::Ge => study_compact >= lo,
    })
}

/// Builds an HL7 FHIR R4 `OperationOutcome` error payload.
pub fn fhir_operation_outcome(severity: &str, code: &str, diagnostics: &str) -> Value {
    json!({
        "resourceType": "OperationOutcome",
        "issue": [{
            "severity": severity,
            "code": code,
            "diagnostics": diagnostics,
        }]
    })
}

/// Builds the HL7 FHIR R4 `CapabilityStatement` for `/fhir/metadata`.
pub fn build_capability_statement(version: &str) -> Value {
    json!({
        "resourceType": "CapabilityStatement",
        "id": "tomo-fhir-r4",
        "status": "active",
        "kind": "instance",
        "fhirVersion": "4.0.1",
        "software": {
            "name": "Tomo",
            "version": version
        },
        "format": ["json", "application/fhir+json"],
        "rest": [{
            "mode": "server",
            "documentation": "HL7 FHIR R4 Imaging & Workflow Bridge (Patient, $everything, ImagingStudy, DiagnosticReport, DocumentReference, bidirectional Task <-> UPS-RS) over Lance v2.2 DICOMweb lakehouse",
            "resource": [
                {
                    "type": "Patient",
                    "interaction": [
                        { "code": "read" },
                        { "code": "search-type" }
                    ],
                    "searchParam": [
                        { "name": "identifier", "type": "token" },
                        { "name": "name", "type": "string" },
                        { "name": "gender", "type": "token" },
                        { "name": "birthdate", "type": "date" }
                    ],
                    "operation": [
                        {
                            "name": "everything",
                            "definition": "http://hl7.org/fhir/OperationDefinition/Patient-everything"
                        }
                    ]
                },
                {
                    "type": "ImagingStudy",
                    "interaction": [
                        { "code": "read" },
                        { "code": "search-type" }
                    ],
                    "searchParam": [
                        { "name": "patient", "type": "token" },
                        { "name": "modality", "type": "token" },
                        { "name": "started", "type": "date" },
                        { "name": "identifier", "type": "token" }
                    ]
                },
                {
                    "type": "DiagnosticReport",
                    "interaction": [
                        { "code": "read" },
                        { "code": "search-type" }
                    ],
                    "searchParam": [
                        { "name": "patient", "type": "token" },
                        { "name": "imaging_study", "type": "reference" },
                        { "name": "date", "type": "date" }
                    ]
                },
                {
                    "type": "DocumentReference",
                    "interaction": [
                        { "code": "read" },
                        { "code": "search-type" }
                    ],
                    "searchParam": [
                        { "name": "patient", "type": "token" },
                        { "name": "type", "type": "token" },
                        { "name": "category", "type": "token" },
                        { "name": "related", "type": "reference" },
                        { "name": "date", "type": "date" },
                        { "name": "identifier", "type": "token" }
                    ]
                },
                {
                    "type": "Task",
                    "interaction": [
                        { "code": "read" },
                        { "code": "search-type" },
                        { "code": "create" },
                        { "code": "update" }
                    ],
                    "searchParam": [
                        { "name": "status", "type": "token" },
                        { "name": "priority", "type": "token" },
                        { "name": "patient", "type": "token" },
                        { "name": "focus", "type": "reference" },
                        { "name": "code", "type": "token" }
                    ]
                }
            ]
        }]
    })
}

/// Converts a Tomo `StudySummary` into an HL7 FHIR R4 `ImagingStudy` linked to WADO-RS.
pub fn build_imaging_study(study: &StudySummary, base_url: &str) -> Value {
    let trimmed_base = base_url.trim_end_matches('/');
    let wado_address = if trimmed_base.is_empty() {
        format!("/dicomweb/studies/{}", study.study_instance_uid)
    } else {
        format!("{trimmed_base}/dicomweb/studies/{}", study.study_instance_uid)
    };

    let mut identifiers = vec![json!({
        "use": "official",
        "system": "urn:dicom:uid",
        "value": format!("urn:oid:{}", study.study_instance_uid),
    })];
    if !study.accession_number.trim().is_empty() {
        identifiers.push(json!({
            "type": {
                "coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/v2-0203",
                    "code": "ACSN",
                    "display": "Accession ID"
                }]
            },
            "value": study.accession_number,
        }));
    }

    let mut mod_set = BTreeSet::new();
    for m in &study.modalities {
        let clean = m.trim();
        if !clean.is_empty() {
            mod_set.insert(clean.to_string());
        }
    }
    let modality_codings: Vec<Value> = mod_set
        .into_iter()
        .map(|code| {
            json!({
                "system": "http://dicom.nema.org/resources/ontology/DCM",
                "code": code,
            })
        })
        .collect();

    let total_instances: i64 = study
        .series
        .iter()
        .map(|s| i64::from(s.instance_count.max(0)))
        .sum();

    let series_entries: Vec<Value> = study
        .series
        .iter()
        .map(|ser| {
            let mut obj = json!({
                "uid": ser.series_instance_uid,
                "number": ser.series_number.max(0),
                "modality": {
                    "system": "http://dicom.nema.org/resources/ontology/DCM",
                    "code": ser.modality,
                },
                "description": ser.series_description,
                "numberOfInstances": ser.instance_count.max(0),
            });
            if !ser.body_part_examined.trim().is_empty() {
                if let Some(map) = obj.as_object_mut() {
                    map.insert(
                        "bodySite".to_string(),
                        json!({
                            "display": ser.body_part_examined,
                        }),
                    );
                }
            }
            obj
        })
        .collect();

    let mut out = json!({
        "resourceType": "ImagingStudy",
        "id": study.study_instance_uid,
        "contained": [{
            "resourceType": "Endpoint",
            "id": "wado-rs",
            "status": "active",
            "connectionType": {
                "system": "http://terminology.hl7.org/CodeSystem/endpoint-connection-type",
                "code": "dicom-wado-rs",
            },
            "payloadType": [{
                "text": "DICOM WADO-RS"
            }],
            "address": wado_address,
        }],
        "identifier": identifiers,
        "status": "available",
        "modality": modality_codings,
        "subject": build_patient_reference(&study.patient_id, &study.patient_name),
        "endpoint": [{
            "reference": "#wado-rs",
        }],
        "numberOfSeries": study.series.len(),
        "numberOfInstances": total_instances,
        "description": study.study_description,
        "series": series_entries,
    });

    if let Some(started) = dicom_date_to_fhir(&study.study_date) {
        if let Some(map) = out.as_object_mut() {
            map.insert("started".to_string(), Value::String(started));
        }
    }

    out
}

/// Converts a DICOM SR series (or study-level SR summary) into an HL7 FHIR R4 `DiagnosticReport`.
pub fn build_diagnostic_report(study: &StudySummary, sr_series: &SeriesSummary) -> Value {
    let mut out = json!({
        "resourceType": "DiagnosticReport",
        "id": sr_series.series_instance_uid,
        "status": "final",
        "category": [{
            "coding": [{
                "system": "http://terminology.hl7.org/CodeSystem/v2-0074",
                "code": "RAD",
                "display": "Radiology"
            }]
        }],
        "code": {
            "text": if sr_series.series_description.trim().is_empty() {
                study.study_description.clone()
            } else {
                sr_series.series_description.clone()
            }
        },
        "subject": build_patient_reference(&study.patient_id, &study.patient_name),
        "imagingStudy": [{
            "reference": format!("ImagingStudy/{}", study.study_instance_uid),
        }],
        "conclusion": sr_series.sr_text,
    });

    if let Some(dt) = dicom_date_to_fhir(&study.study_date) {
        if let Some(map) = out.as_object_mut() {
            map.insert("effectiveDateTime".to_string(), Value::String(dt));
        }
    }

    out
}

/// Converts a DICOM Encapsulated PDF (`DOC`) document into an HL7 FHIR R4 `DocumentReference`.
pub fn build_pdf_document_reference(
    study: &StudySummary,
    pdf: &EncapsulatedPdfSummary,
    base_url: &str,
) -> Value {
    let trimmed_base = base_url.trim_end_matches('/');
    let title = if pdf.document_title.trim().is_empty() {
        pdf.series_description.clone()
    } else {
        pdf.document_title.clone()
    };
    let url = format!(
        "{trimmed_base}/api/studies/{}/series/{}/instances/{}/pdf",
        pdf.study_instance_uid, pdf.series_instance_uid, pdf.sop_instance_uid
    );
    let mut out = json!({
        "resourceType": "DocumentReference",
        "id": pdf.sop_instance_uid,
        "masterIdentifier": {
            "system": "urn:dicom:uid",
            "value": format!("urn:oid:{}", pdf.sop_instance_uid),
        },
        "status": "current",
        "docStatus": "final",
        "type": {
            "coding": [{
                "system": "http://loinc.org",
                "code": "18748-4",
                "display": "Diagnostic imaging study"
            }],
            "text": title,
        },
        "category": [{
            "coding": [{
                "system": "http://terminology.hl7.org/CodeSystem/v2-0074",
                "code": "RAD",
                "display": "Radiology"
            }]
        }],
        "subject": build_patient_reference(&study.patient_id, &study.patient_name),
        "description": title,
        "content": [{
            "attachment": {
                "contentType": "application/pdf",
                "url": url,
                "size": pdf.byte_length,
                "title": title,
            }
        }],
        "context": {
            "related": [{
                "reference": format!("ImagingStudy/{}", study.study_instance_uid),
            }]
        }
    });

    if let Some(dt) =
        dicom_date_to_fhir(&pdf.content_date).or_else(|| dicom_date_to_fhir(&study.study_date))
    {
        if let Some(map) = out.as_object_mut() {
            map.insert("date".to_string(), Value::String(dt));
        }
    }

    out
}

/// Converts a DICOM Key Object Selection (`KO` / IHE XDS-I.b Manifest) into an HL7 FHIR R4 `DocumentReference`.
pub fn build_kos_document_reference(
    study: &StudySummary,
    kos: &KosSummary,
    base_url: &str,
) -> Value {
    let trimmed_base = base_url.trim_end_matches('/');
    let url = format!(
        "{trimmed_base}/api/studies/{}/key-objects/{}/{}/dicom",
        kos.study_instance_uid, kos.kos_series_instance_uid, kos.kos_sop_instance_uid
    );
    let description = if kos.description.trim().is_empty() {
        kos.series_description.clone()
    } else {
        kos.description.clone()
    };
    let mut out = json!({
        "resourceType": "DocumentReference",
        "id": kos.kos_sop_instance_uid,
        "masterIdentifier": {
            "system": "urn:dicom:uid",
            "value": format!("urn:oid:{}", kos.kos_sop_instance_uid),
        },
        "status": "current",
        "docStatus": "final",
        "type": {
            "coding": [{
                "system": "http://dicom.nema.org/resources/ontology/DCM",
                "code": kos.title.code_value,
                "display": kos.title.code_meaning,
            }],
            "text": format!("KOS: {}", kos.title.code_meaning),
        },
        "category": [{
            "coding": [{
                "system": "http://dicom.nema.org/resources/ontology/DCM",
                "code": "KO",
                "display": "Key Object Selection"
            }]
        }],
        "subject": build_patient_reference(&study.patient_id, &study.patient_name),
        "description": description,
        "content": [{
            "attachment": {
                "contentType": "application/dicom",
                "url": url,
                "title": kos.series_description,
            },
            "format": {
                "system": "urn:oid:1.3.6.1.4.1.19376.1.2.3",
                "code": "urn:ihe:rad:KOS:2006",
                "display": "IHE XDS-I.b Key Object Selection Manifest"
            }
        }],
        "context": {
            "related": [{
                "reference": format!("ImagingStudy/{}", study.study_instance_uid),
            }]
        }
    });

    if let Some(dt) =
        dicom_date_to_fhir(&kos.content_date).or_else(|| dicom_date_to_fhir(&study.study_date))
    {
        if let Some(map) = out.as_object_mut() {
            map.insert("date".to_string(), Value::String(dt));
        }
    }

    out
}

/// Wraps matching FHIR resources into a FHIR R4 `Bundle` (`type = "searchset"`).
pub fn build_searchset_bundle(resources: Vec<(String, Value)>, total: usize) -> Value {
    let entries: Vec<Value> = resources
        .into_iter()
        .map(|(full_url, resource)| {
            json!({
                "fullUrl": full_url,
                "resource": resource,
                "search": { "mode": "match" },
            })
        })
        .collect();
    json!({
        "resourceType": "Bundle",
        "type": "searchset",
        "total": total,
        "entry": entries,
    })
}

/// Maps internal UPS `ProcedureStepState` to HL7 FHIR R4 `Task.status`.
pub fn ups_state_to_fhir_task_status(state: UpsState) -> &'static str {
    match state {
        UpsState::Scheduled => "requested",
        UpsState::InProgress => "in-progress",
        UpsState::Completed => "completed",
        UpsState::Canceled => "cancelled",
    }
}

/// Maps HL7 FHIR R4 `Task.status` tokens to internal UPS `ProcedureStepState`.
pub fn fhir_task_status_to_ups(raw: &str) -> Result<UpsState, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "requested" | "ready" | "received" | "accepted" | "draft" => Ok(UpsState::Scheduled),
        "in-progress" | "in_progress" => Ok(UpsState::InProgress),
        "completed" => Ok(UpsState::Completed),
        "cancelled" | "canceled" | "rejected" | "failed" | "entered-in-error" => {
            Ok(UpsState::Canceled)
        }
        other => Err(format!(
            "unsupported FHIR Task status {other:?}: expected requested, in-progress, completed, or cancelled"
        )),
    }
}

/// Maps internal UPS priority to HL7 FHIR R4 `Task.priority`.
pub fn ups_priority_to_fhir(priority: UpsPriority) -> &'static str {
    match priority {
        UpsPriority::High => "stat",
        UpsPriority::Medium => "urgent",
        UpsPriority::Low => "routine",
    }
}

/// Maps HL7 FHIR R4 `Task.priority` tokens to internal UPS priority.
pub fn fhir_priority_to_ups(raw: &str) -> Result<UpsPriority, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "stat" | "asap" | "high" => Ok(UpsPriority::High),
        "urgent" | "medium" => Ok(UpsPriority::Medium),
        "routine" | "low" => Ok(UpsPriority::Low),
        other => Err(format!(
            "unsupported FHIR Task priority {other:?}: expected stat, urgent, or routine"
        )),
    }
}

/// Formats UNIX seconds into ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`) using Howard Hinnant's civil calendar math.
pub fn unix_secs_to_iso8601_utc(secs: u64) -> String {
    let s = secs as i64;
    let days = s.div_euclid(86_400);
    let rem = s.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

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

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Converts a Tomo `UpsWorkitem` into an HL7 FHIR R4 `Task` resource synchronized with UPS-RS.
pub fn build_fhir_task(item: &UpsWorkitem, _base_url: &str) -> Value {
    let mut identifiers = vec![json!({
        "use": "official",
        "system": "urn:dicom:uid",
        "value": format!("urn:oid:{}", item.workitem_uid),
    })];
    if let Some(txn) = item.transaction_uid.as_deref().filter(|s| !s.is_empty()) {
        identifiers.push(json!({
            "system": "urn:dicom:ups-transaction-uid",
            "value": format!("urn:oid:{txn}"),
        }));
    }

    let mut inputs = Vec::new();
    if let Some(ser_uid) = item.series_instance_uid.as_deref().filter(|s| !s.is_empty()) {
        inputs.push(json!({
            "type": { "text": "SeriesInstanceUID" },
            "valueString": ser_uid,
        }));
    }
    if !item.modality.trim().is_empty() {
        inputs.push(json!({
            "type": { "text": "Modality" },
            "valueString": item.modality,
        }));
    }

    let mut out = json!({
        "resourceType": "Task",
        "id": item.workitem_uid,
        "identifier": identifiers,
        "status": ups_state_to_fhir_task_status(item.state),
        "intent": "order",
        "priority": ups_priority_to_fhir(item.priority),
        "code": {
            "coding": [{
                "system": "http://tomo.opentomo.org/CodeSystem/worklist-label",
                "code": item.worklist_label,
                "display": item.worklist_label,
            }],
            "text": item.worklist_label,
        },
        "description": item.procedure_step_label,
        "focus": {
            "reference": format!("ImagingStudy/{}", item.study_instance_uid),
        },
        "for": build_patient_reference(&item.patient_id, &item.patient_name),
        "authoredOn": unix_secs_to_iso8601_utc(item.created_at_unix_secs),
        "lastModified": unix_secs_to_iso8601_utc(item.updated_at_unix_secs),
    });

    if let Some(map) = out.as_object_mut() {
        if let Some(owner) = item.assigned_to.as_deref().filter(|s| !s.is_empty()) {
            map.insert("owner".to_string(), json!({ "display": owner }));
        }
        if let Some(reason) = item.cancellation_reason.as_deref().filter(|s| !s.is_empty()) {
            map.insert("statusReason".to_string(), json!({ "text": reason }));
        }
        if !inputs.is_empty() {
            map.insert("input".to_string(), Value::Array(inputs));
        }
        if let Some(summary) = item.output_summary.as_deref().filter(|s| !s.is_empty()) {
            map.insert(
                "output".to_string(),
                json!([{
                    "type": { "text": "ResultSummary" },
                    "valueString": summary,
                }]),
            );
        }
    }

    out
}

fn extract_task_identifier(doc: &Value, expected_system: &str) -> Option<String> {
    let items = doc.get("identifier")?.as_array()?;
    for item in items {
        let sys = item.get("system").and_then(Value::as_str).unwrap_or("");
        if sys == expected_system {
            if let Some(val) = item.get("value").and_then(Value::as_str) {
                let clean = val.trim();
                let stripped = clean.strip_prefix("urn:oid:").unwrap_or(clean);
                if !stripped.is_empty() {
                    return Some(stripped.to_string());
                }
            }
        }
    }
    None
}

fn extract_task_input_string(doc: &Value, expected_type: &str) -> Option<String> {
    let inputs = doc.get("input")?.as_array()?;
    for entry in inputs {
        let type_text = entry
            .get("type")
            .and_then(|t| t.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if type_text.eq_ignore_ascii_case(expected_type) {
            if let Some(v) = entry.get("valueString").and_then(Value::as_str) {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn extract_task_output_string(doc: &Value) -> Option<String> {
    let outputs = doc.get("output")?.as_array()?;
    for entry in outputs {
        if let Some(v) = entry.get("valueString").and_then(Value::as_str) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn strip_study_ref(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("ImagingStudy/")
        .or_else(|| trimmed.strip_prefix("urn:oid:"))
        .unwrap_or(trimmed)
        .to_string()
}

/// Parses an HL7 FHIR R4 `Task` JSON body into a `CreateUpsWorkitemRequest`.
pub fn parse_fhir_task_create(doc: &Value) -> Result<CreateUpsWorkitemRequest, String> {
    if let Some(rt) = doc.get("resourceType").and_then(Value::as_str) {
        if rt != "Task" {
            return Err(format!("expected resourceType \"Task\", got {rt:?}"));
        }
    }

    if let Some(st) = doc.get("status").and_then(Value::as_str) {
        let parsed = fhir_task_status_to_ups(st)?;
        if parsed != UpsState::Scheduled {
            return Err(format!(
                "new FHIR Task must start in an open requested status (got {st:?})"
            ));
        }
    }

    let study_raw = doc
        .get("focus")
        .and_then(|f| {
            f.get("reference")
                .and_then(Value::as_str)
                .or_else(|| f.get("identifier").and_then(|i| i.get("value")).and_then(Value::as_str))
        })
        .map(strip_study_ref)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "Task.focus.reference (e.g. \"ImagingStudy/<StudyInstanceUID>\") is required"
                .to_string()
        })?;

    let priority = doc
        .get("priority")
        .and_then(Value::as_str)
        .map(|p| fhir_priority_to_ups(p).map(|u| u.as_str().to_string()))
        .transpose()?;

    let workitem_uid = doc
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| extract_task_identifier(doc, "urn:dicom:uid"));

    let worklist_label = doc
        .get("code")
        .and_then(|c| {
            c.get("text")
                .and_then(Value::as_str)
                .or_else(|| {
                    c.get("coding")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(|item| item.get("code").and_then(Value::as_str))
                })
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let procedure_step_label = doc
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let patient_id = doc
        .get("for")
        .and_then(|f| {
            f.get("identifier")
                .and_then(|i| i.get("value"))
                .and_then(Value::as_str)
                .or_else(|| {
                    f.get("reference")
                        .and_then(Value::as_str)
                        .map(|r| r.strip_prefix("Patient/").unwrap_or(r))
                })
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let patient_name = doc
        .get("for")
        .and_then(|f| f.get("display"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let assigned_to = doc
        .get("owner")
        .and_then(|o| {
            o.get("display")
                .and_then(Value::as_str)
                .or_else(|| o.get("reference").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let series_instance_uid = extract_task_input_string(doc, "SeriesInstanceUID");
    let modality = extract_task_input_string(doc, "Modality");

    Ok(CreateUpsWorkitemRequest {
        workitem_uid,
        priority,
        procedure_step_label,
        worklist_label,
        study_instance_uid: Some(study_raw),
        series_instance_uid,
        patient_id,
        patient_name,
        modality,
        assigned_to,
        ..Default::default()
    })
}

/// Parses an HL7 FHIR R4 `Task` update JSON body into a `ChangeUpsStateRequest`.
pub fn parse_fhir_task_update(doc: &Value) -> Result<ChangeUpsStateRequest, String> {
    if let Some(rt) = doc.get("resourceType").and_then(Value::as_str) {
        if rt != "Task" {
            return Err(format!("expected resourceType \"Task\", got {rt:?}"));
        }
    }

    let status_raw = doc
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| "Task.status is required for Task update".to_string())?;
    let ups_state = fhir_task_status_to_ups(status_raw)?;

    let transaction_uid = extract_task_identifier(doc, "urn:dicom:ups-transaction-uid");
    let assigned_to = doc
        .get("owner")
        .and_then(|o| {
            o.get("display")
                .and_then(Value::as_str)
                .or_else(|| o.get("reference").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let output_summary = extract_task_output_string(doc).or_else(|| {
        doc.get("note")
            .and_then(Value::as_array)
            .and_then(|n| n.first())
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });
    let cancellation_reason = doc
        .get("statusReason")
        .and_then(|r| {
            r.get("text").and_then(Value::as_str).or_else(|| {
                r.get("coding")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|c| c.get("display").and_then(Value::as_str))
            })
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Ok(ChangeUpsStateRequest {
        state: ups_state.as_str().to_string(),
        transaction_uid,
        assigned_to,
        output_summary,
        cancellation_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_study() -> StudySummary {
        StudySummary {
            study_instance_uid: "1.2.826.0.1.3680043.10.5432.1001".to_string(),
            patient_id: "PAT-001".to_string(),
            patient_name: "Rivera^Elena".to_string(),
            accession_number: "ACC-100".to_string(),
            study_date: "20261115".to_string(),
            study_description: "CT Chest".to_string(),
            modalities: vec!["CT".to_string(), "SR".to_string()],
            max_score: None,
            series: vec![
                SeriesSummary {
                    study_instance_uid: "1.2.826.0.1.3680043.10.5432.1001".to_string(),
                    series_instance_uid: "1.2.826.0.1.3680043.10.5432.1001.1".to_string(),
                    patient_id: "PAT-001".to_string(),
                    patient_name: "Rivera^Elena".to_string(),
                    accession_number: "ACC-100".to_string(),
                    study_date: "20261115".to_string(),
                    study_description: "CT Chest".to_string(),
                    modality: "CT".to_string(),
                    body_part_examined: "CHEST".to_string(),
                    series_number: 1,
                    series_description: "Axial Lung".to_string(),
                    instance_count: 64,
                    frame_count: 64,
                    rows: 192,
                    columns: 192,
                    spacing_x_mm: 1.25,
                    spacing_y_mm: 1.25,
                    spacing_z_mm: 2.5,
                    window_center_default: -600.0,
                    window_width_default: 1500.0,
                    is_volumetric: true,
                    sr_text: String::new(),
                    cohort_tags: vec![],
                    thumbnail_url: None,
                    score: None,
                    ..Default::default()
                },
                SeriesSummary {
                    study_instance_uid: "1.2.826.0.1.3680043.10.5432.1001".to_string(),
                    series_instance_uid: "1.2.826.0.1.3680043.10.5432.1001.2".to_string(),
                    patient_id: "PAT-001".to_string(),
                    patient_name: "Rivera^Elena".to_string(),
                    accession_number: "ACC-100".to_string(),
                    study_date: "20261115".to_string(),
                    study_description: "CT Chest".to_string(),
                    modality: "SR".to_string(),
                    body_part_examined: "CHEST".to_string(),
                    series_number: 2,
                    series_description: "Lung-RADS SR".to_string(),
                    instance_count: 1,
                    frame_count: 0,
                    rows: 0,
                    columns: 0,
                    spacing_x_mm: 1.0,
                    spacing_y_mm: 1.0,
                    spacing_z_mm: 1.0,
                    window_center_default: 40.0,
                    window_width_default: 400.0,
                    is_volumetric: false,
                    sr_text: "Lung-RADS 4B suspicious nodule".to_string(),
                    cohort_tags: vec![],
                    thumbnail_url: None,
                    score: None,
                    ..Default::default()
                },
            ],
        }
    }

    #[test]
    fn fhir_date_conversion_and_search_operators() {
        assert_eq!(dicom_date_to_fhir("20261115").as_deref(), Some("2026-11-15"));
        assert_eq!(dicom_date_to_fhir("invalid"), None);
        assert!(match_fhir_date_param("20261115", "2026-11").unwrap());
        assert!(match_fhir_date_param("20261115", "ge2026-01-01").unwrap());
        assert!(!match_fhir_date_param("20261115", "lt2026-01-01").unwrap());
        assert!(match_fhir_date_param("20261115", "ne2025").unwrap());
    }

    #[test]
    fn fhir_imaging_study_and_diagnostic_report_link_wado_rs() {
        let st = sample_study();
        let img = build_imaging_study(&st, "https://tomo.example.org");
        assert_eq!(img["resourceType"], "ImagingStudy");
        assert_eq!(img["started"], "2026-11-15");
        assert_eq!(img["numberOfSeries"], 2);
        assert_eq!(img["numberOfInstances"], 65);
        assert_eq!(
            img["contained"][0]["address"],
            "https://tomo.example.org/dicomweb/studies/1.2.826.0.1.3680043.10.5432.1001"
        );

        let dr = build_diagnostic_report(&st, &st.series[1]);
        assert_eq!(dr["resourceType"], "DiagnosticReport");
        assert_eq!(
            dr["imagingStudy"][0]["reference"],
            "ImagingStudy/1.2.826.0.1.3680043.10.5432.1001"
        );
        assert_eq!(dr["conclusion"], "Lung-RADS 4B suspicious nodule");
    }

    #[test]
    fn fhir_task_ups_round_trip_and_capability_statement() {
        let cap = build_capability_statement("0.17.0");
        let resources = cap["rest"][0]["resource"].as_array().unwrap();
        assert!(resources.iter().any(|r| r["type"] == "Task"));

        for st in [
            UpsState::Scheduled,
            UpsState::InProgress,
            UpsState::Completed,
            UpsState::Canceled,
        ] {
            let fhir_status = ups_state_to_fhir_task_status(st);
            assert_eq!(fhir_task_status_to_ups(fhir_status).unwrap(), st);
        }
        for pr in [UpsPriority::High, UpsPriority::Medium, UpsPriority::Low] {
            let fhir_pr = ups_priority_to_fhir(pr);
            assert_eq!(fhir_priority_to_ups(fhir_pr).unwrap(), pr);
        }

        let item = UpsWorkitem {
            workitem_uid: "2.25.99991".to_string(),
            state: UpsState::InProgress,
            transaction_uid: Some("2.25.99992".to_string()),
            priority: UpsPriority::High,
            procedure_step_label: "CT Lung Triage".to_string(),
            worklist_label: "AI_TRIAGE".to_string(),
            study_instance_uid: "1.2.826.0.1.3680043.10.5432.1001".to_string(),
            series_instance_uid: Some("1.2.826.0.1.3680043.10.5432.1001.1".to_string()),
            patient_id: "PAT-001".to_string(),
            patient_name: "Rivera^Elena".to_string(),
            modality: "CT".to_string(),
            assigned_to: Some("radiologist-a".to_string()),
            accession_number: None,
            scheduled_date: None,
            output_summary: None,
            cancellation_reason: None,
            created_at_unix_secs: 1_765_540_000,
            updated_at_unix_secs: 1_765_540_120,
        };
        let task = build_fhir_task(&item, "https://tomo.example.org");
        assert_eq!(task["resourceType"], "Task");
        assert_eq!(task["status"], "in-progress");
        assert_eq!(task["priority"], "stat");
        assert_eq!(
            task["focus"]["reference"],
            "ImagingStudy/1.2.826.0.1.3680043.10.5432.1001"
        );
        assert_eq!(task["owner"]["display"], "radiologist-a");

        let upd = parse_fhir_task_update(&json!({
            "resourceType": "Task",
            "status": "completed",
            "identifier": [{
                "system": "urn:dicom:ups-transaction-uid",
                "value": "urn:oid:2.25.99992"
            }],
            "output": [{
                "type": { "text": "ResultSummary" },
                "valueString": "Nodule measured"
            }]
        }))
        .unwrap();
        assert_eq!(upd.state, "COMPLETED");
        assert_eq!(upd.transaction_uid.as_deref(), Some("2.25.99992"));
        assert_eq!(upd.output_summary.as_deref(), Some("Nodule measured"));
    }

    #[test]
    fn fhir_document_reference_for_pdf_and_kos_manifest() {
        use crate::kos::KosTitleCode;

        let study = StudySummary {
            study_instance_uid: "1.2.826.0.1.3680043.10.5432.1001".to_string(),
            patient_id: "PAT-DOC-1".to_string(),
            patient_name: "Chen^Lin".to_string(),
            accession_number: "ACC-DOC-1".to_string(),
            study_date: "20261201".to_string(),
            study_description: "CT Chest".to_string(),
            modalities: vec!["CT".to_string(), "DOC".to_string(), "KO".to_string()],
            max_score: None,
            series: Vec::new(),
        };

        let pdf = EncapsulatedPdfSummary {
            study_instance_uid: study.study_instance_uid.clone(),
            series_instance_uid: "2.25.10".to_string(),
            sop_instance_uid: "2.25.11".to_string(),
            document_title: "Pathology Report".to_string(),
            mime_type: "application/pdf".to_string(),
            byte_length: 1234,
            content_date: "20261202".to_string(),
            series_description: "Pathology".to_string(),
            referenced_series_uids: vec!["1.2.3".to_string()],
        };
        let pdf_doc = build_pdf_document_reference(&study, &pdf, "https://tomo.example.org/");
        assert_eq!(pdf_doc["resourceType"], "DocumentReference");
        assert_eq!(pdf_doc["id"], "2.25.11");
        assert_eq!(pdf_doc["date"], "2026-12-02");
        assert_eq!(
            pdf_doc["content"][0]["attachment"]["contentType"],
            "application/pdf"
        );
        assert_eq!(
            pdf_doc["content"][0]["attachment"]["url"],
            "https://tomo.example.org/api/studies/1.2.826.0.1.3680043.10.5432.1001/series/2.25.10/instances/2.25.11/pdf"
        );
        assert_eq!(
            pdf_doc["context"]["related"][0]["reference"],
            "ImagingStudy/1.2.826.0.1.3680043.10.5432.1001"
        );

        let kos = KosSummary {
            study_instance_uid: study.study_instance_uid.clone(),
            kos_series_instance_uid: "2.25.20".to_string(),
            kos_sop_instance_uid: "2.25.21".to_string(),
            series_description: "KOS: Manifest".to_string(),
            content_date: "20261203".to_string(),
            content_time: "093000".to_string(),
            title: KosTitleCode {
                code_value: "113030".to_string(),
                coding_scheme_designator: "DCM".to_string(),
                code_meaning: "Manifest".to_string(),
            },
            description: "IHE XDS-I.b Manifest".to_string(),
            retrieve_ae_title: Some("TOMO_PACS".to_string()),
            referenced_series_uids: vec!["1.2.3".to_string()],
            referenced_objects: Vec::new(),
        };
        let kos_doc = build_kos_document_reference(&study, &kos, "https://tomo.example.org");
        assert_eq!(kos_doc["resourceType"], "DocumentReference");
        assert_eq!(kos_doc["id"], "2.25.21");
        assert_eq!(kos_doc["date"], "2026-12-03");
        assert_eq!(kos_doc["type"]["coding"][0]["code"], "113030");
        assert_eq!(kos_doc["content"][0]["format"]["code"], "urn:ihe:rad:KOS:2006");
        assert_eq!(
            kos_doc["content"][0]["attachment"]["url"],
            "https://tomo.example.org/api/studies/1.2.826.0.1.3680043.10.5432.1001/key-objects/2.25.20/2.25.21/dicom"
        );
        assert_eq!(pdf_doc["subject"]["reference"], "Patient/PAT-DOC-1");
        assert_eq!(kos_doc["subject"]["reference"], "Patient/PAT-DOC-1");
    }

    #[test]
    fn fhir_patient_helpers_builder_and_references() {
        assert_eq!(fhir_patient_logical_id("PAT-ONC-001"), "PAT-ONC-001");
        let dirty = fhir_patient_logical_id("PAT / 123_abc");
        assert!(dirty.len() <= 64);
        assert!(dirty
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'));
        assert_eq!(dirty, fhir_patient_logical_id("PAT / 123_abc"));
        assert_ne!(dirty, fhir_patient_logical_id("PAT / 123_abd"));

        let long_id = "A".repeat(80);
        let hashed_long = fhir_patient_logical_id(&long_id);
        assert!(hashed_long.len() <= 64);
        assert!(hashed_long
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'));

        assert_eq!(dicom_sex_to_fhir_gender("M"), Some("male"));
        assert_eq!(dicom_sex_to_fhir_gender(" f "), Some("female"));
        assert_eq!(dicom_sex_to_fhir_gender("O"), Some("other"));
        assert_eq!(dicom_sex_to_fhir_gender("U"), Some("unknown"));
        assert_eq!(dicom_sex_to_fhir_gender("X"), None);

        let hn = parse_dicom_pn_to_fhir_human_name("Rivera^Elena^M^Dr.^MD").unwrap();
        assert_eq!(hn["use"], "official");
        assert_eq!(hn["family"], "Rivera");
        assert_eq!(hn["given"], json!(["Elena", "M"]));
        assert_eq!(hn["prefix"], json!(["Dr."]));
        assert_eq!(hn["suffix"], json!(["MD"]));
        assert_eq!(hn["text"], "Dr. Elena M Rivera MD");

        let hn_multi = parse_dicom_pn_to_fhir_human_name("Doe^John=山田^太郎").unwrap();
        assert_eq!(hn_multi["family"], "Doe");
        assert_eq!(hn_multi["given"], json!(["John"]));
        assert_eq!(hn_multi["text"], "John Doe");

        let hn_plain = parse_dicom_pn_to_fhir_human_name("Jane Doe").unwrap();
        assert_eq!(hn_plain["text"], "Jane Doe");
        assert!(hn_plain.get("family").is_none());
        assert!(parse_dicom_pn_to_fhir_human_name("   ").is_none());

        let pat = build_patient(&FhirPatientRecord {
            patient_id: "PAT-001".to_string(),
            patient_name: "Rivera^Elena".to_string(),
            birth_date: Some("19780415".to_string()),
            sex: Some("F".to_string()),
        });
        assert_eq!(pat["resourceType"], "Patient");
        assert_eq!(pat["id"], "PAT-001");
        assert_eq!(pat["active"], true);
        assert_eq!(pat["identifier"][0]["value"], "PAT-001");
        assert_eq!(pat["identifier"][0]["type"]["coding"][0]["code"], "MR");
        assert_eq!(pat["name"][0]["family"], "Rivera");
        assert_eq!(pat["gender"], "female");
        assert_eq!(pat["birthDate"], "1978-04-15");

        let cap = build_capability_statement("0.31.0");
        let pat_cap = cap["rest"][0]["resource"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["type"] == "Patient")
            .expect("Patient capability");
        assert_eq!(pat_cap["operation"][0]["name"], "everything");

        let st = sample_study();
        let img = build_imaging_study(&st, "https://tomo.example.org");
        assert_eq!(img["subject"]["reference"], "Patient/PAT-001");
        let dr = build_diagnostic_report(&st, &st.series[1]);
        assert_eq!(dr["subject"]["reference"], "Patient/PAT-001");
    }
}
