use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, DicomValue, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use serde::{Deserialize, Serialize};

use crate::dimse::{send_mwl_find_to_destination, validate_ae_title, DimseOutboundTlsConfig};
use crate::spool::sha256_hex;
use crate::stow_client::is_stow_destination_uri;

const DEFAULT_MWL_LIMIT: usize = 100;
const MAX_MWL_LIMIT: usize = 500;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MwlQueryRequest {
    pub source_ae: String,
    #[serde(default)]
    pub scheduled_station_ae: Option<String>,
    #[serde(default)]
    pub modality: Option<String>,
    #[serde(default)]
    pub scheduled_date: Option<String>,
    #[serde(default)]
    pub accession_number: Option<String>,
    #[serde(default)]
    pub patient_id: Option<String>,
    #[serde(default)]
    pub study_instance_uid: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MwlWorklistItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patient_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patient_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patient_birth_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patient_sex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accession_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_instance_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_uid_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_procedure_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_procedure_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referring_physician_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_station_ae: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_start_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_start_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_procedure_step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_procedure_step_description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MwlQueryResponse {
    pub source_ae: String,
    pub count: usize,
    pub items: Vec<MwlWorklistItem>,
}

/// Validates a DICOM `DA` date or date range (`YYYYMMDD`, `YYYYMMDD-`, `-YYYYMMDD`, `YYYYMMDD-YYYYMMDD`).
pub fn validate_mwl_date_range(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("scheduled_date must not be empty".to_string());
    }
    let is_yyyymmdd = |s: &str| s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit());
    if is_yyyymmdd(trimmed) {
        return Ok(trimmed.to_string());
    }
    if let Some((start, end)) = trimmed.split_once('-') {
        if end.contains('-') {
            return Err(format!("invalid DICOM date range {raw:?}"));
        }
        let start_ok = start.is_empty() || is_yyyymmdd(start);
        let end_ok = end.is_empty() || is_yyyymmdd(end);
        if (start.is_empty() && end.is_empty()) || !start_ok || !end_ok {
            return Err(format!(
                "invalid DICOM date range {raw:?}; expected YYYYMMDD, YYYYMMDD-, -YYYYMMDD, or YYYYMMDD-YYYYMMDD"
            ));
        }
        return Ok(trimmed.to_string());
    }
    Err(format!(
        "invalid DICOM date {raw:?}; expected YYYYMMDD or YYYYMMDD-YYYYMMDD"
    ))
}

fn clean_opt(raw: &Option<String>) -> Option<&str> {
    raw.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Builds a PS3.4 Annex K Modality Worklist `C-FIND` identifier dataset.
///
/// MWL queries omit `QueryRetrieveLevel` (`0008,0052`) and place station/modality/date keys
/// inside `ScheduledProcedureStepSequence` (`0040,0100`).
pub fn build_mwl_cfind_dataset(req: &MwlQueryRequest) -> Result<InMemDicomObject, String> {
    let mut query = InMemDicomObject::new_empty();

    let patient_id = clean_opt(&req.patient_id).unwrap_or("");
    let accession = clean_opt(&req.accession_number).unwrap_or("");
    let study_uid = clean_opt(&req.study_instance_uid).unwrap_or("");
    let modality = clean_opt(&req.modality)
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_default();
    let station_ae = match clean_opt(&req.scheduled_station_ae) {
        Some(ae) => validate_ae_title(ae).map_err(|e| format!("invalid scheduled_station_ae: {e}"))?,
        None => String::new(),
    };
    let sched_date = match clean_opt(&req.scheduled_date) {
        Some(d) => validate_mwl_date_range(d)?,
        None => String::new(),
    };

    // Top-level matching and return keys.
    query.put_element(DataElement::new(
        tags::PATIENT_ID,
        VR::LO,
        PrimitiveValue::from(patient_id),
    ));
    query.put_element(DataElement::new(
        tags::PATIENT_NAME,
        VR::PN,
        PrimitiveValue::from(""),
    ));
    query.put_element(DataElement::new(
        tags::PATIENT_BIRTH_DATE,
        VR::DA,
        PrimitiveValue::from(""),
    ));
    query.put_element(DataElement::new(
        tags::PATIENT_SEX,
        VR::CS,
        PrimitiveValue::from(""),
    ));
    query.put_element(DataElement::new(
        tags::ACCESSION_NUMBER,
        VR::SH,
        PrimitiveValue::from(accession),
    ));
    query.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(study_uid),
    ));
    query.put_element(DataElement::new(
        tags::REQUESTED_PROCEDURE_ID,
        VR::SH,
        PrimitiveValue::from(""),
    ));
    query.put_element(DataElement::new(
        tags::REQUESTED_PROCEDURE_DESCRIPTION,
        VR::LO,
        PrimitiveValue::from(""),
    ));
    query.put_element(DataElement::new(
        tags::REFERRING_PHYSICIAN_NAME,
        VR::PN,
        PrimitiveValue::from(""),
    ));

    // Scheduled Procedure Step Sequence (0040,0100).
    let mut sps_item = InMemDicomObject::new_empty();
    sps_item.put_element(DataElement::new(
        tags::MODALITY,
        VR::CS,
        PrimitiveValue::from(modality.as_str()),
    ));
    sps_item.put_element(DataElement::new(
        tags::SCHEDULED_STATION_AE_TITLE,
        VR::AE,
        PrimitiveValue::from(station_ae.as_str()),
    ));
    sps_item.put_element(DataElement::new(
        tags::SCHEDULED_PROCEDURE_STEP_START_DATE,
        VR::DA,
        PrimitiveValue::from(sched_date.as_str()),
    ));
    sps_item.put_element(DataElement::new(
        tags::SCHEDULED_PROCEDURE_STEP_START_TIME,
        VR::TM,
        PrimitiveValue::from(""),
    ));
    sps_item.put_element(DataElement::new(
        tags::SCHEDULED_PROCEDURE_STEP_ID,
        VR::SH,
        PrimitiveValue::from(""),
    ));
    sps_item.put_element(DataElement::new(
        tags::SCHEDULED_PROCEDURE_STEP_DESCRIPTION,
        VR::LO,
        PrimitiveValue::from(""),
    ));

    query.put_element(DataElement::new(
        tags::SCHEDULED_PROCEDURE_STEP_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![sps_item]),
    ));

    Ok(query)
}

fn opt_clean_str(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    obj.element_opt(tag)
        .ok()
        .flatten()
        .and_then(|e| e.to_str().ok())
        .map(|s| s.trim().trim_end_matches('\0').trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parses a single MWL `C-FIND-RSP` identifier dataset into an [`MwlWorklistItem`].
pub fn parse_mwl_cfind_response(obj: &InMemDicomObject) -> MwlWorklistItem {
    let study_instance_uid = opt_clean_str(obj, tags::STUDY_INSTANCE_UID);
    let study_uid_sha256 = study_instance_uid.as_deref().map(sha256_hex);

    let sps_item = obj
        .element_opt(tags::SCHEDULED_PROCEDURE_STEP_SEQUENCE)
        .ok()
        .flatten()
        .and_then(|elem| match elem.value() {
            DicomValue::Sequence(seq) => seq.items().first(),
            _ => None,
        });

    MwlWorklistItem {
        patient_id: opt_clean_str(obj, tags::PATIENT_ID),
        patient_name: opt_clean_str(obj, tags::PATIENT_NAME),
        patient_birth_date: opt_clean_str(obj, tags::PATIENT_BIRTH_DATE),
        patient_sex: opt_clean_str(obj, tags::PATIENT_SEX),
        accession_number: opt_clean_str(obj, tags::ACCESSION_NUMBER),
        study_instance_uid,
        study_uid_sha256,
        requested_procedure_id: opt_clean_str(obj, tags::REQUESTED_PROCEDURE_ID),
        requested_procedure_description: opt_clean_str(obj, tags::REQUESTED_PROCEDURE_DESCRIPTION),
        referring_physician_name: opt_clean_str(obj, tags::REFERRING_PHYSICIAN_NAME),
        scheduled_station_ae: sps_item.and_then(|s| opt_clean_str(s, tags::SCHEDULED_STATION_AE_TITLE)),
        scheduled_start_date: sps_item
            .and_then(|s| opt_clean_str(s, tags::SCHEDULED_PROCEDURE_STEP_START_DATE)),
        scheduled_start_time: sps_item
            .and_then(|s| opt_clean_str(s, tags::SCHEDULED_PROCEDURE_STEP_START_TIME)),
        modality: sps_item.and_then(|s| opt_clean_str(s, tags::MODALITY)),
        scheduled_procedure_step_id: sps_item
            .and_then(|s| opt_clean_str(s, tags::SCHEDULED_PROCEDURE_STEP_ID)),
        scheduled_procedure_step_description: sps_item
            .and_then(|s| opt_clean_str(s, tags::SCHEDULED_PROCEDURE_STEP_DESCRIPTION)),
    }
}

/// Executes a Modality Worklist `C-FIND` query against a DIMSE peer.
pub async fn query_mwl_peer(
    dest_spec: &str,
    local_ae: &str,
    req: &MwlQueryRequest,
    outbound_tls: Option<&DimseOutboundTlsConfig>,
) -> Result<MwlQueryResponse, String> {
    let source_ae = req.source_ae.trim().to_string();
    if source_ae.is_empty() {
        return Err("source_ae must not be empty".to_string());
    }
    if is_stow_destination_uri(dest_spec) {
        return Err(format!(
            "peer {source_ae} uses STOW-RS and does not support DIMSE MWL C-FIND"
        ));
    }
    let query = build_mwl_cfind_dataset(req)?;
    let limit = req
        .limit
        .unwrap_or(DEFAULT_MWL_LIMIT)
        .clamp(1, MAX_MWL_LIMIT);

    let matches =
        send_mwl_find_to_destination(dest_spec, local_ae, &source_ae, &query, outbound_tls)
            .await
            .map_err(|e| format!("MWL C-FIND query to {source_ae} failed: {e}"))?;

    let mut items: Vec<MwlWorklistItem> = matches
        .iter()
        .take(limit)
        .map(parse_mwl_cfind_response)
        .collect();
    items.shrink_to_fit();

    Ok(MwlQueryResponse {
        source_ae,
        count: items.len(),
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_mwl_dataset_without_query_retrieve_level_and_validates_dates() {
        assert_eq!(validate_mwl_date_range("20261222").unwrap(), "20261222");
        assert_eq!(validate_mwl_date_range("20261201-20261231").unwrap(), "20261201-20261231");
        assert_eq!(validate_mwl_date_range("20261201-").unwrap(), "20261201-");
        assert_eq!(validate_mwl_date_range("-20261231").unwrap(), "-20261231");
        for bad in ["", "-", "2026-12-22", "202612", "20261201-202612"] {
            assert!(validate_mwl_date_range(bad).is_err(), "expected error for {bad:?}");
        }

        let req = MwlQueryRequest {
            source_ae: "RIS_MWL".to_string(),
            scheduled_station_ae: Some("CT_01".to_string()),
            modality: Some("ct".to_string()),
            scheduled_date: Some("20261222".to_string()),
            accession_number: Some("ACC-1001".to_string()),
            ..MwlQueryRequest::default()
        };
        let ds = build_mwl_cfind_dataset(&req).unwrap();
        assert!(ds.element_opt(tags::QUERY_RETRIEVE_LEVEL).unwrap().is_none());
        assert_eq!(opt_clean_str(&ds, tags::ACCESSION_NUMBER).as_deref(), Some("ACC-1001"));

        let sps_elem = ds.element(tags::SCHEDULED_PROCEDURE_STEP_SEQUENCE).unwrap();
        let DicomValue::Sequence(seq) = sps_elem.value() else {
            panic!("expected SPS sequence");
        };
        assert_eq!(seq.items().len(), 1);
        let sps = &seq.items()[0];
        assert_eq!(opt_clean_str(sps, tags::MODALITY).as_deref(), Some("CT"));
        assert_eq!(
            opt_clean_str(sps, tags::SCHEDULED_STATION_AE_TITLE).as_deref(),
            Some("CT_01")
        );
        assert_eq!(
            opt_clean_str(sps, tags::SCHEDULED_PROCEDURE_STEP_START_DATE).as_deref(),
            Some("20261222")
        );
    }

    #[test]
    fn parses_mwl_response_and_hashes_study_uid() {
        let mut sps = InMemDicomObject::new_empty();
        sps.put_element(DataElement::new(tags::MODALITY, VR::CS, PrimitiveValue::from("MR")));
        sps.put_element(DataElement::new(
            tags::SCHEDULED_STATION_AE_TITLE,
            VR::AE,
            PrimitiveValue::from("MR_02 "),
        ));
        sps.put_element(DataElement::new(
            tags::SCHEDULED_PROCEDURE_STEP_DESCRIPTION,
            VR::LO,
            PrimitiveValue::from("MR BRAIN W/WO"),
        ));

        let mut obj = InMemDicomObject::new_empty();
        obj.put_element(DataElement::new(
            tags::PATIENT_ID,
            VR::LO,
            PrimitiveValue::from("PAT-42"),
        ));
        obj.put_element(DataElement::new(
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from("1.2.3.4.55\0"),
        ));
        obj.put_element(DataElement::new(
            tags::SCHEDULED_PROCEDURE_STEP_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![sps]),
        ));

        let item = parse_mwl_cfind_response(&obj);
        assert_eq!(item.patient_id.as_deref(), Some("PAT-42"));
        assert_eq!(item.study_instance_uid.as_deref(), Some("1.2.3.4.55"));
        assert_eq!(item.study_uid_sha256.as_deref(), Some(sha256_hex("1.2.3.4.55").as_str()));
        assert_eq!(item.modality.as_deref(), Some("MR"));
        assert_eq!(item.scheduled_station_ae.as_deref(), Some("MR_02"));
        assert_eq!(
            item.scheduled_procedure_step_description.as_deref(),
            Some("MR BRAIN W/WO")
        );
    }

    #[tokio::test]
    async fn rejects_stow_rs_target_for_mwl_query() {
        let req = MwlQueryRequest {
            source_ae: "STOW_PEER".to_string(),
            ..MwlQueryRequest::default()
        };
        let err = query_mwl_peer("https://pacs.example.org/dicomweb/studies", "TOMO_GW", &req, None)
            .await
            .unwrap_err();
        assert!(err.contains("STOW-RS"), "unexpected error: {err}");
    }
}
