use std::collections::BTreeSet;

use serde_json::{json, Value};

use crate::store::{SeriesSummary, StudySummary};

pub const FHIR_JSON_CONTENT_TYPE: &str = "application/fhir+json; charset=utf-8";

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
            "name": "Tomo (dicom-lance)",
            "version": version
        },
        "format": ["json", "application/fhir+json"],
        "rest": [{
            "mode": "server",
            "documentation": "Read-only HL7 FHIR R4 Imaging Bridge over Lance v2.2 DICOMweb lakehouse",
            "resource": [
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
        "subject": {
            "identifier": {
                "value": study.patient_id,
            },
            "display": study.patient_name,
        },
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
        "subject": {
            "identifier": {
                "value": study.patient_id,
            },
            "display": study.patient_name,
        },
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
}
