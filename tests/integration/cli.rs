use super::common::*;


#[tokio::test]
async fn test_cli_doctor_and_echo_subcommands_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let empty_dir = tmp.path().join("empty-data");
    std::fs::create_dir_all(&empty_dir).unwrap();

    // 1. tomo doctor on an empty dir reports ok/empty and creates zero files
    let doctor_report = tomo::cli::build_doctor_report(&tomo::cli::DoctorOptions {
        dataset_uri: empty_dir.display().to_string(),
        audit_log_path: None,
        spool_dir: None,
        worklist_path: None,
        json: true,
    })
    .await;
    assert!(doctor_report.ok);
    assert_eq!(doctor_report.lance.status, "empty");
    assert_eq!(std::fs::read_dir(&empty_dir).unwrap().count(), 0);

    // 2. Start local DIMSE SCP and run live tomo echo probe
    let scp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scp_addr = scp_listener.local_addr().unwrap();
    let (scp_tx, scp_rx) = tokio::sync::watch::channel(false);
    let scp_handle = tokio::spawn(tomo::dimse::serve_dimse_scp_with_shutdown(
        scp_listener,
        Arc::new(DicomLanceStore::new(tmp.path().join("scp-lance"))),
        DimseConfig {
            ae_title: "ECHO_SCP".to_string(),
            strict_ae_title: true,
            ..DimseConfig::default()
        },
        Arc::new(AppMetrics::new()),
        scp_rx,
    ));

    let ok_echo = tomo::cli::run_echo_probe(&tomo::cli::EchoOptions {
        target: scp_addr.to_string(),
        calling_ae: "TOMO_ECHO".to_string(),
        called_ae: "ECHO_SCP".to_string(),
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        timeout_secs: 5,
        json: true,
    })
    .await;
    assert!(ok_echo.ok, "expected C-ECHO success: {ok_echo:?}");
    assert_eq!(ok_echo.dimse_status, Some(0));
    assert!(!ok_echo.tls_enabled);

    // 3. Probe unreachable port -> ok: false, non-empty detail
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    let fail_echo = tomo::cli::run_echo_probe(&tomo::cli::EchoOptions {
        target: dead_addr.to_string(),
        calling_ae: "TOMO_ECHO".to_string(),
        called_ae: "ECHO_SCP".to_string(),
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        timeout_secs: 2,
        json: true,
    })
    .await;
    assert!(!fail_echo.ok);
    assert_eq!(fail_echo.dimse_status, None);
    assert!(!fail_echo.detail.is_empty());

    let _ = scp_tx.send(true);
    let _ = scp_handle.await;
}


#[tokio::test]
async fn test_cli_send_subcommand_dimse_and_stow_rs_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let phantom_dir = tmp.path().join("phantoms");
    let generated = generate_phantom_dicom_files(&phantom_dir).unwrap();
    assert!(generated.len() >= 3);

    // Stage 3 phantom slices inside a nested directory to exercise recursive discovery + batching
    let send_dir = tmp.path().join("outgoing");
    let nested_dir = send_dir.join("study-a/series-1");
    std::fs::create_dir_all(&nested_dir).unwrap();
    for (idx, src) in generated.iter().take(3).enumerate() {
        std::fs::copy(src, nested_dir.join(format!("slice-{idx}.dcm"))).unwrap();
    }
    std::fs::write(send_dir.join("notes.txt"), b"ignore me").unwrap();

    // 1. DIMSE C-STORE end-to-end (batch_size=2 -> 2 batches)
    let dimse_store = Arc::new(DicomLanceStore::new(tmp.path().join("dimse-lance")));
    let scp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scp_addr = scp_listener.local_addr().unwrap();
    let (scp_tx, scp_rx) = tokio::sync::watch::channel(false);
    let scp_handle = tokio::spawn(tomo::dimse::serve_dimse_scp_with_shutdown(
        scp_listener,
        Arc::clone(&dimse_store),
        DimseConfig {
            ae_title: "SEND_SCP".to_string(),
            strict_ae_title: true,
            ..DimseConfig::default()
        },
        Arc::new(AppMetrics::new()),
        scp_rx,
    ));

    let dimse_report = tomo::cli::run_send_push(&tomo::cli::SendOptions {
        target: scp_addr.to_string(),
        paths: vec![send_dir.clone()],
        calling_ae: "TOMO_SEND".to_string(),
        called_ae: "SEND_SCP".to_string(),
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        bearer_token: None,
        batch_size: 2,
        timeout_secs: 15,
        json: true,
    })
    .await;
    assert!(dimse_report.ok, "expected DIMSE send success: {dimse_report:?}");
    assert_eq!(dimse_report.protocol, "dimse");
    assert_eq!(dimse_report.files_discovered, 3);
    assert_eq!(dimse_report.files_sent, 3);
    assert_eq!(dimse_report.files_failed, 0);
    assert_eq!(dimse_report.batches, 2);
    assert!(dimse_report.bytes_sent > 0);
    assert!(!dimse_report.tls_enabled);
    assert!(dimse_report.dimse_non_zero_statuses.is_empty());

    let dimse_stats = dimse_store.get_stats().await.unwrap();
    assert_eq!(dimse_stats.frames_dataset.row_count, 3);

    // 2. STOW-RS end-to-end with Bearer token RBAC
    let stow_store = Arc::new(DicomLanceStore::new(tmp.path().join("stow-lance")));
    let http_app = build_router_with_config(
        Arc::clone(&stow_store),
        None,
        ServerConfig {
            annotate_tokens: vec!["send-secret-tok".to_string()],
            ..ServerConfig::default()
        },
    );
    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let (http_tx, http_rx) = tokio::sync::oneshot::channel::<()>();
    let http_handle = tokio::spawn(async move {
        let _ = axum::serve(http_listener, http_app)
            .with_graceful_shutdown(async {
                let _ = http_rx.await;
            })
            .await;
    });

    let stow_url = format!("stow://{http_addr}/dicomweb/studies");

    // Without token -> 401 rejected
    let unauth_report = tomo::cli::run_send_push(&tomo::cli::SendOptions {
        target: stow_url.clone(),
        paths: vec![send_dir.clone()],
        calling_ae: "TOMO_SEND".to_string(),
        called_ae: "TOMO".to_string(),
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        bearer_token: None,
        batch_size: 2,
        timeout_secs: 15,
        json: true,
    })
    .await;
    assert!(!unauth_report.ok);
    assert_eq!(unauth_report.protocol, "stow-rs");
    assert_eq!(unauth_report.files_sent, 0);

    // With valid Annotate token -> succeeds across 2 batches and never leaks token
    let ok_stow_report = tomo::cli::run_send_push(&tomo::cli::SendOptions {
        target: stow_url,
        paths: vec![send_dir],
        calling_ae: "TOMO_SEND".to_string(),
        called_ae: "TOMO".to_string(),
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        bearer_token: Some("send-secret-tok".to_string()),
        batch_size: 2,
        timeout_secs: 15,
        json: true,
    })
    .await;
    assert!(
        ok_stow_report.ok,
        "expected STOW-RS send success: {ok_stow_report:?}"
    );
    assert_eq!(ok_stow_report.protocol, "stow-rs");
    assert_eq!(ok_stow_report.files_discovered, 3);
    assert_eq!(ok_stow_report.files_sent, 3);
    assert_eq!(ok_stow_report.files_failed, 0);
    assert_eq!(ok_stow_report.batches, 2);
    assert!(ok_stow_report.bytes_sent > 0);
    assert_eq!(ok_stow_report.last_http_status, Some(200));
    let serialized = serde_json::to_string(&ok_stow_report).unwrap();
    assert!(!serialized.contains("send-secret-tok"));

    let stow_stats = stow_store.get_stats().await.unwrap();
    assert_eq!(stow_stats.frames_dataset.row_count, 3);

    let _ = scp_tx.send(true);
    let _ = http_tx.send(());
    let _ = scp_handle.await;
    let _ = http_handle.await;
}


#[test]
fn test_cli_deid_offline_ps315_deterministic_and_phi_free() {
    fn collect_rel_dcm_files(base: &std::path::Path, cur: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(cur).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() {
                collect_rel_dcm_files(base, &p, out);
            } else if p.extension().and_then(|e| e.to_str()) == Some("dcm") {
                out.push(
                    p.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }

    let tmp = TempDir::new().unwrap();
    let phantom_dir = tmp.path().join("phantoms");
    let generated = generate_phantom_dicom_files(&phantom_dir).unwrap();
    assert!(generated.len() >= 3);

    // Deliberately place PHI-like tokens in the input path to verify output path isolation
    let raw_dir = tmp.path().join("raw/DOE_JOHN_MRN999");
    std::fs::create_dir_all(&raw_dir).unwrap();
    let mut orig_meta: Vec<(String, String, String, String)> = Vec::new();
    for (idx, src) in generated.iter().take(3).enumerate() {
        let dst = raw_dir.join(format!("DOE_JOHN_{idx}.dcm"));
        std::fs::copy(src, &dst).unwrap();
        let bytes = std::fs::read(&dst).unwrap();
        let obj = dicom_object::from_reader(std::io::Cursor::new(&bytes)).unwrap();
        let pname = obj
            .element(dicom_dictionary_std::tags::PATIENT_NAME)
            .ok()
            .and_then(|e| e.to_str().ok())
            .map(|s| s.into_owned())
            .unwrap_or_default();
        let study_uid = obj
            .element(dicom_dictionary_std::tags::STUDY_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .into_owned();
        let series_uid = obj
            .element(dicom_dictionary_std::tags::SERIES_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .into_owned();
        let sop_uid = obj
            .element(dicom_dictionary_std::tags::SOP_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .into_owned();
        orig_meta.push((pname, study_uid, series_uid, sop_uid));
    }

    let out_dir_a = tmp.path().join("deid-out-a");
    let out_dir_b = tmp.path().join("deid-out-b");
    let out_dir_c = tmp.path().join("deid-out-c");

    // 1. Run offline de-identification with explicit clinical salt
    let report_a = tomo::cli::run_deid_offline(&tomo::cli::DeidCliOptions {
        paths: vec![raw_dir.clone()],
        output_dir: Some(out_dir_a.clone()),
        profile: tomo::deid::DeidProfile::RetainLongitudinalDates,
        policy_path: None,
        salt: Some("test-clinical-salt-v22".to_string()),
        uid_root: None,
        allow_default_salt: false,
        dry_run: false,
        json: true,
        mask_pixel_rects: Vec::new(),
        auto_mask_burned_in_banner_pct: None,
    });
    assert!(report_a.ok, "expected deid success: {report_a:?}");
    assert_eq!(report_a.files_discovered, 3);
    assert_eq!(report_a.files_processed, 3);
    assert_eq!(report_a.files_failed, 0);
    assert!(report_a.bytes_written > 0);
    assert!(!report_a.uses_default_salt);

    let report_json = serde_json::to_string(&report_a).unwrap();
    assert!(!report_json.contains("test-clinical-salt-v22"));
    assert!(!report_json.contains("DOE_JOHN"));
    assert!(!report_json.contains("PHANTOM"));

    let mut rel_a = Vec::new();
    collect_rel_dcm_files(&out_dir_a, &out_dir_a, &mut rel_a);
    rel_a.sort();
    assert_eq!(rel_a.len(), 3);

    for rel in &rel_a {
        assert!(!rel.contains("DOE_JOHN"));
        assert!(!rel.contains("MRN999"));
        let bytes = std::fs::read(out_dir_a.join(rel)).unwrap();
        assert_eq!(&bytes[128..132], b"DICM");

        let obj = dicom_object::from_reader(std::io::Cursor::new(&bytes)).unwrap();
        let removed = obj
            .element(dicom_dictionary_std::tags::PATIENT_IDENTITY_REMOVED)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(removed.trim(), "YES");

        let pname = obj
            .element(dicom_dictionary_std::tags::PATIENT_NAME)
            .unwrap()
            .to_str()
            .unwrap()
            .into_owned();
        assert!(pname.starts_with("ANON^"), "unexpected PatientName: {pname}");
        assert!(orig_meta.iter().all(|(op, _, _, _)| op != &pname));

        let study_uid = obj
            .element(dicom_dictionary_std::tags::STUDY_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .into_owned();
        let series_uid = obj
            .element(dicom_dictionary_std::tags::SERIES_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .into_owned();
        let sop_uid = obj
            .element(dicom_dictionary_std::tags::SOP_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .into_owned();
        assert!(study_uid.starts_with("2.25."));
        assert!(series_uid.starts_with("2.25."));
        assert!(sop_uid.starts_with("2.25."));
        assert!(orig_meta.iter().all(|(_, os, _, _)| os != &study_uid));
        assert!(orig_meta.iter().all(|(_, _, osr, _)| osr != &series_uid));
        assert!(orig_meta.iter().all(|(_, _, _, osp)| osp != &sop_uid));
        assert_eq!(obj.meta().media_storage_sop_instance_uid().trim(), sop_uid);
    }

    // 2. Same salt produces identical deterministic relative paths
    let report_b = tomo::cli::run_deid_offline(&tomo::cli::DeidCliOptions {
        paths: vec![raw_dir.clone()],
        output_dir: Some(out_dir_b.clone()),
        profile: tomo::deid::DeidProfile::RetainLongitudinalDates,
        policy_path: None,
        salt: Some("test-clinical-salt-v22".to_string()),
        uid_root: None,
        allow_default_salt: false,
        dry_run: false,
        json: true,
        mask_pixel_rects: Vec::new(),
        auto_mask_burned_in_banner_pct: None,
    });
    assert!(report_b.ok);
    let mut rel_b = Vec::new();
    collect_rel_dcm_files(&out_dir_b, &out_dir_b, &mut rel_b);
    rel_b.sort();
    assert_eq!(rel_a, rel_b);

    // 3. Different salt produces different remapped UID paths
    let report_c = tomo::cli::run_deid_offline(&tomo::cli::DeidCliOptions {
        paths: vec![raw_dir],
        output_dir: Some(out_dir_c.clone()),
        profile: tomo::deid::DeidProfile::RetainLongitudinalDates,
        policy_path: None,
        salt: Some("different-clinical-salt-v22".to_string()),
        uid_root: None,
        allow_default_salt: false,
        dry_run: false,
        json: true,
        mask_pixel_rects: Vec::new(),
        auto_mask_burned_in_banner_pct: None,
    });
    assert!(report_c.ok);
    let mut rel_c = Vec::new();
    collect_rel_dcm_files(&out_dir_c, &out_dir_c, &mut rel_c);
    rel_c.sort();
    assert_ne!(rel_a, rel_c);
}


#[tokio::test]
async fn test_cli_find_subcommand_study_series_and_redact_phi_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path().join("find-lance")));
    seed_phantoms_into_store(&store).await.unwrap();

    let scp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scp_addr = scp_listener.local_addr().unwrap();
    let (scp_tx, scp_rx) = tokio::sync::watch::channel(false);
    let scp_handle = tokio::spawn(tomo::dimse::serve_dimse_scp_with_shutdown(
        scp_listener,
        store,
        DimseConfig {
            ae_title: "FIND_SCP".to_string(),
            strict_ae_title: true,
            ..DimseConfig::default()
        },
        Arc::new(AppMetrics::new()),
        scp_rx,
    ));

    let base_opts = |level: tomo::cli::FindLevel| tomo::cli::FindOptions {
        target: scp_addr.to_string(),
        calling_ae: "TOMO_FIND".to_string(),
        called_ae: "FIND_SCP".to_string(),
        level,
        patient_id: None,
        patient_name: None,
        accession_number: None,
        study_uid: None,
        series_uid: None,
        sop_uid: None,
        study_date: None,
        modality: None,
        study_description: None,
        series_description: None,
        body_part: None,
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        timeout_secs: 15,
        limit: None,
        redact_phi: false,
        json: true,
    };

    // 1. STUDY query filtered by CT
    let mut ct_opts = base_opts(tomo::cli::FindLevel::Study);
    ct_opts.modality = Some("CT".to_string());
    let ct_report = tomo::cli::run_find_query(&ct_opts).await;
    assert!(ct_report.ok, "expected CT C-FIND success: {ct_report:?}");
    assert_eq!(ct_report.total_matches, 1);
    assert_eq!(ct_report.returned_matches, 1);
    assert!(!ct_report.truncated);
    assert!(!ct_report.phi_redacted);
    let ct_study_uid = ct_report.matches[0]
        .study_instance_uid
        .clone()
        .expect("StudyInstanceUID present");
    assert!(ct_report.matches[0].patient_id.is_some());

    // 2. STUDY query across all studies with --redact-phi and --limit 1
    let mut all_opts = base_opts(tomo::cli::FindLevel::Study);
    all_opts.redact_phi = true;
    all_opts.limit = Some(1);
    let all_report = tomo::cli::run_find_query(&all_opts).await;
    assert!(all_report.ok, "expected redacted C-FIND success: {all_report:?}");
    assert_eq!(all_report.total_matches, 2);
    assert_eq!(all_report.returned_matches, 1);
    assert!(all_report.truncated);
    assert!(all_report.phi_redacted);
    assert!(all_report.matches[0].patient_id.is_none());
    assert!(all_report.matches[0].patient_name.is_none());
    assert!(all_report.matches[0].accession_number.is_none());

    // 3. SERIES query scoped to the CT study
    let mut series_opts = base_opts(tomo::cli::FindLevel::Series);
    series_opts.study_uid = Some(ct_study_uid);
    let series_report = tomo::cli::run_find_query(&series_opts).await;
    assert!(series_report.ok, "expected SERIES C-FIND success: {series_report:?}");
    assert!(series_report.total_matches >= 1);
    for m in &series_report.matches {
        assert!(m.series_instance_uid.is_some());
        assert!(m.modality.is_some());
    }

    // 4. PATIENT root query
    let patient_report =
        tomo::cli::run_find_query(&base_opts(tomo::cli::FindLevel::Patient)).await;
    assert!(patient_report.ok, "expected PATIENT C-FIND success: {patient_report:?}");
    assert_eq!(patient_report.total_matches, 2);

    let _ = scp_tx.send(true);
    let _ = scp_handle.await;
}


#[tokio::test]
async fn test_cli_get_subcommand_series_and_instance_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path().join("get-lance")));
    seed_phantoms_into_store(&store).await.unwrap();

    let scp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scp_addr = scp_listener.local_addr().unwrap();
    let (scp_tx, scp_rx) = tokio::sync::watch::channel(false);
    let scp_handle = tokio::spawn(tomo::dimse::serve_dimse_scp_with_shutdown(
        scp_listener,
        store,
        DimseConfig {
            ae_title: "GET_SCP".to_string(),
            strict_ae_title: true,
            ..DimseConfig::default()
        },
        Arc::new(AppMetrics::new()),
        scp_rx,
    ));

    // 1. IMAGE-level C-GET (auto-inferred from study + series + sop UID)
    let out_img = tmp.path().join("out-img");
    let img_report = tomo::cli::run_get_retrieve(&tomo::cli::GetOptions {
        target: scp_addr.to_string(),
        output_dir: out_img.clone(),
        calling_ae: "TOMO_GET".to_string(),
        called_ae: "GET_SCP".to_string(),
        level: None,
        study_uid: "1.2.826.0.1.3680043.10.5432.1001".to_string(),
        series_uid: Some("1.2.826.0.1.3680043.10.5432.1001.1".to_string()),
        sop_uid: Some("1.2.826.0.1.3680043.10.5432.1001.1.1".to_string()),
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        timeout_secs: 30,
        json: true,
    })
    .await;
    assert!(img_report.ok, "expected IMAGE C-GET success: {img_report:?}");
    assert_eq!(img_report.level, "IMAGE");
    assert_eq!(img_report.dimse_status, Some(0));
    assert_eq!(img_report.completed, 1);
    assert_eq!(img_report.failed, 0);
    assert_eq!(img_report.files_written, 1);
    assert!(img_report.bytes_written > 0);
    let img_path = out_img
        .join("1.2.826.0.1.3680043.10.5432.1001")
        .join("1.2.826.0.1.3680043.10.5432.1001.1")
        .join("1.2.826.0.1.3680043.10.5432.1001.1.1.dcm");
    let img_bytes = std::fs::read(&img_path).expect("retrieved single DICOM file exists");
    assert_eq!(&img_bytes[128..132], b"DICM");
    let parsed_img = dicom_object::from_reader(std::io::Cursor::new(&img_bytes)).unwrap();
    assert_eq!(
        parsed_img
            .element(dicom_dictionary_std::tags::SOP_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        "1.2.826.0.1.3680043.10.5432.1001.1.1"
    );

    // 2. SERIES-level C-GET (Brain MR phantom = 48 frames)
    let out_series = tmp.path().join("out-series");
    let series_report = tomo::cli::run_get_retrieve(&tomo::cli::GetOptions {
        target: scp_addr.to_string(),
        output_dir: out_series,
        calling_ae: "TOMO_GET".to_string(),
        called_ae: "GET_SCP".to_string(),
        level: None,
        study_uid: "1.2.826.0.1.3680043.10.5432.2001".to_string(),
        series_uid: Some("1.2.826.0.1.3680043.10.5432.2001.1".to_string()),
        sop_uid: None,
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        timeout_secs: 30,
        json: true,
    })
    .await;
    assert!(
        series_report.ok,
        "expected SERIES C-GET success: {series_report:?}"
    );
    assert_eq!(series_report.level, "SERIES");
    assert_eq!(series_report.completed, 48);
    assert_eq!(series_report.failed, 0);
    assert_eq!(series_report.files_written, 48);
    assert!(series_report.bytes_written > 0);

    let _ = scp_tx.send(true);
    let _ = scp_handle.await;
}


#[tokio::test]
async fn test_cli_dump_and_ingest_subcommands_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let phantoms = generate_phantom_dicom_files(&tmp.path().join("raw")).unwrap();
    assert!(phantoms.len() >= 4);

    let incoming = tmp.path().join("incoming/study-1");
    std::fs::create_dir_all(&incoming).unwrap();
    for (idx, src) in phantoms.iter().take(4).enumerate() {
        std::fs::copy(src, incoming.join(format!("slice-{idx}.dcm"))).unwrap();
    }

    // 1. tomo dump (unredacted + redacted)
    let first_slice = incoming.join("slice-0.dcm");
    let raw_dump = tomo::cli::run_dump_file(&tomo::cli::DumpOptions {
        path: first_slice.clone(),
        filter_tags: Vec::new(),
        redact_phi: false,
        max_depth: 6,
        json: true,
    });
    assert!(raw_dump.ok, "expected dump success: {raw_dump:?}");
    assert!(!raw_dump.meta.as_ref().unwrap().transfer_syntax_uid.is_empty());
    assert!(raw_dump.elements.iter().any(|e| e.keyword == "Modality"));

    let redacted_dump = tomo::cli::run_dump_file(&tomo::cli::DumpOptions {
        path: first_slice,
        filter_tags: Vec::new(),
        redact_phi: true,
        max_depth: 6,
        json: true,
    });
    assert!(redacted_dump.ok);
    assert!(redacted_dump.phi_redacted);
    assert_eq!(
        redacted_dump
            .elements
            .iter()
            .find(|e| e.keyword == "PatientName")
            .unwrap()
            .value,
        "[REDACTED]"
    );

    // 2. tomo ingest (offline multi-batch with PS3.15 de-identification)
    let lake_dir = tmp.path().join("lakehouse");
    let ingest_report = tomo::cli::run_ingest_offline(&tomo::cli::IngestCliOptions {
        paths: vec![incoming],
        dataset_uri: lake_dir.display().to_string(),
        warehouse_uri: None,
        tenant_slug: None,
        register_lance_namespace: false,
        deidentify: true,
        deid_profile: tomo::deid::DeidProfile::RetainLongitudinalDates,
        deid_policy_path: None,
        deid_salt: Some("ingest-secret-v23".to_string()),
        deid_uid_root: None,
        allow_default_salt: false,
        batch_size: 2,
        json: true,
    })
    .await;
    assert!(
        ingest_report.ok,
        "expected offline ingest success: {ingest_report:?}"
    );
    assert_eq!(ingest_report.files_discovered, 4);
    assert_eq!(ingest_report.batches, 2);
    assert_eq!(ingest_report.frames_ingested, 4);
    assert!(ingest_report.deidentified);
    assert!(ingest_report.series_version.is_some());
    assert!(ingest_report.frames_version.is_some());
    let serialized = serde_json::to_string(&ingest_report).unwrap();
    assert!(!serialized.contains("ingest-secret-v23"));

    // 3. Cross-check with tomo doctor and verify de-identified rows inside Lance v2.2
    let doctor = tomo::cli::build_doctor_report(&tomo::cli::DoctorOptions {
        dataset_uri: lake_dir.display().to_string(),
        audit_log_path: None,
        spool_dir: None,
        worklist_path: None,
        json: true,
    })
    .await;
    assert!(doctor.ok, "expected doctor ok after ingest: {doctor:?}");
    assert_eq!(doctor.lance.frames_rows, 4);
    assert!(doctor.lance.series_rows >= 1);

    let store = DicomLanceStore::new(&lake_dir);
    let series_rows = store.query_series_rows(None, None, None).await.unwrap();
    assert!(!series_rows.is_empty());
    for row in &series_rows {
        assert!(
            row.patient_name.starts_with("ANON^"),
            "expected de-identified PatientName, got {}",
            row.patient_name
        );
        assert!(
            row.study_instance_uid.starts_with("2.25."),
            "expected remapped StudyInstanceUID, got {}",
            row.study_instance_uid
        );
    }
}


#[tokio::test]
async fn test_cli_export_subcommand_parquet_arrow_and_nifti_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let lake_dir = tmp.path().join("export-lake");
    let store = Arc::new(DicomLanceStore::new(&lake_dir));
    seed_phantoms_into_store(&store).await.unwrap();

    // 1. Series Parquet export (CT filter -> 1 series)
    let parquet_path = tmp.path().join("exports/series.parquet");
    let pq_report = tomo::cli::run_export_offline(&tomo::cli::ExportCliOptions {
        dataset_uri: lake_dir.display().to_string(),
        warehouse_uri: None,
        tenant_slug: None,
        kind: tomo::cli::ExportKind::Series,
        format: Some("parquet".to_string()),
        output_path: parquet_path.clone(),
        version: None,
        study_uid: None,
        series_uid: None,
        modality: Some("CT".to_string()),
        patient_id: None,
        cohort_tag: None,
        limit: None,
        no_gzip: false,
        json: true,
    })
    .await;
    assert!(pq_report.ok, "expected parquet export success: {pq_report:?}");
    assert_eq!(pq_report.rows_exported, 1);
    assert!(pq_report.bytes_written > 0);
    assert!(pq_report.dataset_version.is_some());
    let pq_bytes = std::fs::read(&parquet_path).unwrap();
    assert_eq!(&pq_bytes[..4], b"PAR1");

    // 2. Frames Arrow IPC export (limit 10)
    let arrow_path = tmp.path().join("exports/frames.arrow");
    let ar_report = tomo::cli::run_export_offline(&tomo::cli::ExportCliOptions {
        dataset_uri: lake_dir.display().to_string(),
        warehouse_uri: None,
        tenant_slug: None,
        kind: tomo::cli::ExportKind::Frames,
        format: Some("arrow".to_string()),
        output_path: arrow_path.clone(),
        version: None,
        study_uid: None,
        series_uid: None,
        modality: None,
        patient_id: None,
        cohort_tag: None,
        limit: Some(10),
        no_gzip: false,
        json: true,
    })
    .await;
    assert!(ar_report.ok, "expected arrow export success: {ar_report:?}");
    assert_eq!(ar_report.rows_exported, 10);
    let ar_bytes = std::fs::read(&arrow_path).unwrap();
    assert_eq!(&ar_bytes[..6], b"ARROW1");

    // 3. 3D NIfTI-1 (.nii.gz) volume export (Brain MR phantom = 48 slices)
    let nii_path = tmp.path().join("exports/brain.nii.gz");
    let nii_report = tomo::cli::run_export_offline(&tomo::cli::ExportCliOptions {
        dataset_uri: lake_dir.display().to_string(),
        warehouse_uri: None,
        tenant_slug: None,
        kind: tomo::cli::ExportKind::Nifti,
        format: Some("nii.gz".to_string()),
        output_path: nii_path.clone(),
        version: None,
        study_uid: Some("1.2.826.0.1.3680043.10.5432.2001".to_string()),
        series_uid: Some("1.2.826.0.1.3680043.10.5432.2001.1".to_string()),
        modality: None,
        patient_id: None,
        cohort_tag: None,
        limit: None,
        no_gzip: false,
        json: true,
    })
    .await;
    assert!(nii_report.ok, "expected nifti export success: {nii_report:?}");
    assert_eq!(nii_report.format, "nii.gz");
    assert_eq!(nii_report.rows_exported, 48);
    let nii_bytes = std::fs::read(&nii_path).unwrap();
    assert_eq!(&nii_bytes[..2], &[0x1f, 0x8b]);
    let decoded = tomo::nifti::decode_nifti_volume(&nii_bytes).unwrap();
    assert_eq!(decoded.dims[2], 48);
}
