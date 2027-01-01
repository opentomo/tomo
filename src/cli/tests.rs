use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;

use super::deid::sanitize_uid_path_component;
use super::echo_send::redact_stow_url_for_report;
use super::*;
use crate::audit::AuditSink;
use crate::deid::DeidProfile;
use crate::store::DicomLanceStore;
use std::net::Ipv6Addr;

#[test]
fn startup_security_policy_rejects_static_tokens_when_disabled() {
    let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
    assert!(validate_startup_security_policy(lo, true, true, false, true).is_err());
    assert!(validate_startup_security_policy(lo, true, false, false, true).is_ok());
    assert!(validate_startup_security_policy(lo, false, true, false, true).is_ok());
}

#[test]
fn startup_security_policy_rejects_default_deid_salt_on_non_loopback() {
    let any_v4 = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let lo_v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let lo_v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);

    assert!(validate_startup_security_policy(any_v4, false, false, true, true).is_err());
    assert!(validate_startup_security_policy(any_v4, false, false, true, false).is_ok());
    assert!(validate_startup_security_policy(lo_v4, false, false, true, true).is_ok());
    assert!(validate_startup_security_policy(lo_v6, false, false, true, true).is_ok());
}

#[tokio::test]
async fn doctor_report_verifies_lance_audit_and_detects_tampered_chain_or_bad_json() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let phantom_dir = tmp.path().join("phantoms");
    let audit_path = data_dir.join("audit.ndjson");

    let store = DicomLanceStore::new(&data_dir);
    let files = crate::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
    let raw_files: Vec<bytes::Bytes> = files
        .iter()
        .map(|p| bytes::Bytes::from(std::fs::read(p).unwrap()))
        .collect();
    let parsed = crate::dicom_ingest::parse_dicom_instances(&raw_files).unwrap();
    store.ingest(&parsed).await.unwrap();

    let sink = AuditSink::open(&audit_path).unwrap();
    sink.record(
        "server_start",
        "ok",
        None,
        serde_json::json!({ "port": 8090 }),
    );
    sink.record(
        "study_ingested",
        "ok",
        None,
        serde_json::json!({ "series": 4 }),
    );
    drop(sink);

    let peers_path = data_dir.join("gateway_peers.json");
    let reg = crate::peers::GatewayPeerRegistry::new(
        std::collections::BTreeMap::new(),
        Some(peers_path.clone()),
    )
    .unwrap();
    reg.upsert_runtime("PACS_TEST", "10.0.0.10:104").unwrap();

    let saved_sql =
        crate::sql::SavedSqlStore::new(Some(data_dir.join("saved_sql_queries.json"))).unwrap();
    saved_sql
        .create(crate::sql::CreateSavedSqlRequest {
            name: "Modality counts".to_string(),
            description: None,
            sql: "SELECT modality, COUNT(*) FROM dicom_series GROUP BY modality".to_string(),
        })
        .unwrap();

    let opts = DoctorOptions {
        dataset_uri: data_dir.display().to_string(),
        audit_log_path: Some(audit_path.clone()),
        spool_dir: None,
        worklist_path: None,
        json: true,
    };

    let report = build_doctor_report(&opts).await;
    assert!(report.ok, "expected healthy doctor report: {report:?}");
    assert_eq!(report.lance.status, "ok");
    assert_eq!(report.lance.series_rows, 4);
    assert_eq!(report.lance.frames_rows, 128);
    assert_eq!(report.audit_chain.status, "ok");
    assert!(report.audit_chain.chain_valid);
    assert_eq!(report.audit_chain.total_entries, 2);
    assert_eq!(report.runtime_state.gateway_peers_status, "ok");
    assert_eq!(report.runtime_state.gateway_peers_count, 1);
    assert_eq!(report.runtime_state.saved_sql_status, "ok");
    assert_eq!(report.runtime_state.saved_sql_count, 1);

    // Tamper with audit log -> doctor must fail
    let orig_audit = std::fs::read_to_string(&audit_path).unwrap();
    let tampered = orig_audit.replacen("8090", "9999", 1);
    std::fs::write(&audit_path, &tampered).unwrap();
    let bad_audit = build_doctor_report(&opts).await;
    assert!(!bad_audit.ok);
    assert_eq!(bad_audit.audit_chain.status, "error");
    assert!(!bad_audit.audit_chain.chain_valid);

    // Restore audit log and corrupt gateway_peers.json -> doctor must fail
    std::fs::write(&audit_path, &orig_audit).unwrap();
    std::fs::write(&peers_path, "{ not valid json").unwrap();
    let bad_peers = build_doctor_report(&opts).await;
    assert!(!bad_peers.ok);
    assert_eq!(bad_peers.audit_chain.status, "ok");
    assert_eq!(bad_peers.runtime_state.gateway_peers_status, "error");
}

#[test]
fn send_path_collection_and_stow_url_redaction() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("nested")).unwrap();
    std::fs::create_dir_all(root.join(".hidden")).unwrap();

    let f_dcm = root.join("nested/slice1.dcm");
    let f_ima = root.join("slice2.IMA");
    let f_noext = root.join("IM0003");
    std::fs::write(&f_dcm, b"dcm").unwrap();
    std::fs::write(&f_ima, b"ima").unwrap();
    std::fs::write(&f_noext, b"raw").unwrap();

    // Ignored files/dirs
    std::fs::write(root.join(".DS_Store"), b"x").unwrap();
    std::fs::write(root.join(".hidden/a.dcm"), b"x").unwrap();
    std::fs::write(root.join("DICOMDIR"), b"x").unwrap();
    std::fs::write(root.join("dicomdir"), b"x").unwrap();
    std::fs::write(root.join("notes.txt"), b"x").unwrap();
    std::fs::write(root.join("meta.json"), b"x").unwrap();

    let collected = collect_send_dicom_paths(&[root.to_path_buf(), f_dcm.clone()]).unwrap();
    let mut expected = vec![f_dcm, f_ima, f_noext];
    expected.sort();
    assert_eq!(collected, expected);

    let missing = root.join("does-not-exist.dcm");
    assert!(collect_send_dicom_paths(&[missing]).is_err());
    assert!(collect_send_dicom_paths(&[]).is_err());

    assert_eq!(
        redact_stow_url_for_report(
            "https://user:secret@pacs.example.org/dicomweb/studies?token=abc"
        ),
        "https://pacs.example.org/dicomweb/studies"
    );
}

#[test]
fn deid_cli_guards_salt_and_disjoint_output_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let input_dir = tmp.path().join("input");
    let phantom_dir = tmp.path().join("phantoms");
    std::fs::create_dir_all(&input_dir).unwrap();
    let generated = crate::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
    let sample_file = input_dir.join("slice-0.dcm");
    std::fs::copy(&generated[0], &sample_file).unwrap();

    // 1. Missing salt fails closed unless allow_default_salt is explicitly set
    let missing_salt = run_deid_offline(&DeidCliOptions {
        paths: vec![sample_file.clone()],
        output_dir: Some(tmp.path().join("out-missing-salt")),
        profile: DeidProfile::Basic,
        policy_path: None,
        salt: None,
        uid_root: None,
        allow_default_salt: false,
        dry_run: false,
        json: true,
        mask_pixel_rects: Vec::new(),
        auto_mask_burned_in_banner_pct: None,
    });
    assert!(!missing_salt.ok);
    assert!(missing_salt.detail.contains("default salt"));

    // 2. Output equal to, inside, or parent of input must be rejected
    for bad_out in [
        input_dir.clone(),
        input_dir.join("nested-out"),
        tmp.path().to_path_buf(),
    ] {
        let res = run_deid_offline(&DeidCliOptions {
            paths: vec![input_dir.clone()],
            output_dir: Some(bad_out.clone()),
            profile: DeidProfile::Basic,
            policy_path: None,
            salt: Some("unit-test-salt-secret".to_string()),
            uid_root: None,
            allow_default_salt: false,
            dry_run: false,
            json: true,
            mask_pixel_rects: Vec::new(),
            auto_mask_burned_in_banner_pct: None,
        });
        assert!(
            !res.ok,
            "expected disjoint guard failure for output {}",
            bad_out.display()
        );
        assert!(res.detail.contains("must not equal"));
        assert!(!res.detail.contains("unit-test-salt-secret"));
    }

    // 3. UID path sanitizer blocks traversal and non-UID characters
    assert_eq!(
        sanitize_uid_path_component("../evil/1.2.3", "fallback"),
        "fallback"
    );
    assert_eq!(sanitize_uid_path_component("..", "fallback"), "fallback");
    assert_eq!(sanitize_uid_path_component(".", "fallback"), "fallback");
    assert_eq!(sanitize_uid_path_component("", "fallback"), "fallback");
    assert_eq!(
        sanitize_uid_path_component("2.25.12345_a-b", "fallback"),
        "2.25.12345_a-b"
    );

    // 4. --dry-run succeeds without creating output directory or writing bytes
    let dry_out = tmp.path().join("dry-run-never-created");
    let dry_report = run_deid_offline(&DeidCliOptions {
        paths: vec![sample_file],
        output_dir: Some(dry_out.clone()),
        profile: DeidProfile::Basic,
        policy_path: None,
        salt: None,
        uid_root: None,
        allow_default_salt: true,
        dry_run: true,
        json: true,
        mask_pixel_rects: Vec::new(),
        auto_mask_burned_in_banner_pct: None,
    });
    assert!(dry_report.ok, "expected dry-run success: {dry_report:?}");
    assert!(dry_report.dry_run);
    assert!(dry_report.uses_default_salt);
    assert_eq!(dry_report.files_processed, 1);
    assert_eq!(dry_report.bytes_written, 0);
    assert!(!dry_out.exists());
}

#[test]
fn find_query_builder_levels_and_phi_redaction() {
    assert_eq!(FindLevel::parse("patient").unwrap(), FindLevel::Patient);
    assert_eq!(FindLevel::parse("STUDY").unwrap(), FindLevel::Study);
    assert_eq!(FindLevel::parse("Series").unwrap(), FindLevel::Series);
    assert_eq!(FindLevel::parse("instance").unwrap(), FindLevel::Image);
    assert!(FindLevel::parse("invalid").is_err());

    assert_eq!(
        FindLevel::Patient.sop_class_uid(),
        crate::dimse::PATIENT_ROOT_QR_FIND_UID
    );
    assert_eq!(
        FindLevel::Study.sop_class_uid(),
        crate::dimse::STUDY_ROOT_QR_FIND_UID
    );
    assert_eq!(
        FindLevel::Series.sop_class_uid(),
        crate::dimse::STUDY_ROOT_QR_FIND_UID
    );
    assert_eq!(
        FindLevel::Image.sop_class_uid(),
        crate::dimse::STUDY_ROOT_QR_FIND_UID
    );

    let study_opts = FindOptions {
        target: "127.0.0.1:11112".to_string(),
        calling_ae: "TOMO_FIND".to_string(),
        called_ae: "TOMO".to_string(),
        level: FindLevel::Study,
        patient_id: Some("MRN-1".to_string()),
        patient_name: None,
        accession_number: None,
        study_uid: None,
        series_uid: None,
        sop_uid: None,
        study_date: None,
        modality: Some("CT".to_string()),
        study_description: None,
        series_description: None,
        body_part: None,
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        timeout_secs: 15,
        limit: None,
        redact_phi: true,
        json: true,
    };
    let study_q = build_cli_cfind_query(&study_opts);
    assert_eq!(
        study_q
            .element(dicom_dictionary_std::tags::QUERY_RETRIEVE_LEVEL)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        "STUDY"
    );
    assert_eq!(
        study_q
            .element(dicom_dictionary_std::tags::MODALITIES_IN_STUDY)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        "CT"
    );
    assert!(study_q
        .element_opt(dicom_dictionary_std::tags::MODALITY)
        .unwrap()
        .is_none());

    let mut series_opts = study_opts;
    series_opts.level = FindLevel::Series;
    let series_q = build_cli_cfind_query(&series_opts);
    assert_eq!(
        series_q
            .element(dicom_dictionary_std::tags::MODALITY)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        "CT"
    );

    let mut ds = dicom_object::InMemDicomObject::new_empty();
    ds.put_element(dicom_core::DataElement::new(
        dicom_dictionary_std::tags::QUERY_RETRIEVE_LEVEL,
        dicom_core::VR::CS,
        dicom_core::PrimitiveValue::from("STUDY"),
    ));
    ds.put_element(dicom_core::DataElement::new(
        dicom_dictionary_std::tags::PATIENT_ID,
        dicom_core::VR::LO,
        dicom_core::PrimitiveValue::from("SECRET-MRN"),
    ));
    ds.put_element(dicom_core::DataElement::new(
        dicom_dictionary_std::tags::PATIENT_NAME,
        dicom_core::VR::PN,
        dicom_core::PrimitiveValue::from("DOE^JANE"),
    ));
    ds.put_element(dicom_core::DataElement::new(
        dicom_dictionary_std::tags::ACCESSION_NUMBER,
        dicom_core::VR::SH,
        dicom_core::PrimitiveValue::from("ACC-999"),
    ));
    ds.put_element(dicom_core::DataElement::new(
        dicom_dictionary_std::tags::STUDY_INSTANCE_UID,
        dicom_core::VR::UI,
        dicom_core::PrimitiveValue::from("1.2.3.4"),
    ));
    ds.put_element(dicom_core::DataElement::new(
        dicom_dictionary_std::tags::MODALITIES_IN_STUDY,
        dicom_core::VR::CS,
        dicom_core::PrimitiveValue::from("CT\\SR"),
    ));
    ds.put_element(dicom_core::DataElement::new(
        dicom_dictionary_std::tags::NUMBER_OF_STUDY_RELATED_SERIES,
        dicom_core::VR::IS,
        dicom_core::PrimitiveValue::from("3"),
    ));

    let redacted = find_match_from_dataset(&ds, true);
    assert!(redacted.patient_id.is_none());
    assert!(redacted.patient_name.is_none());
    assert!(redacted.accession_number.is_none());
    assert_eq!(redacted.study_instance_uid.as_deref(), Some("1.2.3.4"));
    assert_eq!(redacted.modalities_in_study.as_deref(), Some("CT\\SR"));
    assert_eq!(redacted.number_of_study_related_series, Some(3));

    let full = find_match_from_dataset(&ds, false);
    assert_eq!(full.patient_id.as_deref(), Some("SECRET-MRN"));
    assert_eq!(full.patient_name.as_deref(), Some("DOE^JANE"));
    assert_eq!(full.accession_number.as_deref(), Some("ACC-999"));
}

#[test]
fn get_level_inference_and_uid_validation() {
    assert!(crate::dimse::DEFAULT_C_GET_STORAGE_SOP_CLASSES.len() <= 60);
    assert_eq!(GetLevel::parse("study").unwrap(), GetLevel::Study);
    assert_eq!(GetLevel::parse("SERIES").unwrap(), GetLevel::Series);
    assert_eq!(GetLevel::parse("instance").unwrap(), GetLevel::Image);
    assert!(GetLevel::parse("patient").is_err());

    let base = |study: &str, series: Option<&str>, sop: Option<&str>, level: Option<GetLevel>| {
        GetOptions {
            target: "127.0.0.1:11112".to_string(),
            output_dir: PathBuf::from("/tmp/out"),
            calling_ae: "TOMO_GET".to_string(),
            called_ae: "TOMO".to_string(),
            level,
            study_uid: study.to_string(),
            series_uid: series.map(str::to_string),
            sop_uid: sop.map(str::to_string),
            ca_cert_path: None,
            client_cert_path: None,
            client_key_path: None,
            timeout_secs: 60,
            json: true,
        }
    };

    // Missing study_uid fails
    assert!(resolve_get_level_and_query(&base("", None, None, None)).is_err());

    // Auto-inference
    let (lvl_st, q_st) = resolve_get_level_and_query(&base("1.2.3", None, None, None)).unwrap();
    assert_eq!(lvl_st, GetLevel::Study);
    assert_eq!(
        q_st.element(dicom_dictionary_std::tags::QUERY_RETRIEVE_LEVEL)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        "STUDY"
    );

    let (lvl_sr, _) =
        resolve_get_level_and_query(&base("1.2.3", Some("1.2.3.1"), None, None)).unwrap();
    assert_eq!(lvl_sr, GetLevel::Series);

    let (lvl_im, _) =
        resolve_get_level_and_query(&base("1.2.3", Some("1.2.3.1"), Some("1.2.3.1.1"), None))
            .unwrap();
    assert_eq!(lvl_im, GetLevel::Image);

    // Missing required UIDs for Series / Image fail
    assert!(
        resolve_get_level_and_query(&base("1.2.3", None, None, Some(GetLevel::Series))).is_err()
    );
    assert!(resolve_get_level_and_query(&base(
        "1.2.3",
        Some("1.2.3.1"),
        None,
        Some(GetLevel::Image)
    ))
    .is_err());
    assert!(resolve_get_level_and_query(&base("1.2.3", None, Some("1.2.3.1.1"), None)).is_err());
}

#[test]
fn dump_file_redacts_phi_filters_tags_and_summarizes_pixels() {
    let tmp = tempfile::tempdir().unwrap();
    let phantoms = crate::phantom::generate_phantom_dicom_files(tmp.path()).unwrap();
    let sample = phantoms[0].clone();

    let redacted = run_dump_file(&DumpOptions {
        path: sample.clone(),
        filter_tags: Vec::new(),
        redact_phi: true,
        max_depth: 6,
        json: true,
    });
    assert!(redacted.ok, "expected dump success: {redacted:?}");
    assert!(redacted.phi_redacted);
    let meta = redacted.meta.expect("meta summary present");
    assert!(!meta.transfer_syntax_uid.is_empty());
    assert!(meta.rows.unwrap_or(0) > 0);
    assert!(meta.columns.unwrap_or(0) > 0);
    let pname = redacted
        .elements
        .iter()
        .find(|e| e.keyword == "PatientName")
        .expect("PatientName present");
    assert_eq!(pname.value, "[REDACTED]");
    let pid = redacted
        .elements
        .iter()
        .find(|e| e.keyword == "PatientID")
        .expect("PatientID present");
    assert_eq!(pid.value, "[REDACTED]");
    if let Some(px) = redacted.elements.iter().find(|e| e.keyword == "PixelData") {
        assert!(
            px.value.starts_with("<binary ") || px.value.starts_with("<encapsulated "),
            "unexpected PixelData summary: {}",
            px.value
        );
    }

    let filtered = run_dump_file(&DumpOptions {
        path: sample,
        filter_tags: vec![dicom_dictionary_std::tags::MODALITY],
        redact_phi: false,
        max_depth: 6,
        json: true,
    });
    assert!(filtered.ok);
    assert_eq!(filtered.elements.len(), 1);
    assert_eq!(filtered.elements[0].keyword, "Modality");
}

#[tokio::test]
async fn ingest_cli_guards_default_salt_when_deidentify_enabled() {
    let tmp = tempfile::tempdir().unwrap();
    let phantoms = crate::phantom::generate_phantom_dicom_files(&tmp.path().join("p")).unwrap();
    let report = run_ingest_offline(&IngestCliOptions {
        paths: vec![phantoms[0].clone()],
        dataset_uri: tmp.path().join("lake").display().to_string(),
        warehouse_uri: None,
        tenant_slug: None,
        register_lance_namespace: false,
        deidentify: true,
        deid_profile: DeidProfile::Basic,
        deid_policy_path: None,
        deid_salt: None,
        deid_uid_root: None,
        allow_default_salt: false,
        batch_size: 64,
        json: true,
    })
    .await;
    assert!(!report.ok);
    assert!(report.detail.contains("default salt"));
    assert!(!tmp.path().join("lake").exists());
}

#[tokio::test]
async fn export_kind_parsing_and_nifti_requires_study_and_series_uids() {
    assert_eq!(ExportKind::parse("series").unwrap(), ExportKind::Series);
    assert_eq!(ExportKind::parse("FRAMES").unwrap(), ExportKind::Frames);
    assert_eq!(ExportKind::parse("nifti").unwrap(), ExportKind::Nifti);
    assert_eq!(ExportKind::parse("nii").unwrap(), ExportKind::Nifti);
    assert!(ExportKind::parse("invalid").is_err());

    let tmp = tempfile::tempdir().unwrap();
    let no_study = run_export_offline(&ExportCliOptions {
        dataset_uri: tmp.path().display().to_string(),
        warehouse_uri: None,
        tenant_slug: None,
        kind: ExportKind::Nifti,
        format: Some("nii.gz".to_string()),
        output_path: tmp.path().join("out.nii.gz"),
        version: None,
        study_uid: None,
        series_uid: Some("1.2.3.1".to_string()),
        modality: None,
        patient_id: None,
        cohort_tag: None,
        limit: None,
        no_gzip: false,
        json: true,
    })
    .await;
    assert!(!no_study.ok);
    assert!(no_study.detail.contains("study-uid"));

    let no_series = run_export_offline(&ExportCliOptions {
        dataset_uri: tmp.path().display().to_string(),
        warehouse_uri: None,
        tenant_slug: None,
        kind: ExportKind::Nifti,
        format: Some("nii.gz".to_string()),
        output_path: tmp.path().join("out.nii.gz"),
        version: None,
        study_uid: Some("1.2.3".to_string()),
        series_uid: None,
        modality: None,
        patient_id: None,
        cohort_tag: None,
        limit: None,
        no_gzip: false,
        json: true,
    })
    .await;
    assert!(!no_series.ok);
    assert!(no_series.detail.contains("series-uid"));
}
