use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use dicom_core::header::Header;
use dicom_core::{DataElement, DicomValue, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_object::{from_reader, FileMetaTableBuilder, InMemDicomObject};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower::ServiceExt;

use tomo::api::{build_router, seed_phantoms_into_store};
use tomo::codecs::{TS_DEFLATED_EXPLICIT_VR_LE, TS_EXPLICIT_VR_LE, TS_IMPLICIT_VR_LE, TS_RLE_LOSSLESS};
use tomo::deid::{DeidConfig, DeidProfile};
use tomo::dimse::{
    send_c_find, send_c_store_part10_batch, serve_dimse_scp_with_shutdown, DimseConfig,
    APPLICATION_CONTEXT_UID, DEFAULT_C_GET_STORAGE_SOP_CLASSES, DEFAULT_C_GET_TRANSFER_SYNTAXES,
    DIMSE_STATUS_SUCCESS, IMPL_CLASS_UID, IMPL_VERSION_NAME, MODALITY_WORKLIST_FIND_UID,
    PATIENT_ROOT_QR_FIND_UID, PATIENT_ROOT_QR_GET_UID, PATIENT_ROOT_QR_MOVE_UID,
    STUDY_ROOT_QR_FIND_UID, STUDY_ROOT_QR_GET_UID, STUDY_ROOT_QR_MOVE_UID,
    SUPPORTED_DIMSE_TRANSFER_SYNTAXES, VERIFICATION_SOP_CLASS_UID,
};
use tomo::egress::{apply_egress_policy_to_part10, PeerEgressPolicy};
use tomo::gsps::{build_gsps_part10, CreateGspsRequest, GspsTextAnnotation, GSPS_SOP_CLASS_UID};
use tomo::metrics::AppMetrics;
use tomo::phantom::{
    generate_phantom_dicom_files, CT_SEG_SERIES_UID, CT_SERIES_UID, CT_SR_SERIES_UID, CT_STUDY_UID,
    MR_SERIES_UID, MR_STUDY_UID,
};
use tomo::sc::SECONDARY_CAPTURE_SOP_CLASS_UID;
use tomo::seg::SEGMENTATION_STORAGE_UID;
use tomo::sr::{
    build_tid1500_measurement_sr, MeasurementInput, MeasurementSrRequest, MeasurementToolKind,
};
use tomo::store::DicomLanceStore;

fn assert_valid_dicom_uid(uid: &str, label: &str) {
    assert!(!uid.is_empty(), "{label}: UID must not be empty");
    assert!(
        uid.len() <= 64,
        "{label}: UID exceeds 64 chars ({}): {uid}",
        uid.len()
    );
    assert!(
        !uid.starts_with('.') && !uid.ends_with('.'),
        "{label}: UID must not start or end with '.': {uid}"
    );
    for comp in uid.split('.') {
        assert!(!comp.is_empty(), "{label}: UID has empty component: {uid}");
        assert!(
            comp.bytes().all(|b| b.is_ascii_digit()),
            "{label}: UID contains non-digit chars: {uid}"
        );
        if comp.len() > 1 {
            assert!(
                !comp.starts_with('0'),
                "{label}: UID component has leading zero ({comp}): {uid}"
            );
        }
    }
}

fn opt_str(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    obj.element_opt(tag)
        .ok()
        .flatten()
        .and_then(|e| e.to_str().ok())
        .map(|s| s.trim().trim_end_matches('\0').trim().to_string())
}

fn collect_referenced_uids(obj: &InMemDicomObject, target_tag: Tag, out: &mut BTreeSet<String>) {
    for elem in obj.iter() {
        if elem.tag() == target_tag {
            if let Ok(s) = elem.to_str() {
                let clean = s.trim().trim_end_matches('\0').trim();
                if !clean.is_empty() {
                    out.insert(clean.to_string());
                }
            }
        }
        if let DicomValue::Sequence(seq) = elem.value() {
            for item in seq.items() {
                collect_referenced_uids(item, target_tag, out);
            }
        }
    }
}

struct SyntheticMeta<'a> {
    study_uid: &'a str,
    series_uid: &'a str,
    sop_uid: &'a str,
    patient_id: &'a str,
    patient_name: &'a str,
    study_description: &'a str,
    charset: Option<&'a str>,
}

fn build_synthetic_part10(
    meta: &SyntheticMeta<'_>,
    extra_tags: Vec<DataElement<InMemDicomObject>>,
) -> Vec<u8> {
    let mut obj = InMemDicomObject::new_empty();
    if let Some(cs) = meta.charset {
        obj.put_element(DataElement::new(
            tags::SPECIFIC_CHARACTER_SET,
            VR::CS,
            PrimitiveValue::from(cs),
        ));
    }
    obj.put_element(DataElement::new(
        tags::SOP_CLASS_UID,
        VR::UI,
        PrimitiveValue::from(uids::CT_IMAGE_STORAGE),
    ));
    obj.put_element(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(meta.sop_uid),
    ));
    obj.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(meta.study_uid),
    ));
    obj.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(meta.series_uid),
    ));
    obj.put_element(DataElement::new(
        tags::MODALITY,
        VR::CS,
        PrimitiveValue::from("CT"),
    ));
    obj.put_element(DataElement::new(
        tags::PATIENT_ID,
        VR::LO,
        PrimitiveValue::from(meta.patient_id),
    ));
    obj.put_element(DataElement::new(
        tags::PATIENT_NAME,
        VR::PN,
        PrimitiveValue::from(meta.patient_name),
    ));
    obj.put_element(DataElement::new(
        tags::STUDY_DATE,
        VR::DA,
        PrimitiveValue::from("20250415"),
    ));
    obj.put_element(DataElement::new(
        tags::STUDY_TIME,
        VR::TM,
        PrimitiveValue::from("120000"),
    ));
    obj.put_element(DataElement::new(
        tags::STUDY_DESCRIPTION,
        VR::LO,
        PrimitiveValue::from(meta.study_description),
    ));
    obj.put_element(DataElement::new(
        tags::SERIES_DESCRIPTION,
        VR::LO,
        PrimitiveValue::from("Axial Thin Slice"),
    ));
    obj.put_element(DataElement::new(
        tags::ACCESSION_NUMBER,
        VR::SH,
        PrimitiveValue::from("ACC-9001"),
    ));
    obj.put_element(DataElement::new(
        tags::REFERRING_PHYSICIAN_NAME,
        VR::PN,
        PrimitiveValue::from("Dr^Example"),
    ));
    obj.put_element(DataElement::new(
        tags::PATIENT_BIRTH_DATE,
        VR::DA,
        PrimitiveValue::from("19700102"),
    ));
    obj.put_element(DataElement::new(
        tags::PATIENT_SEX,
        VR::CS,
        PrimitiveValue::from("F"),
    ));
    obj.put_element(DataElement::new(
        tags::INSTITUTION_NAME,
        VR::LO,
        PrimitiveValue::from("Memorial Research Center"),
    ));
    obj.put_element(DataElement::new(
        tags::STUDY_ID,
        VR::SH,
        PrimitiveValue::from("1"),
    ));
    obj.put_element(DataElement::new(
        tags::SERIES_NUMBER,
        VR::IS,
        PrimitiveValue::from("1"),
    ));
    obj.put_element(DataElement::new(
        tags::INSTANCE_NUMBER,
        VR::IS,
        PrimitiveValue::from("1"),
    ));
    obj.put_element(DataElement::new(
        tags::SAMPLES_PER_PIXEL,
        VR::US,
        PrimitiveValue::from(1u16),
    ));
    obj.put_element(DataElement::new(
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        PrimitiveValue::from("MONOCHROME2"),
    ));
    obj.put_element(DataElement::new(
        tags::ROWS,
        VR::US,
        PrimitiveValue::from(8u16),
    ));
    obj.put_element(DataElement::new(
        tags::COLUMNS,
        VR::US,
        PrimitiveValue::from(8u16),
    ));
    obj.put_element(DataElement::new(
        tags::BITS_ALLOCATED,
        VR::US,
        PrimitiveValue::from(16u16),
    ));
    obj.put_element(DataElement::new(
        tags::BITS_STORED,
        VR::US,
        PrimitiveValue::from(16u16),
    ));
    obj.put_element(DataElement::new(
        tags::HIGH_BIT,
        VR::US,
        PrimitiveValue::from(15u16),
    ));
    obj.put_element(DataElement::new(
        tags::PIXEL_REPRESENTATION,
        VR::US,
        PrimitiveValue::from(1u16),
    ));
    let pixels = vec![0u8; 8 * 8 * 2];
    obj.put_element(DataElement::new(
        tags::PIXEL_DATA,
        VR::OW,
        PrimitiveValue::from(pixels),
    ));
    for elem in extra_tags {
        obj.put_element(elem);
    }

    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(meta.sop_uid)
                .implementation_class_uid(IMPL_CLASS_UID)
                .implementation_version_name(IMPL_VERSION_NAME),
        )
        .expect("build file meta");
    let mut out = Vec::new();
    file_obj.write_all(&mut out).expect("write part10");
    out
}

async fn get_first_sop_uid(
    app: &axum::Router,
    study_uid: &str,
    series_uid: &str,
) -> String {
    let uri = format!("/dicomweb/studies/{study_uid}/series/{series_uid}/instances");
    let res = app
        .clone()
        .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "QIDO instances failed for {uri}");
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let arr: Vec<Value> = serde_json::from_slice(&body).unwrap();
    assert!(!arr.is_empty(), "expected at least one instance in {series_uid}");
    arr[0]["00080018"]["Value"][0]
        .as_str()
        .expect("SOPInstanceUID in QIDO response")
        .to_string()
}

async fn fetch_wado_part10(
    app: &axum::Router,
    study_uid: &str,
    series_uid: &str,
    sop_uid: &str,
) -> Vec<u8> {
    let uri = format!(
        "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}"
    );
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&uri)
                .header(header::ACCEPT, "application/dicom")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "WADO retrieve failed for {uri}");
    res.into_body().collect().await.unwrap().to_bytes().to_vec()
}

fn validate_part10_common(label: &str, bytes: &[u8]) -> (dicom_object::DefaultDicomObject, String) {
    assert!(bytes.len() > 132, "{label}: Part-10 buffer too short");
    assert_eq!(&bytes[128..132], b"DICM", "{label}: missing PS3.10 DICM magic");

    let file_obj = from_reader(Cursor::new(bytes))
        .unwrap_or_else(|e| panic!("{label}: failed parsing Part-10 object: {e}"));
    let meta = file_obj.meta();
    let meta_sop_class = meta.media_storage_sop_class_uid.trim().trim_end_matches('\0');
    let meta_sop_inst = meta
        .media_storage_sop_instance_uid
        .trim()
        .trim_end_matches('\0');
    let ds_sop_class = opt_str(&file_obj, tags::SOP_CLASS_UID).expect("SOPClassUID");
    let ds_sop_inst = opt_str(&file_obj, tags::SOP_INSTANCE_UID).expect("SOPInstanceUID");
    assert_eq!(
        meta_sop_class, ds_sop_class,
        "{label}: File Meta SOPClassUID != Dataset SOPClassUID"
    );
    assert_eq!(
        meta_sop_inst, ds_sop_inst,
        "{label}: File Meta SOPInstanceUID != Dataset SOPInstanceUID"
    );

    assert_valid_dicom_uid(&ds_sop_class, &format!("{label} SOPClassUID"));
    assert_valid_dicom_uid(&ds_sop_inst, &format!("{label} SOPInstanceUID"));
    let study_uid = opt_str(&file_obj, tags::STUDY_INSTANCE_UID).expect("StudyInstanceUID");
    let series_uid = opt_str(&file_obj, tags::SERIES_INSTANCE_UID).expect("SeriesInstanceUID");
    assert_valid_dicom_uid(&study_uid, &format!("{label} StudyInstanceUID"));
    assert_valid_dicom_uid(&series_uid, &format!("{label} SeriesInstanceUID"));

    // Mandatory Type 1/2 Patient/Study/Series attributes
    assert!(
        opt_str(&file_obj, tags::MODALITY).is_some_and(|v| !v.is_empty()),
        "{label}: missing Modality"
    );
    for (tag, name) in [
        (tags::PATIENT_NAME, "PatientName"),
        (tags::PATIENT_ID, "PatientID"),
        (tags::STUDY_DATE, "StudyDate"),
        (tags::STUDY_TIME, "StudyTime"),
        (tags::REFERRING_PHYSICIAN_NAME, "ReferringPhysicianName"),
        (tags::ACCESSION_NUMBER, "AccessionNumber"),
        (tags::STUDY_ID, "StudyID"),
        (tags::SERIES_NUMBER, "SeriesNumber"),
        (tags::INSTANCE_NUMBER, "InstanceNumber"),
    ] {
        assert!(
            file_obj.element_opt(tag).ok().flatten().is_some(),
            "{label}: missing mandatory Type 1/2 attribute {name} ({:04X},{:04X})",
            tag.0,
            tag.1
        );
    }

    (file_obj, ds_sop_class)
}

#[test]
fn dcs_matches_compiled_sop_classes_and_transfer_syntaxes() {
    let dcs = std::fs::read_to_string("docs/DICOM_CONFORMANCE_STATEMENT.md")
        .expect("docs/DICOM_CONFORMANCE_STATEMENT.md must exist");

    let required_scalars = [
        ("APPLICATION_CONTEXT_UID", APPLICATION_CONTEXT_UID),
        ("VERIFICATION_SOP_CLASS_UID", VERIFICATION_SOP_CLASS_UID),
        ("IMPL_CLASS_UID", IMPL_CLASS_UID),
        ("IMPL_VERSION_NAME", IMPL_VERSION_NAME),
        ("PATIENT_ROOT_QR_FIND_UID", PATIENT_ROOT_QR_FIND_UID),
        ("PATIENT_ROOT_QR_GET_UID", PATIENT_ROOT_QR_GET_UID),
        ("PATIENT_ROOT_QR_MOVE_UID", PATIENT_ROOT_QR_MOVE_UID),
        ("STUDY_ROOT_QR_FIND_UID", STUDY_ROOT_QR_FIND_UID),
        ("STUDY_ROOT_QR_GET_UID", STUDY_ROOT_QR_GET_UID),
        ("STUDY_ROOT_QR_MOVE_UID", STUDY_ROOT_QR_MOVE_UID),
        ("MODALITY_WORKLIST_FIND_UID", MODALITY_WORKLIST_FIND_UID),
    ];
    for (name, val) in required_scalars {
        assert!(
            dcs.contains(val),
            "DCS missing constant {name} = {val}"
        );
    }

    for &ts in SUPPORTED_DIMSE_TRANSFER_SYNTAXES {
        assert!(
            dcs.contains(ts),
            "DCS missing SUPPORTED_DIMSE_TRANSFER_SYNTAXES entry {ts}"
        );
    }
    for &sop in DEFAULT_C_GET_STORAGE_SOP_CLASSES {
        assert!(
            dcs.contains(sop),
            "DCS missing DEFAULT_C_GET_STORAGE_SOP_CLASSES entry {sop}"
        );
    }
    for &ts in DEFAULT_C_GET_TRANSFER_SYNTAXES {
        assert!(
            dcs.contains(ts),
            "DCS missing DEFAULT_C_GET_TRANSFER_SYNTAXES entry {ts}"
        );
    }
}

#[tokio::test]
async fn ihe_rad_air_iod_conformance_ct_seg_sr_gsps_sc() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();
    let app = build_router(store.clone(), None);

    // Collect all CT SOPInstanceUIDs for referential integrity verification.
    let ct_inst_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ct_inst_res.status(), StatusCode::OK);
    let ct_inst_bytes = ct_inst_res.into_body().collect().await.unwrap().to_bytes();
    let ct_inst_json: Vec<Value> = serde_json::from_slice(&ct_inst_bytes).unwrap();
    let ct_sop_uids: BTreeSet<String> = ct_inst_json
        .iter()
        .filter_map(|v| v["00080018"]["Value"][0].as_str().map(str::to_string))
        .collect();
    assert!(!ct_sop_uids.is_empty());

    // Create GSPS presentation state via API.
    let gsps_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/presentation-states"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "label": "CONFORMANCE",
                        "description": "Conformance suite GSPS",
                        "creator_name": "Conformance^Bot",
                        "window_center": -600.0,
                        "window_width": 1500.0,
                        "text_annotations": [
                            { "text": "RUL nodule", "anchor_x": 0.5, "anchor_y": 0.5 }
                        ]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gsps_res.status(), StatusCode::CREATED);
    let gsps_json: Value =
        serde_json::from_slice(&gsps_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let gsps_series_uid = gsps_json["pr_series_instance_uid"].as_str().unwrap().to_string();
    let gsps_sop_uid = gsps_json["pr_sop_instance_uid"].as_str().unwrap().to_string();

    // Create Secondary Capture via API.
    let sc_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/secondary-capture"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "series_description": "Conformance SC Snapshot",
                        "banner_text": "CT REVIEW",
                        "window": "-600,1500"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sc_res.status(), StatusCode::CREATED);
    let sc_json: Value =
        serde_json::from_slice(&sc_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let sc_series_uid = sc_json["sc_series_instance_uid"].as_str().unwrap().to_string();
    let sc_sop_uid = sc_json["sc_sop_instance_uid"].as_str().unwrap().to_string();

    let ct_sop = get_first_sop_uid(&app, CT_STUDY_UID, CT_SERIES_UID).await;
    let mr_sop = get_first_sop_uid(&app, MR_STUDY_UID, MR_SERIES_UID).await;
    let seg_sop = get_first_sop_uid(&app, CT_STUDY_UID, CT_SEG_SERIES_UID).await;

    let ct_bytes = fetch_wado_part10(&app, CT_STUDY_UID, CT_SERIES_UID, &ct_sop).await;
    let mr_bytes = fetch_wado_part10(&app, MR_STUDY_UID, MR_SERIES_UID, &mr_sop).await;
    let seg_bytes = fetch_wado_part10(&app, CT_STUDY_UID, CT_SEG_SERIES_UID, &seg_sop).await;
    let sc_bytes = fetch_wado_part10(&app, CT_STUDY_UID, &sc_series_uid, &sc_sop_uid).await;

    // Non-pixel SOPs (SR and GSPS) are indexed in dicom_series.lance (`sr_text`) rather than
    // dicom_frames.lance, so validate the emitted Part-10 objects directly alongside the API check.
    let phantom_dir = tmp.path().join("phantom_iod");
    let phantom_paths = generate_phantom_dicom_files(&phantom_dir).unwrap();
    let sr_bytes = phantom_paths
        .iter()
        .find(|p| p.ends_with("lung_rads_sr.dcm"))
        .map(|p| std::fs::read(p).unwrap())
        .expect("phantom SR file");

    let parent_ct = store
        .get_series_summary(CT_STUDY_UID, CT_SERIES_UID)
        .await
        .unwrap()
        .expect("parent CT series summary");
    let ref_sops_vec: Vec<String> = ct_sop_uids.iter().cloned().collect();
    let gsps_generated = build_gsps_part10(
        &parent_ct,
        &ref_sops_vec,
        &CreateGspsRequest {
            label: "CONFORMANCE".to_string(),
            description: Some("Conformance suite GSPS".to_string()),
            creator_name: Some("Conformance^Bot".to_string()),
            window_center: Some(-600.0),
            window_width: Some(1500.0),
            text_annotations: vec![GspsTextAnnotation {
                text: "RUL nodule".to_string(),
                anchor_x: Some(0.5),
                anchor_y: Some(0.5),
                bounding_box_tl: None,
                bounding_box_br: None,
            }],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(gsps_generated.summary.referenced_study_uid, CT_STUDY_UID);
    assert!(!gsps_series_uid.is_empty() && !gsps_sop_uid.is_empty());

    let sr_tid1500_generated = build_tid1500_measurement_sr(
        &parent_ct,
        &MeasurementSrRequest {
            series_description: Some("Conformance Measurement Report".to_string()),
            findings_note: Some("Baseline measurement".to_string()),
            deidentify: None,
            measurements: vec![MeasurementInput {
                tool: MeasurementToolKind::Length,
                label: "Nodule Diameter".to_string(),
                sop_instance_uid: Some(ct_sop.clone()),
                frame_number: Some(1),
                slice_z_mm: Some(-25.0),
                length_mm: Some(16.2),
                width_mm: None,
                area_mm2: None,
                mean_hu: None,
                std_dev_hu: None,
                unit: Some("mm".to_string()),
                points_world: vec![],
            }],
        },
    )
    .unwrap();

    // Optionally export generated non-pixel Part-10 files for external dciodvfy verification.
    if let Ok(export_dir) = std::env::var("TOMO_CONFORMANCE_IOD_DIR") {
        let dir = std::path::Path::new(&export_dir);
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("sr.dcm"), &sr_bytes).unwrap();
        std::fs::write(dir.join("sr_tid1500.dcm"), &sr_tid1500_generated.dcm_bytes).unwrap();
        std::fs::write(dir.join("gsps.dcm"), &gsps_generated.dcm_bytes).unwrap();
    }

    // CT
    let (ct_obj, ct_class) = validate_part10_common("CT", &ct_bytes);
    assert_eq!(ct_class, uids::CT_IMAGE_STORAGE);
    assert!(ct_obj.element_opt(tags::ROWS).unwrap().is_some());
    assert!(ct_obj.element_opt(tags::COLUMNS).unwrap().is_some());
    assert!(ct_obj.element_opt(tags::PIXEL_DATA).unwrap().is_some());

    // MR
    let (mr_obj, mr_class) = validate_part10_common("MR", &mr_bytes);
    assert_eq!(mr_class, uids::MR_IMAGE_STORAGE);
    assert!(mr_obj.element_opt(tags::ROWS).unwrap().is_some());
    assert!(mr_obj.element_opt(tags::COLUMNS).unwrap().is_some());
    assert!(mr_obj.element_opt(tags::PIXEL_DATA).unwrap().is_some());

    // SEG
    let (seg_obj, seg_class) = validate_part10_common("SEG", &seg_bytes);
    assert_eq!(seg_class, SEGMENTATION_STORAGE_UID);
    assert_eq!(opt_str(&seg_obj, tags::STUDY_INSTANCE_UID).as_deref(), Some(CT_STUDY_UID));
    assert!(seg_obj.element_opt(tags::SEGMENT_SEQUENCE).unwrap().is_some());
    let mut seg_refs = BTreeSet::new();
    collect_referenced_uids(&seg_obj, tags::REFERENCED_SOP_INSTANCE_UID, &mut seg_refs);
    assert!(
        seg_refs.iter().any(|u| ct_sop_uids.contains(u)),
        "SEG must reference at least one parent CT SOPInstanceUID; refs={seg_refs:?}"
    );

    // SR (Phantom + TID 1500 Measurement SR)
    for (label, bytes) in [
        ("SR", sr_bytes.as_slice()),
        ("SR_TID1500", sr_tid1500_generated.dcm_bytes.as_slice()),
    ] {
        let (sr_obj, sr_class) = validate_part10_common(label, bytes);
        assert_eq!(sr_class, uids::COMPREHENSIVE_SR_STORAGE);
        assert_eq!(opt_str(&sr_obj, tags::STUDY_INSTANCE_UID).as_deref(), Some(CT_STUDY_UID));
        assert!(sr_obj.element_opt(tags::CONTENT_SEQUENCE).unwrap().is_some());
        let mut sr_refs = BTreeSet::new();
        collect_referenced_uids(&sr_obj, tags::REFERENCED_SOP_INSTANCE_UID, &mut sr_refs);
        assert!(
            sr_refs.iter().any(|u| ct_sop_uids.contains(u)),
            "{label} must reference at least one parent CT SOPInstanceUID; refs={sr_refs:?}"
        );
    }

    // Confirm SR series is indexed in QIDO-RS series listing
    let sr_series_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/dicomweb/studies/{CT_STUDY_UID}/series?SeriesInstanceUID={CT_SR_SERIES_UID}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sr_series_res.status(), StatusCode::OK);
    let sr_series_json: Vec<Value> =
        serde_json::from_slice(&sr_series_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(sr_series_json.len(), 1);

    // GSPS (PR)
    let (gsps_obj, gsps_class) = validate_part10_common("GSPS", &gsps_generated.dcm_bytes);
    assert_eq!(gsps_class, GSPS_SOP_CLASS_UID);
    assert_eq!(opt_str(&gsps_obj, tags::STUDY_INSTANCE_UID).as_deref(), Some(CT_STUDY_UID));
    assert!(gsps_obj.element_opt(Tag(0x0070, 0x0080)).unwrap().is_some()); // ContentLabel
    assert!(gsps_obj.element_opt(Tag(0x0070, 0x0082)).unwrap().is_some()); // PresentationCreationDate
    let mut gsps_refs = BTreeSet::new();
    collect_referenced_uids(&gsps_obj, tags::REFERENCED_SOP_INSTANCE_UID, &mut gsps_refs);
    assert!(
        gsps_refs.iter().any(|u| ct_sop_uids.contains(u)),
        "GSPS must reference parent CT SOPInstanceUIDs; refs={gsps_refs:?}"
    );

    // SC
    let (sc_obj, sc_class) = validate_part10_common("SC", &sc_bytes);
    assert_eq!(sc_class, SECONDARY_CAPTURE_SOP_CLASS_UID);
    assert_eq!(opt_str(&sc_obj, tags::STUDY_INSTANCE_UID).as_deref(), Some(CT_STUDY_UID));
    assert!(sc_obj.element_opt(Tag(0x0008, 0x0064)).unwrap().is_some()); // ConversionType
    assert!(sc_obj.element_opt(tags::PIXEL_DATA).unwrap().is_some());
}

#[tokio::test]
async fn ihe_rad_aiwi_ups_rs_state_machine_conformance() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let app = build_router(store, None);

    let create_payload = json!({
        "0020000D": { "vr": "UI", "Value": [CT_STUDY_UID] },
        "00741200": { "vr": "CS", "Value": ["HIGH"] },
        "00741204": { "vr": "LO", "Value": ["AI Pulmonary Nodule Detection"] },
        "00741202": { "vr": "LO", "Value": ["AI_TRIAGE"] },
        "00080060": { "vr": "CS", "Value": ["CT"] }
    });
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/dicomweb/workitems")
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(serde_json::to_vec(&create_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let created: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let uid = created["00080018"]["Value"][0].as_str().unwrap().to_string();
    assert_eq!(created["00741000"]["Value"][0], "SCHEDULED");

    // Illegal jump: SCHEDULED -> COMPLETED must fail with 409 Conflict
    let bad_jump = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/dicomweb/workitems/{uid}/state"))
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "00741000": { "vr": "CS", "Value": ["COMPLETED"] }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_jump.status(), StatusCode::CONFLICT);

    // Legal: SCHEDULED -> IN PROGRESS with TransactionUID
    let txn_uid = "2.25.12345678901234567890";
    let claim = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/dicomweb/workitems/{uid}/state"))
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "00741000": { "vr": "CS", "Value": ["IN PROGRESS"] },
                        "00081195": { "vr": "UI", "Value": [txn_uid] }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(claim.status(), StatusCode::OK);
    let claim_json: Value =
        serde_json::from_slice(&claim.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(claim_json["00741000"]["Value"][0], "IN PROGRESS");

    // Illegal: mismatched TransactionUID -> 409 Conflict
    let wrong_txn = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/dicomweb/workitems/{uid}/state"))
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "00741000": { "vr": "CS", "Value": ["COMPLETED"] },
                        "00081195": { "vr": "UI", "Value": ["2.25.99999999999999999999"] }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_txn.status(), StatusCode::CONFLICT);

    // Legal: IN PROGRESS -> COMPLETED with matching TransactionUID
    let complete = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/dicomweb/workitems/{uid}/state"))
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "00741000": { "vr": "CS", "Value": ["COMPLETED"] },
                        "00081195": { "vr": "UI", "Value": [txn_uid] }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(complete.status(), StatusCode::OK);

    // Terminal COMPLETED immutability -> 409 Conflict
    let immutable_completed = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/dicomweb/workitems/{uid}/state"))
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "00741000": { "vr": "CS", "Value": ["CANCELED"] },
                        "00081195": { "vr": "UI", "Value": [txn_uid] }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(immutable_completed.status(), StatusCode::CONFLICT);

    // Also verify terminal CANCELED immutability on a second workitem.
    let res2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/dicomweb/workitems")
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(serde_json::to_vec(&create_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::CREATED);
    let created2: Value =
        serde_json::from_slice(&res2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let uid2 = created2["00080018"]["Value"][0].as_str().unwrap().to_string();
    let cancel_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/dicomweb/workitems/{uid2}/state"))
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "00741000": { "vr": "CS", "Value": ["CANCELED"] }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancel_res.status(), StatusCode::OK);
    let immutable_canceled = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/dicomweb/workitems/{uid2}/state"))
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "00741000": { "vr": "CS", "Value": ["IN PROGRESS"] },
                        "00081195": { "vr": "UI", "Value": ["2.25.55555555555555555"] }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(immutable_canceled.status(), StatusCode::CONFLICT);
}

#[test]
fn ps315_deidentification_and_egress_policy_conformance() {
    let tmp = TempDir::new().unwrap();
    let dcm_paths = generate_phantom_dicom_files(tmp.path()).unwrap();

    // Load one CT slice, SEG, and SR object from generated phantoms.
    let mut ct_obj = None;
    let mut seg_obj = None;
    let mut sr_obj = None;
    for path in &dcm_paths {
        let obj = from_reader(std::fs::File::open(path).unwrap()).unwrap();
        let sop_class = opt_str(&obj, tags::SOP_CLASS_UID).unwrap_or_default();
        if sop_class == uids::CT_IMAGE_STORAGE && ct_obj.is_none() {
            ct_obj = Some(obj);
        } else if sop_class == SEGMENTATION_STORAGE_UID && seg_obj.is_none() {
            seg_obj = Some(obj);
        } else if sop_class == uids::COMPREHENSIVE_SR_STORAGE && sr_obj.is_none() {
            sr_obj = Some(obj);
        }
    }
    let orig_ct = ct_obj.expect("CT phantom");
    let orig_seg = seg_obj.expect("SEG phantom");
    let orig_sr = sr_obj.expect("SR phantom");
    let orig_study_uid = opt_str(&orig_ct, tags::STUDY_INSTANCE_UID).unwrap();
    let orig_patient_id = opt_str(&orig_ct, tags::PATIENT_ID).unwrap();
    let orig_patient_name = opt_str(&orig_ct, tags::PATIENT_NAME).unwrap();

    // Test basic, retain_longitudinal_dates, and retain_safe_private profiles.
    for profile in [
        DeidProfile::Basic,
        DeidProfile::RetainLongitudinalDates,
        DeidProfile::RetainSafePrivate,
    ] {
        let cfg = DeidConfig::enabled_with_salt("conformance-test-salt").with_profile(profile);

        let mut ct = orig_ct.clone();
        // Attach a safe private tag block and an unsafe private tag block.
        ct.put_element(DataElement::new(
            Tag(0x0009, 0x0010),
            VR::LO,
            PrimitiveValue::from("TOMO_RESEARCH"),
        ));
        ct.put_element(DataElement::new(
            Tag(0x0009, 0x1001),
            VR::LO,
            PrimitiveValue::from("safe-research-value"),
        ));
        ct.put_element(DataElement::new(
            Tag(0x0011, 0x0010),
            VR::LO,
            PrimitiveValue::from("UNSAFE_VENDOR"),
        ));
        ct.put_element(DataElement::new(
            Tag(0x0011, 0x1001),
            VR::LO,
            PrimitiveValue::from("must-be-removed"),
        ));

        let mut seg = orig_seg.clone();
        let mut sr = orig_sr.clone();
        cfg.deidentify_file_object(&mut ct);
        cfg.deidentify_file_object(&mut seg);
        cfg.deidentify_file_object(&mut sr);

        let deid_study = opt_str(&ct, tags::STUDY_INSTANCE_UID).unwrap();
        assert_ne!(deid_study, orig_study_uid, "{profile:?}: StudyUID must be remapped");
        assert_valid_dicom_uid(&deid_study, "deid StudyInstanceUID");
        assert_eq!(
            opt_str(&seg, tags::STUDY_INSTANCE_UID).as_deref(),
            Some(deid_study.as_str()),
            "{profile:?}: SEG must keep same remapped StudyInstanceUID as CT"
        );
        assert_eq!(
            opt_str(&sr, tags::STUDY_INSTANCE_UID).as_deref(),
            Some(deid_study.as_str()),
            "{profile:?}: SR must keep same remapped StudyInstanceUID as CT"
        );

        let deid_pid = opt_str(&ct, tags::PATIENT_ID).unwrap();
        let deid_pname = opt_str(&ct, tags::PATIENT_NAME).unwrap();
        assert_ne!(deid_pid, orig_patient_id, "{profile:?}: PatientID must be pseudonymized");
        assert_ne!(deid_pname, orig_patient_name, "{profile:?}: PatientName must be pseudonymized");
        assert!(
            ct.element_opt(tags::INSTITUTION_NAME).unwrap().is_none(),
            "{profile:?}: InstitutionName must be stripped"
        );
        assert!(
            ct.element_opt(Tag(0x0011, 0x1001)).unwrap().is_none(),
            "{profile:?}: unsafe private tag must be stripped"
        );

        if profile == DeidProfile::RetainSafePrivate {
            assert_eq!(
                opt_str(&ct, Tag(0x0009, 0x1001)).as_deref(),
                Some("safe-research-value"),
                "retain_safe_private must retain allowlisted private creator elements"
            );
        } else {
            assert!(
                ct.element_opt(Tag(0x0009, 0x1001)).unwrap().is_none(),
                "{profile:?}: non-safe-private profile must strip private tags"
            );
        }

        // Verify SEG/SR references were deterministically remapped to match remapped CT SOPs.
        let orig_ct_series_uid = opt_str(&orig_ct, tags::SERIES_INSTANCE_UID).unwrap();
        let deid_ct_series_uid = opt_str(&ct, tags::SERIES_INSTANCE_UID).unwrap();
        let expected_remapped_series = cfg.remap_uid(&orig_ct_series_uid);
        assert_eq!(deid_ct_series_uid, expected_remapped_series);
        let mut seg_series_refs = BTreeSet::new();
        collect_referenced_uids(&seg, tags::SERIES_INSTANCE_UID, &mut seg_series_refs);
        assert!(seg_series_refs.contains(&deid_ct_series_uid));
        let mut sr_series_refs = BTreeSet::new();
        collect_referenced_uids(&sr, tags::SERIES_INSTANCE_UID, &mut sr_series_refs);
        assert!(sr_series_refs.contains(&deid_ct_series_uid));
    }

    // Verify PeerEgressPolicy: tag overrides, tag stripping, strip_private_tags, and transcoding.
    let raw_part10 = build_synthetic_part10(
        &SyntheticMeta {
            study_uid: "2.25.100001",
            series_uid: "2.25.100002",
            sop_uid: "2.25.100003",
            patient_id: "ORIG-PAT-1",
            patient_name: "Doe^Jane",
            study_description: "Original Desc",
            charset: Some("ISO_IR 192"),
        },
        vec![
            DataElement::new(Tag(0x0009, 0x0010), VR::LO, PrimitiveValue::from("VENDOR_X")),
            DataElement::new(Tag(0x0009, 0x1001), VR::LO, PrimitiveValue::from("secret")),
        ],
    );

    for target_ts in [
        TS_EXPLICIT_VR_LE,
        TS_IMPLICIT_VR_LE,
        TS_DEFLATED_EXPLICIT_VR_LE,
        TS_RLE_LOSSLESS,
    ] {
        let mut overrides = BTreeMap::new();
        overrides.insert("00080080".to_string(), "Partner Hospital".to_string());
        let mut strips = BTreeSet::new();
        strips.insert("00100030".to_string()); // PatientBirthDate
        let policy = PeerEgressPolicy {
            target_transfer_syntax: Some(target_ts.to_string()),
            tag_overrides: overrides,
            strip_tags: strips,
            strip_private_tags: true,
        };
        let transformed =
            apply_egress_policy_to_part10(&raw_part10, &policy).expect("apply egress policy");
        assert_eq!(&transformed[128..132], b"DICM");
        let parsed = from_reader(Cursor::new(&transformed)).expect("parse transcoded part10");
        assert_eq!(
            parsed.meta().transfer_syntax.trim().trim_end_matches('\0'),
            target_ts
        );
        assert_eq!(
            opt_str(&parsed, tags::INSTITUTION_NAME).as_deref(),
            Some("Partner Hospital")
        );
        assert!(parsed.element_opt(tags::PATIENT_BIRTH_DATE).unwrap().is_none());
        assert!(parsed.element_opt(Tag(0x0009, 0x1001)).unwrap().is_none());
        assert_eq!(
            opt_str(&parsed, tags::STUDY_INSTANCE_UID).as_deref(),
            Some("2.25.100001")
        );
    }
}

#[tokio::test]
async fn iso_ir_192_utf8_dimse_and_dicomweb_round_trip() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);
    let cfg = DimseConfig {
        ae_title: "TOMO".to_string(),
        ..Default::default()
    };
    let store_for_scp = store.clone();
    let metrics = Arc::new(AppMetrics::new());
    let scp_task = tokio::spawn(async move {
        let _ = serve_dimse_scp_with_shutdown(listener, store_for_scp, cfg, metrics, rx).await;
    });

    let study_uid = "2.25.88880001";
    let series_uid = "2.25.88880002";
    let sop_uid = "2.25.88880003";
    let utf8_name = "Müller^Jürgen";
    let utf8_desc = "Thorax CT — Lungenknötchen (日本語)";

    let dcm = build_synthetic_part10(
        &SyntheticMeta {
            study_uid,
            series_uid,
            sop_uid,
            patient_id: "UTF8-PAT-1",
            patient_name: utf8_name,
            study_description: utf8_desc,
            charset: Some("ISO_IR 192"),
        },
        vec![],
    );

    // 1. Ingest via DIMSE C-STORE
    let statuses = send_c_store_part10_batch(addr, "UTF8_SCU", "TOMO", &[dcm.as_slice()])
        .await
        .expect("DIMSE C-STORE failed");
    assert_eq!(statuses, vec![DIMSE_STATUS_SUCCESS]);

    // 2. Query via DIMSE C-FIND
    let mut query = InMemDicomObject::new_empty();
    query.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("STUDY"),
    ));
    query.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(study_uid),
    ));
    query.put_element(DataElement::new(
        tags::SPECIFIC_CHARACTER_SET,
        VR::CS,
        PrimitiveValue::from("ISO_IR 192"),
    ));
    query.put_element(DataElement::new(
        tags::PATIENT_NAME,
        VR::PN,
        PrimitiveValue::from(""),
    ));
    query.put_element(DataElement::new(
        tags::STUDY_DESCRIPTION,
        VR::LO,
        PrimitiveValue::from(""),
    ));
    let matches = send_c_find(addr, "UTF8_SCU", "TOMO", STUDY_ROOT_QR_FIND_UID, &query)
        .await
        .expect("DIMSE C-FIND failed");
    assert_eq!(matches.len(), 1);
    assert_eq!(opt_str(&matches[0], tags::PATIENT_NAME).as_deref(), Some(utf8_name));
    assert_eq!(
        opt_str(&matches[0], tags::STUDY_DESCRIPTION).as_deref(),
        Some(utf8_desc)
    );

    // 3. Query via WADO-RS metadata JSON
    let app = build_router(store, None);
    let meta_res = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/metadata"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(meta_res.status(), StatusCode::OK);
    let meta_bytes = meta_res.into_body().collect().await.unwrap().to_bytes();
    let meta_json: Vec<Value> = serde_json::from_slice(&meta_bytes).unwrap();
    assert_eq!(meta_json.len(), 1);
    assert_eq!(meta_json[0]["00080005"]["Value"][0], "ISO_IR 192");
    assert_eq!(meta_json[0]["00100010"]["Value"][0]["Alphabetic"], utf8_name);
    assert_eq!(meta_json[0]["00081030"]["Value"][0], utf8_desc);

    let _ = tx.send(true);
    let _ = scp_task.await;
}
