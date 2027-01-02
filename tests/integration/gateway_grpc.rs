use super::common::*;


#[tokio::test]
async fn test_v010_incremental_series_reconcile_http_pacs_route_and_openapi() {
    let source_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let audit_path = source_dir.path().join("route-audit.ndjson");

    let source_store = Arc::new(DicomLanceStore::new(source_dir.path()));
    let dest_store = Arc::new(DicomLanceStore::new(dest_dir.path()));

    // 1. Seed phantom into helper store, reconstruct 3 individual MR slices, and ingest
    //    one slice at a time + replay a duplicate slice to verify incremental frame_count
    //    reconciliation & cohort tag preservation.
    let helper_dir = tempfile::tempdir().unwrap();
    let helper_store = Arc::new(DicomLanceStore::new(helper_dir.path()));
    seed_phantoms_into_store(&helper_store).await.unwrap();
    let (helper_ds, handles) = helper_store
        .resolve_instance_handles(MR_STUDY_UID, Some(MR_SERIES_UID), None)
        .await
        .unwrap();
    assert_eq!(handles.len(), MR_SLICES);

    for (idx, h) in handles.iter().take(3).enumerate() {
        let input = DicomLanceStore::read_resolved_instance(&helper_ds, h)
            .await
            .unwrap();
        let part10 = tomo::part10::encode_reconstructed_part10(
            &input,
            tomo::part10::Part10TransferSyntax::ExplicitVrLittleEndian,
        )
        .unwrap();
        let parsed =
            tomo::dicom_ingest::parse_dicom_instances(&[bytes::Bytes::from(part10)])
                .unwrap();
        source_store.ingest(&parsed).await.unwrap();
        if idx == 1 {
            source_store
                .update_series_tags(MR_STUDY_UID, MR_SERIES_UID, &["route-cohort".to_string()])
                .await
                .unwrap();
        }
        let summary = source_store
            .get_series_summary(MR_STUDY_UID, MR_SERIES_UID)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(summary.frame_count as usize, idx + 1);
    }

    // Replaying slice 0 must keep frame_count == 3 and preserve cohort_tags
    let first_input = DicomLanceStore::read_resolved_instance(&helper_ds, &handles[0])
        .await
        .unwrap();
    let first_part10 = tomo::part10::encode_reconstructed_part10(
        &first_input,
        tomo::part10::Part10TransferSyntax::ExplicitVrLittleEndian,
    )
    .unwrap();
    let first_parsed =
        tomo::dicom_ingest::parse_dicom_instances(&[bytes::Bytes::from(first_part10)])
            .unwrap();
    source_store.ingest(&first_parsed).await.unwrap();
    let reconciled = source_store
        .get_series_summary(MR_STUDY_UID, MR_SERIES_UID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reconciled.frame_count, 3);
    assert_eq!(reconciled.cohort_tags, vec!["route-cohort".to_string()]);

    // 2. Destination DIMSE SCP receiving HTTP-triggered C-STORE traffic
    let dest_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dest_addr = dest_listener.local_addr().unwrap();
    let (dest_tx, dest_rx) = tokio::sync::watch::channel(false);
    let dest_cfg = DimseConfig {
        ae_title: "DEST_AE".to_string(),
        strict_ae_title: true,
        ..DimseConfig::default()
    };
    let dest_handle = tokio::spawn(tomo::dimse::serve_dimse_scp_with_shutdown(
        dest_listener,
        dest_store.clone(),
        dest_cfg,
        Arc::new(AppMetrics::new()),
        dest_rx,
    ));

    let read_tok = "v10-read-tok";
    let ann_tok = "v10-ann-tok";
    let mut move_dests = std::collections::BTreeMap::new();
    move_dests.insert("DEST_AE".to_string(), dest_addr.to_string());

    let cfg = ServerConfig {
        read_tokens: vec![read_tok.to_string()],
        annotate_tokens: vec![ann_tok.to_string()],
        dimse_ae_title: Some("PRIMARY_AE".to_string()),
        dimse_move_destinations: move_dests,
        audit_log_path: Some(audit_path.clone()),
        ..ServerConfig::default()
    };
    let metrics = Arc::new(AppMetrics::new());
    let audit = Arc::new(tomo::audit::AuditSink::open(&audit_path).unwrap());
    let app = tomo::api::build_router_with_metrics_jobs_and_audit(
        source_store.clone(),
        None,
        cfg,
        Arc::clone(&metrics),
        Arc::new(tomo::jobs::JobManager::new()),
        Arc::clone(&audit),
    );

    // 3. GET /api/openapi.json (read role allowed) & /api/stats destination exposure check
    let openapi_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/openapi.json")
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(openapi_res.status(), StatusCode::OK);
    let openapi_json: serde_json::Value =
        serde_json::from_slice(&openapi_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(openapi_json["openapi"], "3.1.0");
    assert_eq!(openapi_json["info"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(openapi_json["paths"]["/api/studies/{study}/route"].is_object());

    let stats_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stats_res.status(), StatusCode::OK);
    let stats_text = String::from_utf8(
        stats_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let stats_json: serde_json::Value = serde_json::from_str(&stats_text).unwrap();
    assert_eq!(
        stats_json["dimse_move_destinations"],
        serde_json::json!(["DEST_AE"])
    );
    assert!(
        !stats_text.contains(&dest_addr.to_string()),
        "stats response leaked raw destination socket address"
    );

    // 4. RBAC: read role is forbidden on POST /api/studies/{study}/route; annotate role succeeds
    let route_forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/studies/{MR_STUDY_UID}/route"))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"destination_ae":"DEST_AE"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(route_forbidden.status(), StatusCode::FORBIDDEN);

    let route_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/studies/{MR_STUDY_UID}/route"))
                .header(header::AUTHORIZATION, format!("Bearer {ann_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"destination_ae":"DEST_AE","series_uid":"{MR_SERIES_UID}"}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(route_ok.status(), StatusCode::OK);
    let route_json: serde_json::Value =
        serde_json::from_slice(&route_ok.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(route_json["instances_total"], 3);
    assert_eq!(route_json["instances_sent"], 3);
    assert_eq!(route_json["instances_failed"], 0);
    assert_eq!(route_json["status"], "ok");

    // 5. Verify destination store reconciled frame_count == 3, durable audit event, and Prometheus counter
    let dest_summary = dest_store
        .get_series_summary(MR_STUDY_UID, MR_SERIES_UID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dest_summary.frame_count, 3);

    let audit_report = audit.read_tail_and_verify(50);
    assert!(audit_report.chain_valid, "{:?}", audit_report.error);
    assert!(audit_report
        .entries
        .iter()
        .any(|e| e.event == "study_routed" && e.outcome == "success"));

    let metrics_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(metrics_res.status(), StatusCode::OK);
    let metrics_text = String::from_utf8(
        metrics_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(metrics_text.contains(r#"tomo_study_routes_total{outcome="success"} 1"#));
    assert!(metrics_text.contains("tomo_dimse_c_move_instances_sent_total 3"));

    let _ = dest_tx.send(true);
    let _ = dest_handle.await;
}


#[tokio::test]
async fn m02_spool_20_slice_ct_single_lance_commit_resend_dedup_and_zero_phi_webhook() {
    #[derive(Clone)]
    struct HookRecv {
        events: Arc<tokio::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    }

    async fn hook_handler(
        axum::extract::State(state): axum::extract::State<HookRecv>,
        headers: axum::http::HeaderMap,
        body: axum::body::Bytes,
    ) -> StatusCode {
        let ev = headers
            .get("x-tomo-event")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        state.events.lock().await.push((ev, json));
        StatusCode::OK
    }

    let hook_state = HookRecv {
        events: Arc::new(tokio::sync::Mutex::new(Vec::new())),
    };
    let hook_router = Router::new()
        .route("/hook", post(hook_handler))
        .with_state(hook_state.clone());
    let hook_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook_listener.local_addr().unwrap();
    let hook_task = tokio::spawn(async move {
        let _ = axum::serve(hook_listener, hook_router).await;
    });

    let tmp = TempDir::new().unwrap();
    let lance_dir = tmp.path().join("lance");
    let spool_dir = tmp.path().join("spool");
    let store = Arc::new(DicomLanceStore::new(&lance_dir));
    let metrics = Arc::new(AppMetrics::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::new(
        vec![tomo::webhooks::WebhookTargetConfig {
            id: "wh-spool".to_string(),
            url: format!("http://{hook_addr}/hook"),
            secret: Some("spool-hmac".to_string()),
            events: vec!["study.assembled".to_string()],
            max_retries: 2,
            timeout_ms: 2000,
        }],
        Arc::clone(&metrics),
    ));

    let spooler = tomo::spool::StudySpooler::open(
        tomo::spool::SpoolConfig {
            spool_dir: spool_dir.clone(),
            ingest_mode: tomo::spool::IngestMode::Both,
            grace_ms: 40,
            idle_debounce_ms: 5_000,
            max_study_wait_ms: 60_000,
            scan_interval_ms: 20,
            deid: None,
            ..tomo::spool::SpoolConfig::default()
        },
        Some(Arc::clone(&store)),
        Some(Arc::clone(&webhooks)),
        Some(Arc::clone(&metrics)),
    )
    .unwrap();

    let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);
    let scp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scp_addr = scp_listener.local_addr().unwrap();
    let cfg = DimseConfig {
        ae_title: "GATEWAY_SCP".to_string(),
        strict_ae_title: false,
        webhooks: Some(Arc::clone(&webhooks)),
        ingest_mode: tomo::spool::IngestMode::Both,
        spooler: Some(Arc::clone(&spooler)),
        ..DimseConfig::default()
    };
    let scp_task = tokio::spawn(serve_dimse_scp_with_audit_and_shutdown(
        scp_listener,
        Arc::clone(&store),
        cfg,
        Arc::clone(&metrics),
        audit,
        shut_rx,
    ));

    let study_uid = "1.2.840.9999.20";
    let series_uid = "1.2.840.9999.20.1";
    let slices: Vec<Vec<u8>> = (1..=20)
        .map(|i| {
            build_m02_ct_slice_part10(
                study_uid,
                series_uid,
                &format!("1.2.840.9999.20.1.{i}"),
                i,
                TS_EXPLICIT_VR_LE,
            )
        })
        .collect();
    let slice_refs: Vec<&[u8]> = slices.iter().map(Vec::as_slice).collect();

    // 1. Initial 20-slice C-STORE batch -> single Lance commit + staged files + zero-PHI webhook
    let statuses1 = send_c_store_part10_batch(scp_addr, "CT_SCANNER", "GATEWAY_SCP", &slice_refs)
        .await
        .unwrap();
    assert_eq!(statuses1.len(), 20);
    assert!(statuses1.iter().all(|&s| s == 0));

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if !hook_state.events.lock().await.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for first study.assembled webhook"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let stats1 = store.get_stats().await.unwrap();
    assert_eq!(stats1.series_dataset.row_count, 1);
    assert_eq!(stats1.frames_dataset.row_count, 20);
    let version_after_first = stats1.series_dataset.version;
    assert!(
        version_after_first > 0 && version_after_first <= 6,
        "expected single batched store.ingest transaction set (not 20 per-slice commits), got version {version_after_first}"
    );

    let (ev1, env1) = hook_state.events.lock().await[0].clone();
    assert_eq!(ev1, "study.assembled");
    assert_eq!(env1["event"], "study.assembled");
    let body1 = &env1["data"];
    assert_eq!(body1["sop_count"], 20);
    assert_eq!(body1["series_count"], 1);
    assert_eq!(body1["receive_count"], 1);
    assert_eq!(body1["is_duplicate_resend"], false);
    assert_eq!(body1["ingest_mode"], "both");
    assert_eq!(body1["lance_series_ingested"], 1);
    assert_eq!(body1["lance_frames_ingested"], 20);
    assert!(body1["manifest_claim_uri"].as_str().unwrap().starts_with("file://"));

    let raw_wh1 = serde_json::to_string(&env1).unwrap();
    for forbidden in [
        "PHI-PATIENT-001",
        "Secret^Patient",
        "1.2.840.9999.20",
        "CHEST PE SECRET",
        "DEV-SN-987",
        "study_instance_uid",
    ] {
        assert!(
            !raw_wh1.contains(forbidden),
            "webhook leaked PHI/Safe-Harbor token {forbidden:?}: {raw_wh1}"
        );
    }

    // Verify manifest.json and staged .dcm files on disk
    let study_hash = tomo::spool::sha256_hex(study_uid);
    let manifest_path = spool_dir
        .join("manifests")
        .join(&study_hash[..16])
        .join("manifest.json");
    assert!(manifest_path.exists());
    let manifest: tomo::spool::StudyManifest =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(manifest.sop_count, 20);
    assert_eq!(manifest.series[0].staged_part10_paths.len(), 20);
    for rel in &manifest.series[0].staged_part10_paths {
        assert!(spool_dir.join(rel).exists(), "missing staged file {rel}");
    }

    // 2. Identical resend -> duplicate detection skips Lance commit, increments receive_count
    let statuses2 = send_c_store_part10_batch(scp_addr, "CT_SCANNER", "GATEWAY_SCP", &slice_refs)
        .await
        .unwrap();
    assert!(statuses2.iter().all(|&s| s == 0));

    let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if hook_state.events.lock().await.len() >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline2,
            "timed out waiting for second study.assembled webhook"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let stats2 = store.get_stats().await.unwrap();
    assert_eq!(stats2.series_dataset.version, version_after_first);

    let (ev2, env2) = hook_state.events.lock().await[1].clone();
    assert_eq!(ev2, "study.assembled");
    assert_eq!(env2["event"], "study.assembled");
    let body2 = &env2["data"];
    assert_eq!(body2["receive_count"], 2);
    assert_eq!(body2["is_duplicate_resend"], true);
    assert_eq!(body2["lance_series_ingested"], 0);
    assert_eq!(body2["lance_frames_ingested"], 0);

    let prom = metrics.render_prometheus(Some(&stats2));
    assert!(prom.contains("tomo_study_complete_duration_seconds_count 2"));
    assert!(prom.contains("tomo_spool_studies_active 0"));

    scp_task.abort();
    spooler.shutdown().await.unwrap();
    hook_task.abort();
}


#[tokio::test]
async fn m02_header_only_streaming_strips_ct_pixels_including_deflated_and_keeps_sr() {
    let tmp = TempDir::new().unwrap();
    let lance_dir = tmp.path().join("lance");
    let spool_dir = tmp.path().join("spool");
    let store = Arc::new(DicomLanceStore::new(&lance_dir));
    let metrics = Arc::new(AppMetrics::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());

    let spooler = tomo::spool::StudySpooler::open(
        tomo::spool::SpoolConfig {
            spool_dir,
            ingest_mode: tomo::spool::IngestMode::HeaderOnly,
            grace_ms: 30,
            idle_debounce_ms: 5_000,
            max_study_wait_ms: 60_000,
            scan_interval_ms: 20,
            deid: None,
            ..tomo::spool::SpoolConfig::default()
        },
        Some(Arc::clone(&store)),
        None,
        Some(Arc::clone(&metrics)),
    )
    .unwrap();

    let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);
    let scp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scp_addr = scp_listener.local_addr().unwrap();
    let cfg = DimseConfig {
        ae_title: "HDR_SCP".to_string(),
        strict_ae_title: false,
        ingest_mode: tomo::spool::IngestMode::HeaderOnly,
        spooler: Some(Arc::clone(&spooler)),
        ..DimseConfig::default()
    };
    let scp_task = tokio::spawn(serve_dimse_scp_with_audit_and_shutdown(
        scp_listener,
        Arc::clone(&store),
        cfg,
        Arc::clone(&metrics),
        audit,
        shut_rx,
    ));

    let study_uid = "1.2.840.9999.30";
    let ct_series_uid = "1.2.840.9999.30.1";
    let sr_series_uid = "1.2.840.9999.30.2";

    let deflated_ct = build_m02_ct_slice_part10(
        study_uid,
        ct_series_uid,
        "1.2.840.9999.30.1.1",
        1,
        TS_DEFLATED_EXPLICIT_VR_LE,
    );

    // Build an SR pointing to the CT series via (0008,1115) ReferencedSeriesSequence
    let mut sr_obj = InMemDicomObject::new_empty();
    sr_obj.put_element(DataElement::new(
        tags::SOP_CLASS_UID,
        VR::UI,
        PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.88.33"),
    ));
    sr_obj.put_element(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from("1.2.840.9999.30.2.1"),
    ));
    sr_obj.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(study_uid),
    ));
    sr_obj.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(sr_series_uid),
    ));
    sr_obj.put_element(DataElement::new(
        tags::MODALITY,
        VR::CS,
        PrimitiveValue::from("SR"),
    ));
    sr_obj.put_element(DataElement::new(
        tags::SERIES_DESCRIPTION,
        VR::LO,
        PrimitiveValue::from("AI Finding Report"),
    ));
    let mut text_item = InMemDicomObject::new_empty();
    text_item.put_element(DataElement::new(
        tags::VALUE_TYPE,
        VR::CS,
        PrimitiveValue::from("TEXT"),
    ));
    text_item.put_element(DataElement::new(
        tags::TEXT_VALUE,
        VR::UT,
        PrimitiveValue::from("Acute PE detected in RLL"),
    ));
    sr_obj.put_element(DataElement::new(
        tags::CONTENT_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![text_item]),
    ));
    let mut ref_item = InMemDicomObject::new_empty();
    ref_item.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(ct_series_uid),
    ));
    sr_obj.put_element(DataElement::new(
        tags::REFERENCED_SERIES_SEQUENCE,
        VR::SQ,
        DataSetSequence::from(vec![ref_item]),
    ));
    let sr_file = sr_obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(TS_EXPLICIT_VR_LE)
                .media_storage_sop_class_uid("1.2.840.10008.5.1.4.1.1.88.33")
                .media_storage_sop_instance_uid("1.2.840.9999.30.2.1"),
        )
        .unwrap();
    let mut sr_bytes = Vec::new();
    sr_file.write_all(&mut sr_bytes).unwrap();

    let batch = [deflated_ct.as_slice(), sr_bytes.as_slice()];
    let statuses = send_c_store_part10_batch(scp_addr, "CT_SCANNER", "HDR_SCP", &batch)
        .await
        .unwrap();
    assert_eq!(statuses, vec![0, 0]);

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if store
            .get_series_summary(study_uid, ct_series_uid)
            .await
            .unwrap()
            .is_some()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for header_only study commit"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let ct_summary = store
        .get_series_summary(study_uid, ct_series_uid)
        .await
        .unwrap()
        .expect("CT header-only series stored");
    assert_eq!(ct_summary.frame_count, 0);
    assert_eq!(ct_summary.instance_count, 1);
    assert_eq!(ct_summary.manufacturer.as_deref(), Some("Philips"));
    assert_eq!(ct_summary.protocol_name.as_deref(), Some("PE_PROTOCOL"));
    assert_eq!(ct_summary.slice_thickness_mm, Some(1.5));
    assert_eq!(ct_summary.ctdi_vol, Some(28.4));

    let sr_summary = store
        .get_series_summary(study_uid, sr_series_uid)
        .await
        .unwrap()
        .expect("SR series stored");
    assert!(sr_summary.sr_text.contains("Acute PE detected in RLL"));
    assert_eq!(sr_summary.referenced_series_uids, vec![ct_series_uid]);

    scp_task.abort();
    spooler.shutdown().await.unwrap();
}


#[tokio::test]
async fn m03_route_study_outbound_stow_rs_loopback() {
    let src_tmp = TempDir::new().unwrap();
    let src_store = Arc::new(DicomLanceStore::new(src_tmp.path()));
    seed_phantoms_into_store(&src_store).await.unwrap();

    let src_metrics = Arc::new(AppMetrics::new());
    let src_app = build_router_with_metrics(
        Arc::clone(&src_store),
        None,
        ServerConfig::default(),
        Arc::clone(&src_metrics),
    );

    // Create a Secondary Capture first on source store
    let sc_res = src_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/secondary-capture"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "series_description": "STOW Forwarded SC",
                        "seed": "m03-stow-seed"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sc_res.status(), StatusCode::CREATED);
    let sc_json: serde_json::Value =
        serde_json::from_slice(&sc_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let sc_series_uid = sc_json["sc_series_instance_uid"].as_str().unwrap().to_string();

    // Stand up a remote DICOMweb STOW-RS receiver store on loopback HTTP
    let dst_tmp = TempDir::new().unwrap();
    let dst_store = Arc::new(DicomLanceStore::new(dst_tmp.path()));
    let dst_app = build_router(Arc::clone(&dst_store), None);
    let dst_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dst_addr = dst_listener.local_addr().unwrap();
    let dst_task = tokio::spawn(async move {
        let _ = axum::serve(dst_listener, dst_app).await;
    });

    // Push ONLY the SC series via POST /api/studies/{study}/route using stow:// URL
    let route_res = src_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/studies/{CT_STUDY_UID}/route"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "destination_url": format!("stow://{dst_addr}/dicomweb/studies"),
                        "series_uid": sc_series_uid
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(route_res.status(), StatusCode::OK);
    let route_json: serde_json::Value =
        serde_json::from_slice(&route_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(route_json["status"], "ok");
    assert_eq!(route_json["instances_total"], 1);
    assert_eq!(route_json["instances_sent"], 1);
    assert_eq!(route_json["instances_failed"], 0);

    // Verify remote STOW-RS receiver store indexed the Secondary Capture series
    let remote_sc = dst_store
        .get_series_summary(CT_STUDY_UID, &sc_series_uid)
        .await
        .unwrap()
        .expect("remote store received SC via STOW-RS");
    assert_eq!(remote_sc.modality, "SC");
    assert_eq!(remote_sc.series_description, "STOW Forwarded SC");

    let prom = src_metrics.render_prometheus(None);
    assert!(prom.contains("tomo_stow_pushes_total{outcome=\"success\"} 1"));
    assert!(prom.contains("tomo_study_routes_total{outcome=\"success\"} 1"));

    dst_task.abort();
}


#[tokio::test]
async fn test_gateway_status_api_spool_peers_and_redaction() {
    let tmp = TempDir::new().unwrap();
    let lance_dir = tmp.path().join("lance");
    let spool_dir = tmp.path().join("spool");
    let phantom_dir = tmp.path().join("phantoms");
    let store = Arc::new(DicomLanceStore::new(&lance_dir));
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(tomo::jobs::JobManager::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::new(
        Vec::new(),
        Arc::clone(&metrics),
    ));

    let spooler = tomo::spool::StudySpooler::open(
        tomo::spool::SpoolConfig {
            spool_dir,
            staging_uri: None,
            staging_storage_options: Default::default(),
            ingest_mode: tomo::spool::IngestMode::Both,
            grace_ms: 60_000,
            idle_debounce_ms: 60_000,
            max_study_wait_ms: 120_000,
            scan_interval_ms: 60_000,
            deid: None,
            max_history_entries: 16,
            max_inflight_bytes: 64 * 1024 * 1024,
        },
        Some(Arc::clone(&store)),
        Some(Arc::clone(&webhooks)),
        Some(Arc::clone(&metrics)),
    )
    .unwrap();

    let phantom_files = tomo::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
    let ct_files: Vec<_> = phantom_files
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.starts_with("ct_"))
        })
        .take(2)
        .collect();
    assert_eq!(ct_files.len(), 2);

    let mut cfg = ServerConfig {
        dimse_ae_title: Some("TOMO_GW".to_string()),
        dimse_port: Some(11112),
        dimse_strict_ae: true,
        dimse_tls_enabled: true,
        dimse_mtls_enabled: true,
        dimse_allowed_calling_aes: vec!["CT_SCANNER_01".to_string()],
        ingest_mode: tomo::spool::IngestMode::Both,
        ..ServerConfig::default()
    };
    cfg.dimse_move_destinations
        .insert("PLAIN_PACS".to_string(), "10.0.0.10:104".to_string());
    cfg.dimse_move_destinations
        .insert("TLS_PACS".to_string(), "tls://10.0.0.11:2762".to_string());
    cfg.dimse_move_destinations.insert(
        "STOW_HTTP".to_string(),
        "stow://user:s3cr3t@10.0.0.20:8080/dicomweb/studies".to_string(),
    );
    cfg.dimse_move_destinations.insert(
        "STOW_HTTPS".to_string(),
        "stows://alice:hunter2@ai.example.org/dicomweb/studies".to_string(),
    );
    cfg.prefetch.enabled = true;
    cfg.prefetch.source_ae = Some("TLS_PACS".to_string());
    cfg.prefetch.policy.max_priors = 3;
    cfg.prefetch.policy.lookback_days = 365;

    let app = tomo::api::build_router_with_gateway_services(
        Arc::clone(&store),
        None,
        cfg,
        Arc::clone(&metrics),
        jobs,
        audit,
        webhooks,
        Some(Arc::clone(&spooler)),
    );

    // 1. Accept 2 CT slices into the spool without releasing association -> verify live inflight state
    for (idx, path) in ct_files.iter().enumerate() {
        let bytes = std::fs::read(path).unwrap();
        spooler
            .accept_sop(tomo::spool::SopEnvelope {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: format!("{}.{}", tomo::phantom::CT_SERIES_UID, idx + 1),
                transfer_syntax_uid: "1.2.840.10008.1.2.1".to_string(),
                study_instance_uid: Some(tomo::phantom::CT_STUDY_UID.to_string()),
                series_instance_uid: Some(tomo::phantom::CT_SERIES_UID.to_string()),
                calling_ae: Some("CT_SCANNER_01".to_string()),
                called_ae: Some("TOMO_GW".to_string()),
                association_id: Some(7),
                payload: tomo::spool::SpoolPayload::Part10Bytes(bytes::Bytes::from(bytes)),
            })
            .await
            .unwrap();
    }

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/gateway/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body_bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body_str = String::from_utf8(body_bytes.to_vec()).unwrap();
    assert!(
        !body_str.contains(tomo::phantom::CT_STUDY_UID),
        "raw StudyInstanceUID must never leak in /api/gateway/status"
    );
    assert!(
        !body_str.contains("s3cr3t") && !body_str.contains("hunter2"),
        "STOW-RS URL credentials must be stripped from /api/gateway/status"
    );
    let json: serde_json::Value = serde_json::from_str(&body_str).unwrap();
    assert_eq!(json["dimse_mtls_enabled"], true);
    assert_eq!(json["dimse_strict_ae"], true);
    assert_eq!(json["ingest_mode"], "both");
    assert_eq!(json["spool"]["enabled"], true);
    assert_eq!(json["spool"]["inflight_studies_count"], 1);
    assert!(json["spool"]["inflight_bytes"].as_u64().unwrap() > 0);
    assert_eq!(json["spool"]["inflight_studies"][0]["sop_count"], 2);
    assert_eq!(
        json["spool"]["inflight_studies"][0]["calling_aes"],
        serde_json::json!(["CT_SCANNER_01"])
    );

    let peers = json["peers"].as_array().unwrap();
    let find_peer = |ae: &str| peers.iter().find(|p| p["ae_title"] == ae).unwrap();
    assert_eq!(find_peer("PLAIN_PACS")["protocol"], "dimse");
    assert_eq!(find_peer("PLAIN_PACS")["supports_prefetch"], true);
    assert_eq!(find_peer("TLS_PACS")["protocol"], "dimse_tls");
    assert_eq!(find_peer("TLS_PACS")["tls_enabled"], true);
    assert_eq!(find_peer("STOW_HTTP")["protocol"], "stow_rs");
    assert_eq!(find_peer("STOW_HTTP")["supports_prefetch"], false);
    assert_eq!(
        find_peer("STOW_HTTP")["endpoint"],
        "http://10.0.0.20:8080/dicomweb/studies"
    );
    assert_eq!(find_peer("STOW_HTTPS")["protocol"], "stow_rs_tls");
    assert_eq!(
        find_peer("STOW_HTTPS")["endpoint"],
        "https://ai.example.org/dicomweb/studies"
    );

    // 2. Force-flush spooler -> verify inflight drops to 0 and recent_assemblies populates
    let flushed = spooler.flush_all().await.unwrap();
    assert_eq!(flushed.len(), 1);

    let res2 = app
        .oneshot(
            Request::builder()
                .uri("/api/gateway/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::OK);
    let json2: serde_json::Value =
        serde_json::from_slice(&res2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(json2["spool"]["inflight_studies_count"], 0);
    assert_eq!(json2["spool"]["assembled_history_entries"], 1);
    let recent = json2["spool"]["recent_assemblies"].as_array().unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0]["sop_count"], 2);
    assert_eq!(recent[0]["modalities"], serde_json::json!(["CT"]));
    assert_eq!(recent[0]["calling_aes"], serde_json::json!(["CT_SCANNER_01"]));

    spooler.shutdown().await.unwrap();
}


#[tokio::test]
async fn test_gateway_control_plane_peer_echo_stow_probe_and_spool_flush() {
    let tmp = TempDir::new().unwrap();
    let lance_dir = tmp.path().join("lance");
    let scp_lance_dir = tmp.path().join("scp-lance");
    let spool_dir = tmp.path().join("spool");
    let phantom_dir = tmp.path().join("phantoms");

    // 1. Local DIMSE SCP listener for live C-ECHO probe
    let scp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scp_addr = scp_listener.local_addr().unwrap();
    let (scp_tx, scp_rx) = tokio::sync::watch::channel(false);
    let scp_store = Arc::new(DicomLanceStore::new(&scp_lance_dir));
    let scp_cfg = DimseConfig {
        ae_title: "LOCAL_SCP".to_string(),
        strict_ae_title: true,
        ..DimseConfig::default()
    };
    let scp_handle = tokio::spawn(tomo::dimse::serve_dimse_scp_with_shutdown(
        scp_listener,
        scp_store,
        scp_cfg,
        Arc::new(AppMetrics::new()),
        scp_rx,
    ));

    // 2. Local STOW-RS mock server replying 204 No Content to OPTIONS
    let stow_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stow_addr = stow_listener.local_addr().unwrap();
    let stow_app = axum::Router::new().route(
        "/dicomweb/studies",
        axum::routing::options(|| async { StatusCode::NO_CONTENT }),
    );
    let (stow_tx, stow_rx) = tokio::sync::oneshot::channel::<()>();
    let stow_handle = tokio::spawn(async move {
        let _ = axum::serve(stow_listener, stow_app)
            .with_graceful_shutdown(async {
                let _ = stow_rx.await;
            })
            .await;
    });

    // 3. Unreachable local port (bind then drop immediately)
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    // 4. Primary store + spooler + RBAC tokens
    let store = Arc::new(DicomLanceStore::new(&lance_dir));
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(tomo::jobs::JobManager::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::new(
        Vec::new(),
        Arc::clone(&metrics),
    ));
    let spooler = tomo::spool::StudySpooler::open(
        tomo::spool::SpoolConfig {
            spool_dir,
            staging_uri: None,
            staging_storage_options: Default::default(),
            ingest_mode: tomo::spool::IngestMode::Both,
            grace_ms: 60_000,
            idle_debounce_ms: 60_000,
            max_study_wait_ms: 120_000,
            scan_interval_ms: 60_000,
            deid: None,
            max_history_entries: 16,
            max_inflight_bytes: 64 * 1024 * 1024,
        },
        Some(Arc::clone(&store)),
        Some(Arc::clone(&webhooks)),
        Some(Arc::clone(&metrics)),
    )
    .unwrap();

    let phantom_files = tomo::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
    let ct_file = phantom_files
        .into_iter()
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.starts_with("ct_"))
        })
        .unwrap();
    let ct_bytes = std::fs::read(&ct_file).unwrap();
    spooler
        .accept_sop(tomo::spool::SopEnvelope {
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
            sop_instance_uid: format!("{}.1", tomo::phantom::CT_SERIES_UID),
            transfer_syntax_uid: "1.2.840.10008.1.2.1".to_string(),
            study_instance_uid: Some(tomo::phantom::CT_STUDY_UID.to_string()),
            series_instance_uid: Some(tomo::phantom::CT_SERIES_UID.to_string()),
            calling_ae: Some("CT_SCANNER_01".to_string()),
            called_ae: Some("TOMO_GW".to_string()),
            association_id: Some(9),
            payload: tomo::spool::SpoolPayload::Part10Bytes(bytes::Bytes::from(ct_bytes)),
        })
        .await
        .unwrap();

    let mut cfg = ServerConfig {
        read_tokens: vec!["tok-read".to_string()],
        annotate_tokens: vec!["tok-annotate".to_string()],
        admin_tokens: vec!["tok-admin".to_string()],
        dimse_ae_title: Some("TOMO_GW".to_string()),
        dimse_port: Some(11112),
        ingest_mode: tomo::spool::IngestMode::Both,
        ..ServerConfig::default()
    };
    cfg.dimse_move_destinations
        .insert("LOCAL_SCP".to_string(), scp_addr.to_string());
    cfg.dimse_move_destinations.insert(
        "LOCAL_STOW".to_string(),
        format!("stow://user:secret@{stow_addr}/dicomweb/studies"),
    );
    cfg.dimse_move_destinations
        .insert("DEAD_PACS".to_string(), dead_addr.to_string());

    let app = tomo::api::build_router_with_gateway_services(
        Arc::clone(&store),
        None,
        cfg,
        Arc::clone(&metrics),
        jobs,
        audit,
        webhooks,
        Some(Arc::clone(&spooler)),
    );

    // RBAC: Read and Annotate must get 403 Forbidden on both control-plane endpoints
    for tok in ["tok-read", "tok-annotate"] {
        let r1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/gateway/peers/LOCAL_SCP/test")
                    .header("Authorization", format!("Bearer {tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::FORBIDDEN);

        let r2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/gateway/spool/flush")
                    .header("Authorization", format!("Bearer {tok}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::FORBIDDEN);
    }

    // Admin: live DIMSE C-ECHO probe succeeds
    let echo_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers/LOCAL_SCP/test")
                .header("Authorization", "Bearer tok-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(echo_res.status(), StatusCode::OK);
    let echo_json: serde_json::Value =
        serde_json::from_slice(&echo_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(echo_json["ok"], true);
    assert_eq!(echo_json["protocol"], "dimse");
    assert_eq!(echo_json["dimse_status"], 0);

    // Admin: STOW-RS OPTIONS probe succeeds and strips credentials
    let stow_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers/LOCAL_STOW/test")
                .header("Authorization", "Bearer tok-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stow_res.status(), StatusCode::OK);
    let stow_body =
        String::from_utf8(stow_res.into_body().collect().await.unwrap().to_bytes().to_vec())
            .unwrap();
    assert!(
        !stow_body.contains("secret") && !stow_body.contains("user:"),
        "STOW-RS probe response must not leak URL credentials: {stow_body}"
    );
    let stow_json: serde_json::Value = serde_json::from_str(&stow_body).unwrap();
    assert_eq!(stow_json["ok"], true);
    assert_eq!(stow_json["protocol"], "stow_rs");
    assert_eq!(stow_json["http_status"], 204);

    // Admin: unreachable DIMSE peer returns ok: false with detail
    let dead_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers/DEAD_PACS/test")
                .header("Authorization", "Bearer tok-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dead_res.status(), StatusCode::OK);
    let dead_json: serde_json::Value =
        serde_json::from_slice(&dead_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(dead_json["ok"], false);
    assert!(!dead_json["detail"].as_str().unwrap_or("").is_empty());

    // Admin: unknown peer returns 404
    let unknown_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers/UNKNOWN/test")
                .header("Authorization", "Bearer tok-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown_res.status(), StatusCode::NOT_FOUND);

    // Read status to grab zero-PHI study hash, then flush by hash
    let status_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/gateway/status")
                .header("Authorization", "Bearer tok-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status_res.status(), StatusCode::OK);
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let study_hash = status_json["spool"]["inflight_studies"][0]["study_uid_sha256"]
        .as_str()
        .unwrap()
        .to_string();

    let flush_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/spool/flush")
                .header("Authorization", "Bearer tok-admin")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "study_uid_hash": study_hash }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(flush_res.status(), StatusCode::OK);
    let flush_body =
        String::from_utf8(flush_res.into_body().collect().await.unwrap().to_bytes().to_vec())
            .unwrap();
    assert!(
        !flush_body.contains(tomo::phantom::CT_STUDY_UID),
        "raw StudyInstanceUID must never leak in spool flush response"
    );
    let flush_json: serde_json::Value = serde_json::from_str(&flush_body).unwrap();
    assert_eq!(flush_json["flushed_studies"], 1);
    assert_eq!(flush_json["total_sops"], 1);

    let after_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/gateway/status")
                .header("Authorization", "Bearer tok-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let after_json: serde_json::Value =
        serde_json::from_slice(&after_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(after_json["spool"]["inflight_studies_count"], 0);
    assert_eq!(after_json["spool"]["recent_assemblies"].as_array().unwrap().len(), 1);

    // Metrics check
    let metrics_res = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header("Authorization", "Bearer tok-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(metrics_res.status(), StatusCode::OK);
    let metrics_text =
        String::from_utf8(metrics_res.into_body().collect().await.unwrap().to_bytes().to_vec())
            .unwrap();
    assert!(metrics_text.contains("tomo_gateway_peer_tests_total"));
    assert!(metrics_text.contains("tomo_spool_manual_flushes_total 1"));

    let _ = scp_tx.send(true);
    let _ = stow_tx.send(());
    let _ = scp_handle.await;
    let _ = stow_handle.await;
    spooler.shutdown().await.unwrap();
}


#[tokio::test]
async fn test_gateway_runtime_peer_registry_crud_persistence_and_routing() {
    let tmp = TempDir::new().unwrap();
    let lance_dir = tmp.path().join("lance");
    let scp_lance_dir = tmp.path().join("scp-lance");
    let peers_path = tmp.path().join("gateway_peers.json");

    // 1. Local DIMSE SCP for dynamic peer registration + live C-ECHO probe
    let scp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scp_addr = scp_listener.local_addr().unwrap();
    let (scp_tx, scp_rx) = tokio::sync::watch::channel(false);
    let scp_handle = tokio::spawn(tomo::dimse::serve_dimse_scp_with_shutdown(
        scp_listener,
        Arc::new(DicomLanceStore::new(&scp_lance_dir)),
        DimseConfig {
            ae_title: "DYN_SCP".to_string(),
            strict_ae_title: true,
            ..DimseConfig::default()
        },
        Arc::new(AppMetrics::new()),
        scp_rx,
    ));

    // 2. Local STOW-RS mock replying 204 No Content to OPTIONS
    let stow_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stow_addr = stow_listener.local_addr().unwrap();
    let stow_app = axum::Router::new().route(
        "/dicomweb/studies",
        axum::routing::options(|| async { StatusCode::NO_CONTENT }),
    );
    let (stow_tx, stow_rx) = tokio::sync::oneshot::channel::<()>();
    let stow_handle = tokio::spawn(async move {
        let _ = axum::serve(stow_listener, stow_app)
            .with_graceful_shutdown(async {
                let _ = stow_rx.await;
            })
            .await;
    });

    let mut static_peers = std::collections::BTreeMap::new();
    static_peers.insert("STATIC_PACS".to_string(), "10.0.0.99:104".to_string());
    let peer_registry = Arc::new(
        tomo::peers::GatewayPeerRegistry::new(
            static_peers.clone(),
            Some(peers_path.clone()),
        )
        .unwrap(),
    );

    let cfg = ServerConfig {
        read_tokens: vec!["tok-read".to_string()],
        annotate_tokens: vec!["tok-annotate".to_string()],
        admin_tokens: vec!["tok-admin".to_string()],
        dimse_ae_title: Some("TOMO_GW".to_string()),
        dimse_port: Some(11112),
        dimse_move_destinations: static_peers.clone(),
        peer_registry: Some(Arc::clone(&peer_registry)),
        ..ServerConfig::default()
    };

    let store = Arc::new(DicomLanceStore::new(&lance_dir));
    let metrics = Arc::new(AppMetrics::new());
    let app = tomo::api::build_router_with_gateway_services(
        store,
        None,
        cfg,
        metrics,
        Arc::new(tomo::jobs::JobManager::new()),
        Arc::new(tomo::audit::AuditSink::noop()),
        Arc::new(tomo::webhooks::WebhookDispatcher::new(
            Vec::new(),
            Arc::new(AppMetrics::new()),
        )),
        None,
    );

    // RBAC: Read and Annotate get 403 on POST/DELETE
    for tok in ["tok-read", "tok-annotate"] {
        let r_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/gateway/peers")
                    .header("Authorization", format!("Bearer {tok}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "ae_title": "DYN_SCP",
                            "endpoint": scp_addr.to_string()
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_post.status(), StatusCode::FORBIDDEN);

        let r_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/gateway/peers/DYN_SCP")
                    .header("Authorization", format!("Bearer {tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_del.status(), StatusCode::FORBIDDEN);
    }

    // Admin registers DYN_SCP and DYN_STOW (credentials must be redacted)
    let reg_scp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers")
                .header("Authorization", "Bearer tok-admin")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "ae_title": "DYN_SCP",
                        "endpoint": scp_addr.to_string()
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reg_scp.status(), StatusCode::CREATED);
    let reg_scp_json: serde_json::Value =
        serde_json::from_slice(&reg_scp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(reg_scp_json["ae_title"], "DYN_SCP");
    assert_eq!(reg_scp_json["source"], "runtime");
    assert_eq!(reg_scp_json["removable"], true);

    let reg_stow = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers")
                .header("Authorization", "Bearer tok-admin")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "ae_title": "DYN_STOW",
                        "endpoint": format!("stow://user:secret@{stow_addr}/dicomweb/studies")
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reg_stow.status(), StatusCode::CREATED);
    let reg_stow_body =
        String::from_utf8(reg_stow.into_body().collect().await.unwrap().to_bytes().to_vec())
            .unwrap();
    assert!(!reg_stow_body.contains("secret") && !reg_stow_body.contains("user:"));

    // /api/stats and /api/gateway/status include dynamic peers
    let stats_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .header("Authorization", "Bearer tok-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let stats_json: serde_json::Value =
        serde_json::from_slice(&stats_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        stats_json["dimse_move_destinations"],
        serde_json::json!(["DYN_SCP", "DYN_STOW", "STATIC_PACS"])
    );

    let status_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/gateway/status")
                .header("Authorization", "Bearer tok-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(status_json["peers"].as_array().unwrap().len(), 3);

    // Live probes succeed against newly registered peers
    let echo_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers/DYN_SCP/test")
                .header("Authorization", "Bearer tok-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let echo_json: serde_json::Value =
        serde_json::from_slice(&echo_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(echo_json["ok"], true);
    assert_eq!(echo_json["dimse_status"], 0);

    let stow_probe = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers/DYN_STOW/test")
                .header("Authorization", "Bearer tok-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let stow_probe_body = String::from_utf8(
        stow_probe
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(!stow_probe_body.contains("secret"));
    let stow_probe_json: serde_json::Value = serde_json::from_str(&stow_probe_body).unwrap();
    assert_eq!(stow_probe_json["ok"], true);
    assert_eq!(stow_probe_json["http_status"], 204);

    // Static peer cannot be overwritten or deleted (409 Conflict)
    let conflict_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers")
                .header("Authorization", "Bearer tok-admin")
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "ae_title": "STATIC_PACS",
                        "endpoint": "10.0.0.1:104"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conflict_post.status(), StatusCode::CONFLICT);

    let conflict_del = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/gateway/peers/STATIC_PACS")
                .header("Authorization", "Bearer tok-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conflict_del.status(), StatusCode::CONFLICT);

    // Fresh registry reloads persisted runtime peers from disk
    let reloaded =
        tomo::peers::GatewayPeerRegistry::new(static_peers.clone(), Some(peers_path.clone()))
            .unwrap();
    assert!(reloaded.get("DYN_SCP").is_some());
    assert!(reloaded.get("DYN_STOW").is_some());

    // Delete removes runtime peer from memory and disk
    let del_res = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/gateway/peers/DYN_SCP")
                .header("Authorization", "Bearer tok-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_res.status(), StatusCode::OK);
    let reloaded_after =
        tomo::peers::GatewayPeerRegistry::new(static_peers, Some(peers_path)).unwrap();
    assert!(reloaded_after.get("DYN_SCP").is_none());
    assert!(reloaded_after.get("DYN_STOW").is_some());

    let _ = scp_tx.send(true);
    let _ = stow_tx.send(());
    let _ = scp_handle.await;
    let _ = stow_handle.await;
}


#[tokio::test]
async fn staging_mode_route_by_study_uid_sha256_routes_to_stow() {
    use axum::routing::post;
    use axum::Json;
    use axum::Router;
    use tokio::net::TcpListener;

    let tmp = TempDir::new().unwrap();
    let lake_dir = tmp.path().join("lake");
    let spool_dir = tmp.path().join("spool");
    let phantom_dir = tmp.path().join("phantoms");

    let store = Arc::new(DicomLanceStore::new(&lake_dir));
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(tomo::jobs::JobManager::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::new(
        Vec::new(),
        Arc::clone(&metrics),
    ));

    let stow_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stow_hits_srv = Arc::clone(&stow_hits);
    let stow_app = Router::new().route(
        "/studies",
        post(move |_body: axum::body::Bytes| {
            let hits = Arc::clone(&stow_hits_srv);
            async move {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (StatusCode::OK, Json(serde_json::json!({})))
            }
        }),
    );
    let stow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stow_addr = stow_listener.local_addr().unwrap();
    let stow_task = tokio::spawn(async move {
        let _ = axum::serve(stow_listener, stow_app).await;
    });

    let spooler = tomo::spool::StudySpooler::open(
        tomo::spool::SpoolConfig {
            spool_dir,
            staging_uri: Some("storage://example-bucket/staging".to_string()),
            staging_storage_options: Default::default(),
            ingest_mode: tomo::spool::IngestMode::Staging,
            grace_ms: 60_000,
            idle_debounce_ms: 60_000,
            max_study_wait_ms: 120_000,
            scan_interval_ms: 60_000,
            deid: None,
            max_history_entries: 16,
            max_inflight_bytes: 64 * 1024 * 1024,
        },
        None,
        Some(Arc::clone(&webhooks)),
        Some(Arc::clone(&metrics)),
    )
    .unwrap();

    let phantom_files = tomo::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
    let ct_file = phantom_files
        .into_iter()
        .find(|p| p.to_string_lossy().contains("ct") && p.extension().is_some_and(|e| e == "dcm"))
        .expect("phantom ct dcm");
    let raw_ct = bytes::Bytes::from(std::fs::read(&ct_file).unwrap());
    let obj = dicom_object::open_file(&ct_file).unwrap();
    let study_uid = obj
        .element(dicom_dictionary_std::tags::STUDY_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .trim()
        .to_string();
    let sop_uid = obj
        .element(dicom_dictionary_std::tags::SOP_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .trim()
        .to_string();
    let sop_class = obj
        .element(dicom_dictionary_std::tags::SOP_CLASS_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .trim()
        .to_string();
    let study_hash = tomo::spool::sha256_hex(&study_uid);

    spooler
        .accept_sop(tomo::spool::SopEnvelope {
            sop_class_uid: sop_class,
            sop_instance_uid: sop_uid,
            transfer_syntax_uid: "1.2.840.10008.1.2.1".to_string(),
            study_instance_uid: None,
            series_instance_uid: None,
            calling_ae: Some("CT_ED".to_string()),
            called_ae: Some("TOMO_GW".to_string()),
            association_id: Some(1),
            payload: tomo::spool::SpoolPayload::Part10Bytes(raw_ct),
        })
        .await
        .unwrap();
    let assembled = spooler.flush_all().await.unwrap();
    assert_eq!(assembled.len(), 1);
    assert!(assembled[0]
        .manifest_claim_uri
        .starts_with("storage://example-bucket/staging/manifests/"));
    assert_eq!(assembled[0].series.len(), 1);

    // Mount Axum router with empty Lance store and staging spooler.
    let cfg = ServerConfig {
        ingest_mode: tomo::spool::IngestMode::Staging,
        ..ServerConfig::default()
    };
    let app = tomo::api::build_router_with_gateway_services(
        store,
        None,
        cfg,
        metrics,
        jobs,
        audit,
        webhooks,
        Some(Arc::clone(&spooler)),
    );

    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/studies/{study_hash}/route"))
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "destination_ae": "PARTNER_STOW",
                "destination_url": format!("http://{stow_addr}/studies"),
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "route by hash failed: {}",
        String::from_utf8_lossy(&body)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["instances_sent"], 1);
    assert_eq!(parsed["study_instance_uid"], study_uid);
    assert_eq!(stow_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    stow_task.abort();
    spooler.shutdown().await.unwrap();
}


#[tokio::test]
async fn hot_reload_calling_ae_allowlist_updates_live_dimse_scp() {
    use std::collections::BTreeSet;
    use tokio::net::TcpListener;

    let tmp = TempDir::new().unwrap();
    let lake_dir = tmp.path().join("lake");
    let persist_path = tmp.path().join("calling_aes.json");

    let store = Arc::new(DicomLanceStore::new(&lake_dir));
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(tomo::jobs::JobManager::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::new(
        Vec::new(),
        Arc::clone(&metrics),
    ));

    let calling_aes = Arc::new(
        tomo::peers::CallingAeRegistry::new(BTreeSet::new(), Some(persist_path)).unwrap(),
    );
    calling_aes
        .replace_runtime(&["ALLOWED_CT".to_string()])
        .unwrap();

    let mut additional_called = BTreeSet::new();
    additional_called.insert("TOMO_ALT".to_string());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dimse_addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let dimse_cfg = DimseConfig {
        ae_title: "TOMO_GW".to_string(),
        additional_called_aes: additional_called,
        strict_ae_title: true,
        calling_ae_registry: Some(Arc::clone(&calling_aes)),
        ..DimseConfig::default()
    };
    let scp_task = tokio::spawn(tomo::dimse::serve_dimse_scp_with_audit_and_shutdown(
        listener,
        Arc::clone(&store),
        dimse_cfg,
        Arc::clone(&metrics),
        Arc::clone(&audit),
        shutdown_rx,
    ));

    // Primary and secondary Called AEs accept ALLOWED_CT; unknown Called AE is rejected.
    let ok_primary = tomo::dimse::send_c_echo(dimse_addr, "ALLOWED_CT", "TOMO_GW")
        .await
        .unwrap();
    assert_eq!(ok_primary, tomo::dimse::DIMSE_STATUS_SUCCESS);

    let ok_secondary = tomo::dimse::send_c_echo(dimse_addr, "ALLOWED_CT", "TOMO_ALT")
        .await
        .unwrap();
    assert_eq!(ok_secondary, tomo::dimse::DIMSE_STATUS_SUCCESS);

    assert!(
        tomo::dimse::send_c_echo(dimse_addr, "ALLOWED_CT", "WRONG_AE")
            .await
            .is_err()
    );

    // NEW_CT is initially rejected by the allowlist.
    assert!(
        tomo::dimse::send_c_echo(dimse_addr, "NEW_CT", "TOMO_GW")
            .await
            .is_err()
    );

    let cfg = ServerConfig {
        dimse_ae_title: Some("TOMO_GW".to_string()),
        dimse_port: Some(dimse_addr.port()),
        dimse_strict_ae: true,
        calling_ae_registry: Some(Arc::clone(&calling_aes)),
        ..ServerConfig::default()
    };
    let app = tomo::api::build_router_with_gateway_services(
        store, None, cfg, metrics, jobs, audit, webhooks, None,
    );

    // Hot-reload allowlist over HTTP.
    let put_req = Request::builder()
        .method("PUT")
        .uri("/api/gateway/calling-aes")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "calling_aes": ["ALLOWED_CT", "NEW_CT"],
            })
            .to_string(),
        ))
        .unwrap();
    let put_resp = app.clone().oneshot(put_req).await.unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);
    let put_body = put_resp.into_body().collect().await.unwrap().to_bytes();
    let put_json: serde_json::Value = serde_json::from_slice(&put_body).unwrap();
    assert_eq!(put_json["enforced"], true);
    assert_eq!(
        put_json["allowed_calling_aes"],
        serde_json::json!(["ALLOWED_CT", "NEW_CT"])
    );

    // Live DIMSE SCP immediately accepts NEW_CT without restart.
    let ok_new = tomo::dimse::send_c_echo(dimse_addr, "NEW_CT", "TOMO_GW")
        .await
        .unwrap();
    assert_eq!(ok_new, tomo::dimse::DIMSE_STATUS_SUCCESS);

    // Gateway status reports the updated allowlist.
    let status_req = Request::builder()
        .method("GET")
        .uri("/api/gateway/status")
        .body(Body::empty())
        .unwrap();
    let status_resp = app.oneshot(status_req).await.unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_body = status_resp.into_body().collect().await.unwrap().to_bytes();
    let status_json: serde_json::Value = serde_json::from_slice(&status_body).unwrap();
    assert_eq!(
        status_json["dimse_allowed_calling_aes"],
        serde_json::json!(["ALLOWED_CT", "NEW_CT"])
    );

    let _ = shutdown_tx.send(true);
    let _ = scp_task.await;
}


#[tokio::test]
async fn outbound_queue_dead_letters_and_recovers_on_manual_retry() {
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    let tmp = TempDir::new().unwrap();
    let lake_dir = tmp.path().join("lake");
    let spool_dir = tmp.path().join("spool");
    let queue_dir = tmp.path().join("outbound");
    let phantom_dir = tmp.path().join("phantoms");

    let store = Arc::new(DicomLanceStore::new(&lake_dir));
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(tomo::jobs::JobManager::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::new(
        Vec::new(),
        Arc::clone(&metrics),
    ));

    let healthy = Arc::new(AtomicBool::new(false));
    let hits = Arc::new(AtomicUsize::new(0));
    let healthy_srv = Arc::clone(&healthy);
    let hits_srv = Arc::clone(&hits);
    let stow_app = Router::new().route(
        "/studies",
        post(move |_body: axum::body::Bytes| {
            let ok = Arc::clone(&healthy_srv);
            let h = Arc::clone(&hits_srv);
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                if ok.load(Ordering::SeqCst) {
                    (StatusCode::OK, Json(serde_json::json!({})))
                } else {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({"error": "upstream unavailable"})),
                    )
                }
            }
        }),
    );
    let stow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stow_addr = stow_listener.local_addr().unwrap();
    let stow_task = tokio::spawn(async move {
        let _ = axum::serve(stow_listener, stow_app).await;
    });

    let spooler = tomo::spool::StudySpooler::open(
        tomo::spool::SpoolConfig {
            spool_dir,
            staging_uri: Some("storage://example-bucket/staging".to_string()),
            staging_storage_options: Default::default(),
            ingest_mode: tomo::spool::IngestMode::Staging,
            grace_ms: 60_000,
            idle_debounce_ms: 60_000,
            max_study_wait_ms: 120_000,
            scan_interval_ms: 60_000,
            deid: None,
            max_history_entries: 16,
            max_inflight_bytes: 64 * 1024 * 1024,
        },
        None,
        Some(Arc::clone(&webhooks)),
        Some(Arc::clone(&metrics)),
    )
    .unwrap();

    let phantom_files = tomo::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
    let ct_file = phantom_files
        .into_iter()
        .find(|p| p.to_string_lossy().contains("ct") && p.extension().is_some_and(|e| e == "dcm"))
        .expect("phantom ct dcm");
    let raw_ct = bytes::Bytes::from(std::fs::read(&ct_file).unwrap());
    let obj = dicom_object::open_file(&ct_file).unwrap();
    let study_uid = obj
        .element(dicom_dictionary_std::tags::STUDY_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .trim()
        .to_string();
    let sop_uid = obj
        .element(dicom_dictionary_std::tags::SOP_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .trim()
        .to_string();
    let sop_class = obj
        .element(dicom_dictionary_std::tags::SOP_CLASS_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .trim()
        .to_string();
    let study_hash = tomo::spool::sha256_hex(&study_uid);

    spooler
        .accept_sop(tomo::spool::SopEnvelope {
            sop_class_uid: sop_class,
            sop_instance_uid: sop_uid,
            transfer_syntax_uid: "1.2.840.10008.1.2.1".to_string(),
            study_instance_uid: None,
            series_instance_uid: None,
            calling_ae: Some("CT_01".to_string()),
            called_ae: Some("TOMO_GW".to_string()),
            association_id: Some(1),
            payload: tomo::spool::SpoolPayload::Part10Bytes(raw_ct),
        })
        .await
        .unwrap();
    assert_eq!(spooler.flush_all().await.unwrap().len(), 1);

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let queue = tomo::outbound_queue::OutboundQueue::open(
        tomo::outbound_queue::OutboundQueueConfig {
            queue_dir,
            max_attempts: 2,
            base_backoff_ms: 10,
            max_backoff_ms: 20,
            scan_interval_ms: 30,
            max_history_entries: 16,
        },
        "TOMO_GW".to_string(),
        None,
        Some(Arc::clone(&metrics)),
        shutdown_rx,
    )
    .unwrap();

    let cfg = ServerConfig {
        ingest_mode: tomo::spool::IngestMode::Staging,
        dimse_ae_title: Some("TOMO_GW".to_string()),
        outbound_queue: Some(Arc::clone(&queue)),
        ..ServerConfig::default()
    };
    let app = tomo::api::build_router_with_gateway_services(
        store,
        None,
        cfg,
        metrics,
        jobs,
        audit,
        webhooks,
        Some(Arc::clone(&spooler)),
    );

    let enqueue_body = serde_json::json!({
        "study_uid": study_hash,
        "destination_ae": "PARTNER_STOW",
        "destination_url": format!("http://{stow_addr}/studies"),
        "idempotency_key": "wb-1",
    })
    .to_string();
    let enq_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/outbound")
                .header("content-type", "application/json")
                .body(Body::from(enqueue_body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(enq_resp.status(), StatusCode::ACCEPTED);
    let enq_json: serde_json::Value = serde_json::from_slice(
        &enq_resp.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    assert_eq!(enq_json["deduplicated"], false);
    let job_id = enq_json["job"]["job_id"].as_str().unwrap().to_string();

    // Duplicate idempotency key returns 200 OK with deduplicated=true.
    let dup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/outbound")
                .header("content-type", "application/json")
                .body(Body::from(enqueue_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_resp.status(), StatusCode::OK);
    let dup_json: serde_json::Value = serde_json::from_slice(
        &dup_resp.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    assert_eq!(dup_json["deduplicated"], true);
    assert_eq!(dup_json["job"]["job_id"], job_id);

    // Wait for background worker to exhaust max_attempts=2 and dead-letter.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let snap = queue.status_snapshot().await;
        if snap.dead_letter == 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for dead_letter, status={snap:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // Flip upstream healthy and manually retry via HTTP.
    healthy.store(true, Ordering::SeqCst);
    let retry_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/gateway/outbound/{job_id}/retry"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(retry_resp.status(), StatusCode::OK);
    let retry_json: serde_json::Value = serde_json::from_slice(
        &retry_resp.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    assert_eq!(retry_json["state"], "pending");

    let deliver_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let status_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/gateway/outbound/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_json: serde_json::Value = serde_json::from_slice(
            &status_resp.into_body().collect().await.unwrap().to_bytes(),
        )
        .unwrap();
        if status_json["delivered"].as_u64() == Some(1) {
            break;
        }
        assert!(
            std::time::Instant::now() < deliver_deadline,
            "timed out waiting for delivered, status={status_json}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(hits.load(Ordering::SeqCst) >= 3);

    let metrics_resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let metrics_text = String::from_utf8(
        metrics_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(metrics_text.contains("tomo_outbound_retry_queue_depth 0"));
    assert!(metrics_text.contains("tomo_outbound_deliveries_total{outcome=\"delivered\"} 1"));

    let _ = shutdown_tx.send(true);
    stow_task.abort();
    spooler.shutdown().await.unwrap();
}


#[tokio::test]
async fn peer_egress_policy_coerces_tags_and_transcodes_on_route_and_outbound() {
    use axum::routing::post;
    use axum::{Json, Router};
    use dicom_core::header::Header;
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_object::FileMetaTableBuilder;
    use dicom_pixeldata::PixelDecoder;
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    let tmp = TempDir::new().unwrap();
    let lake_dir = tmp.path().join("lake");
    let spool_dir = tmp.path().join("spool");
    let phantom_dir = tmp.path().join("phantoms");

    let store = Arc::new(DicomLanceStore::new(&lake_dir));
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(tomo::jobs::JobManager::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::new(
        Vec::new(),
        Arc::clone(&metrics),
    ));

    let captured_dcm: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured_dcm);
    let stow_app = Router::new().route(
        "/studies",
        post(move |body: axum::body::Bytes| {
            let cap = Arc::clone(&captured_srv);
            async move {
                // Extract the PS3.10 payload starting 128 bytes before "DICM" and ending
                // before the closing "\r\n--tomo-stow-boundary-" multipart delimiter.
                let bytes = body.to_vec();
                if let Some(pos) = bytes.windows(4).position(|w| w == b"DICM") {
                    let start = pos.saturating_sub(128);
                    let tail = &bytes[start..];
                    let marker = b"\r\n--tomo-stow-boundary-";
                    let end = tail
                        .windows(marker.len())
                        .position(|w| w == marker)
                        .unwrap_or(tail.len());
                    cap.lock().unwrap().push(tail[..end].to_vec());
                }
                (StatusCode::OK, Json(serde_json::json!({})))
            }
        }),
    );
    let stow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stow_addr = stow_listener.local_addr().unwrap();
    let stow_task = tokio::spawn(async move {
        let _ = axum::serve(stow_listener, stow_app).await;
    });

    let spooler = tomo::spool::StudySpooler::open(
        tomo::spool::SpoolConfig {
            spool_dir,
            staging_uri: Some("storage://example-bucket/staging".to_string()),
            staging_storage_options: Default::default(),
            ingest_mode: tomo::spool::IngestMode::Staging,
            grace_ms: 60_000,
            idle_debounce_ms: 60_000,
            max_study_wait_ms: 120_000,
            scan_interval_ms: 60_000,
            deid: None,
            max_history_entries: 16,
            max_inflight_bytes: 64 * 1024 * 1024,
        },
        None,
        Some(Arc::clone(&webhooks)),
        Some(Arc::clone(&metrics)),
    )
    .unwrap();

    // Load a phantom CT and inject StationName + a private tag, keeping Explicit VR LE.
    let phantom_files = tomo::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
    let ct_file = phantom_files
        .into_iter()
        .find(|p| p.to_string_lossy().contains("ct") && p.extension().is_some_and(|e| e == "dcm"))
        .expect("phantom ct dcm");
    let mut obj = dicom_object::open_file(&ct_file).unwrap().into_inner();
    let study_uid = obj
        .element(dicom_dictionary_std::tags::STUDY_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .trim()
        .to_string();
    let sop_uid = obj
        .element(dicom_dictionary_std::tags::SOP_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .trim()
        .to_string();
    let sop_class = obj
        .element(dicom_dictionary_std::tags::SOP_CLASS_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .trim()
        .to_string();
    obj.put_element(DataElement::new(
        dicom_dictionary_std::tags::STATION_NAME,
        VR::SH,
        PrimitiveValue::from("CT_01"),
    ));
    obj.put_element(DataElement::new(
        Tag(0x0011, 0x0010),
        VR::LO,
        PrimitiveValue::from("EXAMPLE_PRIVATE"),
    ));
    obj.put_element(DataElement::new(
        Tag(0x0011, 0x1001),
        VR::LO,
        PrimitiveValue::from("SECRET_VALUE"),
    ));
    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax("1.2.840.10008.1.2.1")
                .media_storage_sop_class_uid(&sop_class)
                .media_storage_sop_instance_uid(&sop_uid)
                .implementation_class_uid(tomo::dimse::IMPL_CLASS_UID)
                .implementation_version_name(tomo::dimse::IMPL_VERSION_NAME),
        )
        .unwrap();
    let mut raw_ct = Vec::new();
    file_obj.write_all(&mut raw_ct).unwrap();
    let study_hash = tomo::spool::sha256_hex(&study_uid);

    spooler
        .accept_sop(tomo::spool::SopEnvelope {
            sop_class_uid: sop_class,
            sop_instance_uid: sop_uid,
            transfer_syntax_uid: "1.2.840.10008.1.2.1".to_string(),
            study_instance_uid: None,
            series_instance_uid: None,
            calling_ae: Some("CT_01".to_string()),
            called_ae: Some("TOMO_GW".to_string()),
            association_id: Some(1),
            payload: tomo::spool::SpoolPayload::Part10Bytes(bytes::Bytes::from(raw_ct)),
        })
        .await
        .unwrap();
    assert_eq!(spooler.flush_all().await.unwrap().len(), 1);

    let cfg = ServerConfig {
        ingest_mode: tomo::spool::IngestMode::Staging,
        dimse_ae_title: Some("TOMO_GW".to_string()),
        ..ServerConfig::default()
    };
    let app = tomo::api::build_router_with_gateway_services(
        store,
        None,
        cfg,
        metrics,
        jobs,
        audit,
        webhooks,
        Some(Arc::clone(&spooler)),
    );

    // Register STOW_DEST peer and configure egress policy.
    let reg_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "ae_title": "STOW_DEST",
                        "endpoint": format!("http://{stow_addr}/studies"),
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reg_resp.status(), StatusCode::CREATED);

    let put_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/gateway/peers/STOW_DEST/policy")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "target_transfer_syntax": "1.2.840.10008.1.2",
                        "tag_overrides": { "00080080": "COERCED HOSPITAL" },
                        "strip_tags": ["00081010"],
                        "strip_private_tags": true,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);

    let get_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/gateway/peers/STOW_DEST/policy")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);
    let get_json: serde_json::Value =
        serde_json::from_slice(&get_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(get_json["configured"], true);

    let status_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/gateway/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let peer_entry = status_json["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["ae_title"] == "STOW_DEST")
        .expect("STOW_DEST in status");
    assert_eq!(peer_entry["has_egress_policy"], true);

    // Route study through STOW_DEST and verify egress coercion + transcoding.
    let route_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/studies/{study_hash}/route"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "destination_ae": "STOW_DEST" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(route_resp.status(), StatusCode::OK);

    {
        let captured = captured_dcm.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let parsed = dicom_object::from_reader(std::io::Cursor::new(&captured[0])).unwrap();
        assert_eq!(parsed.meta().transfer_syntax().trim(), "1.2.840.10008.1.2");
        assert_eq!(
            parsed
                .element(dicom_dictionary_std::tags::INSTITUTION_NAME)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "COERCED HOSPITAL"
        );
        assert!(parsed
            .element_opt(dicom_dictionary_std::tags::STATION_NAME)
            .unwrap()
            .is_none());
        assert!(parsed.iter().all(|e| e.tag().0 % 2 == 0));
        assert!(parsed.decode_pixel_data().is_ok());
    }

    // Delete policy and confirm cleanup.
    let del_resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/gateway/peers/STOW_DEST/policy")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    stow_task.abort();
    spooler.shutdown().await.unwrap();
}


#[tokio::test]
async fn gateway_mwl_query_validates_peer_and_rejects_stow_targets() {
    let tmp = TempDir::new().unwrap();
    let lake_dir = tmp.path().join("lake");

    let store = Arc::new(DicomLanceStore::new(&lake_dir));
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(tomo::jobs::JobManager::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::new(
        Vec::new(),
        Arc::clone(&metrics),
    ));

    let cfg = ServerConfig {
        dimse_ae_title: Some("TOMO_GW".to_string()),
        ..ServerConfig::default()
    };
    let app = tomo::api::build_router_with_gateway_services(
        store, None, cfg, metrics, jobs, audit, webhooks, None,
    );

    // Unknown peer returns 400.
    let unknown_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/mwl/query")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "source_ae": "NO_SUCH_MWL" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown_resp.status(), StatusCode::BAD_REQUEST);

    // Register a STOW-RS peer and confirm MWL rejects it with 400.
    let reg_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "ae_title": "STOW_DEST",
                        "endpoint": "https://pacs.example.org/dicomweb/studies",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reg_resp.status(), StatusCode::CREATED);

    let stow_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/mwl/query")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "source_ae": "STOW_DEST" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stow_resp.status(), StatusCode::BAD_REQUEST);
}


#[tokio::test]
async fn gateway_polish_readyz_body_limits_and_ssrf_guardrails() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(tomo::jobs::JobManager::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::noop());

    // 1. /readyz works unauthenticated even when auth is enabled, metadata URLs always blocked.
    let cfg_permissive = ServerConfig {
        api_token: Some("admin-tok".to_string()),
        block_private_outbound: false,
        ..ServerConfig::default()
    };
    let app = tomo::api::build_router_with_metrics_jobs_audit_and_webhooks(
        Arc::clone(&store),
        None,
        cfg_permissive,
        Arc::clone(&metrics),
        Arc::clone(&jobs),
        Arc::clone(&audit),
        Arc::clone(&webhooks),
    );

    let ready_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ready_resp.status(), StatusCode::OK);
    let ready_body = axum::body::to_bytes(ready_resp.into_body(), 16 * 1024)
        .await
        .unwrap();
    let ready_json: serde_json::Value = serde_json::from_slice(&ready_body).unwrap();
    assert_eq!(ready_json["status"], "ready");
    assert_eq!(ready_json["store_ok"], true);
    assert_eq!(ready_json["spool_ok"], true);

    // Cloud metadata webhook URL is always rejected.
    let meta_hook = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/webhooks")
                .header("authorization", "Bearer admin-tok")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "url": "http://169.254.169.254/latest/meta-data",
                        "events": ["study.ingested"],
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(meta_hook.status(), StatusCode::BAD_REQUEST);

    // Cloud metadata STOW-RS peer is always rejected.
    let meta_peer = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers")
                .header("authorization", "Bearer admin-tok")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "ae_title": "IMDS_PEER",
                        "endpoint": "http://169.254.169.254/dicomweb/studies",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(meta_peer.status(), StatusCode::BAD_REQUEST);

    // Scoped 8 MiB body limit rejects oversized JSON control-plane request.
    let oversized_body = vec![b'a'; 9 * 1024 * 1024];
    let big_sql = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sql")
                .header("authorization", "Bearer admin-tok")
                .header("content-type", "application/json")
                .body(Body::from(oversized_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(big_sql.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 2. When block_private_outbound is enabled, loopback and RFC1918 targets are rejected.
    let cfg_hardened = ServerConfig {
        api_token: Some("admin-tok".to_string()),
        block_private_outbound: true,
        ..ServerConfig::default()
    };
    let hardened_app = tomo::api::build_router_with_metrics_jobs_audit_and_webhooks(
        store, None, cfg_hardened, metrics, jobs, audit, webhooks,
    );

    let local_hook = hardened_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/webhooks")
                .header("authorization", "Bearer admin-tok")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "url": "http://127.0.0.1:9999/hook",
                        "events": ["study.ingested"],
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(local_hook.status(), StatusCode::BAD_REQUEST);

    let private_peer = hardened_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers")
                .header("authorization", "Bearer admin-tok")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "ae_title": "PRIV_STOW",
                        "endpoint": "https://10.0.0.5/dicomweb/studies",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(private_peer.status(), StatusCode::BAD_REQUEST);
}


#[tokio::test]
async fn grpc_gateway_enforces_oidc_jwt_roles_and_tenant_claim() {
    use jsonwebtoken::{Algorithm as JwtAlg, EncodingKey, Header as JwtHeader};
    use tomo::grpc::pb::gateway_service_client::GatewayServiceClient;
    use tomo::grpc::pb::{GetStatusRequest, UpsertPeerRequest};
    use tonic::Code;

    let dir = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(tomo::jobs::JobManager::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::noop());

    let jwks_doc = serde_json::json!({
        "keys": [{
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "kid": "k1",
            "n": TEST_RSA_N_K1,
            "e": "AQAB"
        }]
    });
    let jwks: jsonwebtoken::jwk::JwkSet = serde_json::from_value(jwks_doc).unwrap();
    let oidc_cfg = OidcConfig {
        issuer: "https://idp.example.org".to_string(),
        audience: Some("tomo-api".to_string()),
        jwks_url: None,
        role_claim: "roles".to_string(),
        default_role: None,
        jwks_cache_ttl_secs: 300,
        tenant_claim: Some("tenant_slug".to_string()),
        expected_tenant: Some("east-clinic".to_string()),
    };
    let verifier = Arc::new(tomo::auth::OidcVerifier::with_static_jwks(
        oidc_cfg.clone(),
        jwks,
    ));

    let cfg = ServerConfig {
        oidc: Some(oidc_cfg),
        ..ServerConfig::default()
    };
    let mut state = tomo::api::build_app_state_with_gateway_services(
        store, cfg, metrics, jobs, audit, webhooks, None,
    );
    state.oidc_verifier = Some(verifier);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(async move {
        let _ = tomo::grpc::serve_gateway_grpc(addr, state, shutdown_rx).await;
    });

    let endpoint = format!("http://{addr}");
    let mut client = None;
    for _ in 0..40 {
        if let Ok(c) = GatewayServiceClient::connect(endpoint.clone()).await {
            client = Some(c);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let mut client = client.expect("connect to gRPC gateway server");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let rsa_key = EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_PEM_K1.as_bytes()).unwrap();
    let mut header = JwtHeader::new(JwtAlg::RS256);
    header.kid = Some("k1".to_string());

    let mint = |roles: Vec<&str>, tenant: Option<&str>| {
        let mut claims = serde_json::json!({
            "iss": "https://idp.example.org",
            "aud": "tomo-api",
            "sub": "grpc-user-1",
            "exp": now + 600,
            "roles": roles,
        });
        if let Some(t) = tenant {
            claims["tenant_slug"] = serde_json::Value::String(t.to_string());
        }
        jsonwebtoken::encode(&header, &claims, &rsa_key).unwrap()
    };

    fn bearer_req<T>(msg: T, token: &str) -> tonic::Request<T> {
        let mut req = tonic::Request::new(msg);
        req.metadata_mut().insert(
            "authorization",
            format!("Bearer {token}").parse().unwrap(),
        );
        req
    }

    // Valid reader JWT succeeds on GetStatus and is denied on admin UpsertPeer.
    let reader_jwt = mint(vec!["tomo:read"], Some("east-clinic"));
    let ok = client.get_status(bearer_req(GetStatusRequest {}, &reader_jwt)).await;
    assert!(ok.is_ok(), "expected reader JWT to succeed on GetStatus");

    let denied = client
        .upsert_peer(bearer_req(
            UpsertPeerRequest {
                ae_title: "PARTNER".to_string(),
                endpoint: "10.0.0.9:104".to_string(),
            },
            &reader_jwt,
        ))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);

    // Missing role -> PermissionDenied.
    let no_role_jwt = mint(vec![], Some("east-clinic"));
    let err = client
        .get_status(bearer_req(GetStatusRequest {}, &no_role_jwt))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);

    // Tenant mismatch -> PermissionDenied.
    let wrong_tenant_jwt = mint(vec!["tomo:read"], Some("west-clinic"));
    let err = client
        .get_status(bearer_req(GetStatusRequest {}, &wrong_tenant_jwt))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);

    // Invalid token -> Unauthenticated.
    let err = client
        .get_status(bearer_req(GetStatusRequest {}, "not-a-valid-jwt"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);

    let _ = shutdown_tx.send(true);
    let _ = server.await;
}


#[tokio::test]
async fn read_only_replica_blocks_writes_on_http_and_grpc() {
    use tomo::grpc::pb::gateway_service_client::GatewayServiceClient;
    use tomo::grpc::pb::{GetStatusRequest, UpsertPeerRequest};
    use tonic::Code;

    let dir = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(tomo::jobs::JobManager::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::noop());

    let cfg = ServerConfig {
        read_only: true,
        ..ServerConfig::default()
    };
    let state = tomo::api::build_app_state_with_gateway_services(
        Arc::clone(&store),
        cfg.clone(),
        Arc::clone(&metrics),
        Arc::clone(&jobs),
        Arc::clone(&audit),
        Arc::clone(&webhooks),
        None,
    );
    let app = tomo::api::build_router_from_state(state.clone(), None);

    // Reads are allowed and report read_only=true.
    let stats_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/stats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stats_resp.status(), StatusCode::OK);
    let stats_bytes = axum::body::to_bytes(stats_resp.into_body(), 16 * 1024)
        .await
        .unwrap();
    let stats_json: serde_json::Value = serde_json::from_slice(&stats_bytes).unwrap();
    assert_eq!(stats_json["read_only"], true);

    // Read-only POST /api/sql succeeds (no tables yet -> empty/400 or 200, never 403).
    let sql_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sql")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "sql": "SELECT 1 AS ok" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(sql_resp.status(), StatusCode::FORBIDDEN);

    // Mutating routes are blocked with 403 Forbidden even without auth tokens.
    let seed_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ingest/seed-phantoms")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seed_resp.status(), StatusCode::FORBIDDEN);

    let peer_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/gateway/peers")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "ae_title": "RO_TEST",
                        "endpoint": "10.0.0.5:104",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(peer_resp.status(), StatusCode::FORBIDDEN);

    let del_resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/studies/1.2.3.4")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::FORBIDDEN);

    // gRPC allows GetStatus and rejects UpsertPeer with FailedPrecondition.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let (tx, rx) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(async move {
        let _ = tomo::grpc::serve_gateway_grpc(addr, state, rx).await;
    });
    let endpoint = format!("http://{addr}");
    let mut client = None;
    for _ in 0..40 {
        if let Ok(c) = GatewayServiceClient::connect(endpoint.clone()).await {
            client = Some(c);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let mut client = client.expect("connect to read-only gRPC server");
    assert!(client.get_status(GetStatusRequest {}).await.is_ok());
    let err = client
        .upsert_peer(UpsertPeerRequest {
            ae_title: "RO_TEST".to_string(),
            endpoint: "10.0.0.5:104".to_string(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);

    let _ = tx.send(true);
    let _ = server.await;
}
