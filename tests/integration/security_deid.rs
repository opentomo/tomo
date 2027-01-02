use super::common::*;


#[tokio::test]
async fn deidentification_ingest_and_seg_overlay_reference_preservation() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let deid = DeidConfig::enabled_with_salt("test-salt-2026");
    let app = build_router_with_config(
        store.clone(),
        None,
        ServerConfig {
            deid: deid.clone(),
            ..Default::default()
        },
    );

    let report = seed_phantoms_into_store_with_deid(&store, Some(deid.clone()))
        .await
        .unwrap();
    assert_eq!(report.series_ingested, 4);
    assert_eq!(
        report.frames_ingested,
        CT_SLICES + CT_SEG_FRAMES + MR_SLICES
    );

    let expected_ct_study = deid.remap_uid(CT_STUDY_UID);
    let expected_ct_series = deid.remap_uid(CT_SERIES_UID);
    let expected_seg_series = deid.remap_uid(CT_SEG_SERIES_UID);
    assert!(expected_ct_study.starts_with("2.25."));
    assert_ne!(expected_ct_study, CT_STUDY_UID);

    let search_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search_res.status(), StatusCode::OK);
    let search_bytes = search_res.into_body().collect().await.unwrap().to_bytes();
    let search_text = String::from_utf8_lossy(&search_bytes);
    for leaked in [
        "Rivera^Elena",
        "PAT-ONC-001",
        "Chen^Marcus",
        "PAT-NEURO-002",
        "ACC-CT-2026-0142",
        CT_STUDY_UID,
        CT_SERIES_UID,
    ] {
        assert!(
            !search_text.contains(leaked),
            "de-identified catalog leaked original value: {leaked}"
        );
    }

    // Verify PS3.15 audit tags in WADO-RS metadata for remapped CT series
    let meta_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{expected_ct_study}/series/{expected_ct_series}/metadata"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(meta_res.status(), StatusCode::OK);
    let meta_json: serde_json::Value =
        serde_json::from_slice(&meta_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let first_meta = &meta_json.as_array().unwrap()[0];
    assert_eq!(first_meta["00120062"]["Value"][0], "YES");
    assert_eq!(first_meta["00080016"]["Value"][0], uids::CT_IMAGE_STORAGE);

    // Verify SEG references still resolve against remapped CT series + slice 23 SOP UID
    let seg_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/studies/{expected_ct_study}/series/{expected_ct_series}/segmentations"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seg_res.status(), StatusCode::OK);
    let seg_json: serde_json::Value =
        serde_json::from_slice(&seg_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let seg = &seg_json["segmentations"][0];
    assert_eq!(seg["seg_series_instance_uid"], expected_seg_series);
    assert_eq!(seg["referenced_series_uid"], expected_ct_series);

    let remapped_slice23_sop = deid.remap_uid(&format!("{CT_SERIES_UID}.23"));
    let slice23_core = seg["frames"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| {
            f["segment_number"] == 1
                && f["referenced_sop_instance_uid"] == remapped_slice23_sop.as_str()
        })
        .expect("SEG slice 23 core reference after de-identification");
    let seg_sop = seg["seg_sop_instance_uid"].as_str().unwrap();
    let seg_frame = slice23_core["seg_frame_number"].as_i64().unwrap();

    let wado_seg = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{expected_ct_study}/series/{expected_seg_series}/instances/{seg_sop}/frames/{seg_frame}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wado_seg.status(), StatusCode::OK);
    let seg_part = extract_multipart_part(
        &wado_seg.into_body().collect().await.unwrap().to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(seg_part.len(), CT_DIM * CT_DIM);
    assert_eq!(seg_part[86 * CT_DIM + 51], 255);

    // Also test per-request ?deidentify=true when server default has deid.enabled = false
    let req_tmp = TempDir::new().unwrap();
    let req_store = Arc::new(DicomLanceStore::new(req_tmp.path()));
    let req_app = build_router(req_store.clone(), None);
    let raw_obj = build_uncompressed_test_obj(
        "1.2.826.0.1.3680043.10.5432.8800",
        "1.2.826.0.1.3680043.10.5432.8800.1",
        "1.2.826.0.1.3680043.10.5432.8800.1.1",
        8,
        8,
        16,
        vec![0u8; 128],
    );
    let mut raw_bytes = Vec::new();
    raw_obj.write_all(&mut raw_bytes).unwrap();
    let bnd = "per-req-deid-bnd";
    let mut form_body = Vec::new();
    form_body.extend_from_slice(
        format!("--{bnd}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"s.dcm\"\r\nContent-Type: application/dicom\r\n\r\n").as_bytes(),
    );
    form_body.extend_from_slice(&raw_bytes);
    form_body.extend_from_slice(format!("\r\n--{bnd}--\r\n").as_bytes());
    let up_res = req_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ingest/upload?deidentify=true")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={bnd}"),
                )
                .body(Body::from(form_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(up_res.status(), StatusCode::OK);
    let up_json: serde_json::Value =
        serde_json::from_slice(&up_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let new_uid = up_json["study_uids"][0].as_str().unwrap();
    assert!(new_uid.starts_with("2.25."));
    assert_ne!(new_uid, "1.2.826.0.1.3680043.10.5432.8800");
}


#[tokio::test]
async fn bearer_auth_cors_allowlist_and_directory_ingest_guard() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    let app = build_router_with_config(
        store,
        None,
        ServerConfig {
            api_token: Some("super-secret-token-42".to_string()),
            cors_origins: vec!["https://viewer.example.org".to_string()],
            allow_directory_ingest: false,
            deid: DeidConfig::default(),
            ..Default::default()
        },
    );

    // 1. /healthz stays public without auth
    let health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    // 2. Protected routes reject missing/invalid token with 401 + WWW-Authenticate
    for (method, path) in [
        ("GET", "/api/stats"),
        ("GET", "/api/search"),
        ("GET", "/dicomweb/studies"),
        ("DELETE", "/api/studies/1.2.826.0.1.3680043.10.5432.1001"),
    ] {
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(
            unauth.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Bearer realm=\"tomo\""
        );
    }

    let wrong = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .header(header::AUTHORIZATION, "Bearer wrong-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    // 3. Valid bearer token succeeds & reflects security flags
    let stats_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .header(header::AUTHORIZATION, "Bearer super-secret-token-42")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stats_res.status(), StatusCode::OK);
    let stats_json: serde_json::Value =
        serde_json::from_slice(&stats_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(stats_json["auth_enabled"], true);
    assert_eq!(stats_json["allow_directory_ingest"], false);

    // 4. Directory ingest blocked with 403 even with valid token when disabled
    let dir_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ingest/directory")
                .header(header::AUTHORIZATION, "Bearer super-secret-token-42")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"path":"/tmp"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dir_res.status(), StatusCode::FORBIDDEN);

    // 5. CORS preflight echoes allowlisted origin and omits disallowed origins
    let allowed_preflight = app
        .clone()
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/api/search")
                .header(header::ORIGIN, "https://viewer.example.org")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(allowed_preflight.status().is_success());
    assert_eq!(
        allowed_preflight
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .unwrap(),
        "https://viewer.example.org"
    );

    let denied_preflight = app
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/api/search")
                .header(header::ORIGIN, "https://evil.attacker.invalid")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(denied_preflight
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());
}


#[tokio::test]
async fn prometheus_metrics_http_wado_dimse_and_auth_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let metrics = Arc::new(AppMetrics::new());

    let cfg = ServerConfig {
        api_token: Some("metrics-secret-token".to_string()),
        dimse_ae_title: Some("METRICS_PACS".to_string()),
        dimse_port: Some(11112),
        ..ServerConfig::default()
    };
    let app = build_router_with_metrics(store.clone(), None, cfg, metrics.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scp_addr = listener.local_addr().unwrap();
    let dimse_cfg = DimseConfig {
        ae_title: "METRICS_PACS".to_string(),
        strict_ae_title: true,
        ..DimseConfig::default()
    };
    let scp_task = tokio::spawn(serve_dimse_scp_with_metrics(
        listener,
        store.clone(),
        dimse_cfg,
        metrics.clone(),
    ));

    // Unauthenticated /metrics is rejected with 401 and increments auth_failures_total
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let auth_header = "Bearer metrics-secret-token";
    let seed_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ingest/seed-phantoms")
                .header(header::AUTHORIZATION, auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seed_res.status(), StatusCode::OK);

    // Stream frame + Part-10 instance via WADO-RS
    let ct_sop23 = format!("{CT_SERIES_UID}.23");
    let frame_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{ct_sop23}/frames/1"
                ))
                .header(header::AUTHORIZATION, auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(frame_res.status(), StatusCode::OK);
    let _ = frame_res.into_body().collect().await.unwrap();

    let p10_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{ct_sop23}"
                ))
                .header(header::AUTHORIZATION, auth_header)
                .header(
                    header::ACCEPT,
                    format!("application/dicom; transfer-syntax={TS_EXPLICIT_VR_LE}"),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(p10_res.status(), StatusCode::OK);
    let _ = p10_res.into_body().collect().await.unwrap();

    // Exercise DIMSE rejected association + C-ECHO + C-FIND + C-GET
    assert!(send_c_echo(scp_addr, "SCU", "WRONG_AE").await.is_err());
    assert_eq!(
        send_c_echo(scp_addr, "SCU", "METRICS_PACS").await.unwrap(),
        0
    );

    let mut q = InMemDicomObject::new_empty();
    q.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("STUDY"),
    ));
    let _ = send_c_find(scp_addr, "SCU", "METRICS_PACS", STUDY_ROOT_QR_FIND_UID, &q)
        .await
        .unwrap();

    let mut get_q = InMemDicomObject::new_empty();
    get_q.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("IMAGE"),
    ));
    get_q.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(CT_STUDY_UID),
    ));
    get_q.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(CT_SERIES_UID),
    ));
    get_q.put_element(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(ct_sop23.as_str()),
    ));
    let c_get_res = send_c_get(
        scp_addr,
        "SCU",
        "METRICS_PACS",
        STUDY_ROOT_QR_GET_UID,
        &get_q,
        &[uids::CT_IMAGE_STORAGE],
        TS_EXPLICIT_VR_LE,
    )
    .await
    .unwrap();
    assert_eq!(c_get_res.final_status, 0);

    // Delete MR study + run compaction
    let del_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/studies/{MR_STUDY_UID}"))
                .header(header::AUTHORIZATION, auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_res.status(), StatusCode::OK);

    let cmp_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/compact")
                .header(header::AUTHORIZATION, auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cmp_res.status(), StatusCode::OK);

    // Scrape /metrics with Bearer token
    let metrics_res = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(header::AUTHORIZATION, auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(metrics_res.status(), StatusCode::OK);
    assert_eq!(
        metrics_res.headers().get(header::CONTENT_TYPE).unwrap(),
        PROMETHEUS_CONTENT_TYPE
    );
    let prom = String::from_utf8(
        metrics_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();

    for expected_substr in [
        "tomo_auth_failures_total 1",
        "tomo_ingested_series_total 4",
        "tomo_ingested_frames_total 128",
        "tomo_studies_deleted_total 1",
        "tomo_compactions_total 1",
        "tomo_dimse_associations_total{outcome=\"accepted\"} 3",
        "tomo_dimse_associations_total{outcome=\"rejected\"} 1",
        "tomo_dimse_associations_active 0",
        "tomo_dimse_commands_total{command=\"c_echo\",outcome=\"success\"} 1",
        "tomo_dimse_commands_total{command=\"c_find\",outcome=\"success\"} 1",
        "tomo_dimse_commands_total{command=\"c_get\",outcome=\"success\"} 1",
        "tomo_dimse_c_get_instances_sent_total 1",
        "tomo_wado_streamed_bytes_total{kind=\"frames\"}",
        "tomo_wado_streamed_bytes_total{kind=\"part10\"}",
        "tomo_dataset_rows{dataset=\"series\"} 3",
        "tomo_http_requests_total{method=\"GET\",route=\"/metrics\",status=\"4xx\"} 1",
    ] {
        assert!(
            prom.contains(expected_substr),
            "missing expected metric {expected_substr:?} in:\n{prom}"
        );
    }

    scp_task.abort();
}


#[tokio::test]
async fn test_v09_scoped_rbac_and_durable_audit_sink() {
    let tmp = tempfile::tempdir().unwrap();
    let audit_path = tmp.path().join("audit.ndjson");
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    let read_tok = "tok-read-only-secret-01";
    let ann_tok = "tok-annotate-secret-02";
    let admin_tok = "tok-admin-secret-03";
    let metrics = Arc::new(AppMetrics::new());
    let cfg = ServerConfig {
        read_tokens: vec![read_tok.to_string()],
        annotate_tokens: vec![ann_tok.to_string()],
        admin_tokens: vec![admin_tok.to_string()],
        audit_log_path: Some(audit_path.clone()),
        ..ServerConfig::default()
    };
    let app = build_router_with_metrics(store.clone(), None, cfg, metrics);

    // 1. Unauthenticated /api/stats -> 401
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Read token: stats report role="read", search & export succeed, annotate/admin return 403
    let read_stats = app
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
    assert_eq!(read_stats.status(), StatusCode::OK);
    let read_stats_json: serde_json::Value =
        serde_json::from_slice(&read_stats.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(read_stats_json["auth_enabled"], true);
    assert_eq!(read_stats_json["rbac_enabled"], true);
    assert_eq!(read_stats_json["current_role"], "read");
    assert_eq!(read_stats_json["audit_sink_enabled"], true);

    let read_search_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/search")
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"q":"nodular"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_search_post.status(), StatusCode::OK);

    let read_bulk_forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tags/bulk")
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"series":[{{"study_instance_uid":"{CT_STUDY_UID}","series_instance_uid":"{CT_SERIES_UID}"}}],"add_tags":["denied"]}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_bulk_forbidden.status(), StatusCode::FORBIDDEN);

    let read_audit_forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/audit")
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_audit_forbidden.status(), StatusCode::FORBIDDEN);

    // 3. Annotate token: bulk tag & SR creation succeed (200), admin maintenance/delete/audit return 403
    let ann_bulk_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tags/bulk")
                .header(header::AUTHORIZATION, format!("Bearer {ann_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"series":[{{"study_instance_uid":"{CT_STUDY_UID}","series_instance_uid":"{CT_SERIES_UID}"}}],"add_tags":["rbac-curated"]}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ann_bulk_ok.status(), StatusCode::OK);

    let ann_compact_forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/compact")
                .header(header::AUTHORIZATION, format!("Bearer {ann_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ann_compact_forbidden.status(), StatusCode::FORBIDDEN);

    let ann_delete_forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/studies/{MR_STUDY_UID}"))
                .header(header::AUTHORIZATION, format!("Bearer {ann_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ann_delete_forbidden.status(), StatusCode::FORBIDDEN);

    // 4. Admin token: maintenance, /api/audit, and /metrics succeed; chain is valid and zero raw tokens leaked
    let admin_audit = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/audit?limit=50")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_audit.status(), StatusCode::OK);
    let audit_json: serde_json::Value =
        serde_json::from_slice(&admin_audit.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(audit_json["enabled"], true);
    assert_eq!(audit_json["chain_valid"], true);
    let entries = audit_json["entries"].as_array().unwrap();
    assert!(entries.iter().any(|e| e["event"] == "auth_failure"));
    assert!(entries
        .iter()
        .any(|e| e["event"] == "auth_forbidden" && e["actor_role"] == "read"));
    assert!(entries
        .iter()
        .any(|e| e["event"] == "bulk_tags_updated" && e["actor_role"] == "annotate"));
    assert_eq!(
        tomo::audit::verify_audit_file(&audit_path).unwrap(),
        audit_json["total_entries"].as_u64().unwrap() as usize
    );

    let raw_audit_log = std::fs::read_to_string(&audit_path).unwrap();
    for secret in [read_tok, ann_tok, admin_tok] {
        assert!(
            !raw_audit_log.contains(secret),
            "raw bearer token leaked into audit sink"
        );
    }

    let metrics_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(metrics_res.status(), StatusCode::OK);
    let metrics_body = String::from_utf8(
        metrics_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(metrics_body.contains("tomo_auth_forbidden_total 4"));
}


#[tokio::test]
async fn test_v011_deid_zip_export_series_archive_and_wado_thumbnails() {
    let dir = tempfile::tempdir().unwrap();
    let audit_path = dir.path().join("v011-track2-audit.ndjson");
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    let metrics = Arc::new(AppMetrics::new());
    let audit = Arc::new(tomo::audit::AuditSink::open(&audit_path).unwrap());
    let read_tok = "v011-t2-read";
    let cfg = ServerConfig {
        read_tokens: vec![read_tok.to_string()],
        audit_log_path: Some(audit_path.clone()),
        deid: DeidConfig {
            enabled: false,
            salt: "research-export-salt".to_string(),
            uid_root: "2.25".to_string(),
            keep_study_date_year: true,
            ..DeidConfig::default()
        },
        ..ServerConfig::default()
    };
    let app = tomo::api::build_router_with_metrics_jobs_and_audit(
        store.clone(),
        None,
        cfg,
        Arc::clone(&metrics),
        Arc::new(tomo::jobs::JobManager::new()),
        Arc::clone(&audit),
    );

    // 1. Study-level PS3.15 de-identified ZIP export strips PHI and preserves CT <-> SEG refs
    let zip_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/archive.zip?deidentify=true"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(zip_res.status(), StatusCode::OK);
    let disp = zip_res
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    assert!(
        disp.ends_with("-deid.zip\""),
        "unexpected Content-Disposition: {disp}"
    );
    let zip_bytes = zip_res.into_body().collect().await.unwrap().to_bytes();
    let entries = tomo::part10::parse_zip_and_verify(&zip_bytes).unwrap();
    assert_eq!(entries[0].0, "manifest.json");
    let manifest_text = std::str::from_utf8(&entries[0].1).unwrap();
    assert!(
        !manifest_text.contains(CT_STUDY_UID),
        "raw study UID leaked into manifest"
    );
    assert!(
        !manifest_text.contains("Rivera"),
        "raw patient name leaked into manifest"
    );
    let manifest: serde_json::Value = serde_json::from_slice(&entries[0].1).unwrap();
    assert_eq!(manifest["deidentified"], true);
    let anon_study_uid = manifest["study_instance_uid"].as_str().unwrap().to_string();
    assert_ne!(anon_study_uid, CT_STUDY_UID);

    let mut ct_sop_uids = std::collections::HashSet::new();
    let mut seg_ref_sops = Vec::new();
    for (name, bytes) in &entries[1..] {
        assert!(name.ends_with(".dcm"));
        let obj = from_reader(bytes.as_slice()).unwrap();
        assert_eq!(
            obj.element(tags::STUDY_INSTANCE_UID)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            anon_study_uid
        );
        assert_eq!(
            obj.element(tags::PATIENT_IDENTITY_REMOVED)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "YES"
        );
        let pname = obj
            .element(tags::PATIENT_NAME)
            .unwrap()
            .to_str()
            .unwrap()
            .trim()
            .to_string();
        assert_ne!(pname, "Rivera^Elena");
        let modality = obj
            .element(tags::MODALITY)
            .unwrap()
            .to_str()
            .unwrap()
            .trim()
            .to_string();
        let sop = obj
            .element(tags::SOP_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim()
            .to_string();
        if modality == "CT" {
            assert_ne!(sop.trim(), "");
            ct_sop_uids.insert(sop);
        } else if modality == "SEG" {
            fn collect_tag_strings(ds: &InMemDicomObject, target: Tag, out: &mut Vec<String>) {
                use dicom_core::header::Header as _;
                for elem in ds.iter() {
                    if elem.tag() == target {
                        if let Ok(s) = elem.to_str() {
                            out.push(s.trim().to_string());
                        }
                    } else if let Some(items) = elem.items() {
                        for item in items {
                            collect_tag_strings(item, target, out);
                        }
                    }
                }
            }
            collect_tag_strings(&obj, tags::REFERENCED_SOP_INSTANCE_UID, &mut seg_ref_sops);
        }
    }
    assert_eq!(ct_sop_uids.len(), CT_SLICES);
    assert!(!seg_ref_sops.is_empty());
    for r in &seg_ref_sops {
        assert!(
            ct_sop_uids.contains(r),
            "de-identified SEG reference {r} did not match any remapped CT slice"
        );
    }

    // 2. Single-series de-identified ZIP export (/api/studies/{study}/series/{series}/archive.zip?deidentify=true)
    let series_zip_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SEG_SERIES_UID}/archive.zip?deidentify=true"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(series_zip_res.status(), StatusCode::OK);
    let series_zip_bytes = series_zip_res
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let series_entries = tomo::part10::parse_zip_and_verify(&series_zip_bytes).unwrap();
    assert_eq!(series_entries.len(), 2); // manifest.json + 1 multi-frame SEG .dcm
    let series_manifest: serde_json::Value = serde_json::from_slice(&series_entries[0].1).unwrap();
    assert_eq!(series_manifest["deidentified"], true);
    assert_eq!(series_manifest["series_count"], 1);
    assert_eq!(series_manifest["instance_count"], 1);
    assert_eq!(series_manifest["study_instance_uid"], anon_study_uid);

    // 3. PS3.18 WADO-RS /thumbnail endpoints (study, series, instance)
    let study_thumb = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/dicomweb/studies/{CT_STUDY_UID}/thumbnail"))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .header(header::ACCEPT, "image/jpeg")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(study_thumb.status(), StatusCode::OK);
    assert_eq!(
        study_thumb
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );
    let jpeg_bytes = study_thumb.into_body().collect().await.unwrap().to_bytes();
    assert!(jpeg_bytes.starts_with(&[0xFF, 0xD8]));

    let series_thumb = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/thumbnail?viewport=96,96"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .header(header::ACCEPT, "image/png")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(series_thumb.status(), StatusCode::OK);
    assert_eq!(
        series_thumb
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    let png_bytes = series_thumb.into_body().collect().await.unwrap().to_bytes();
    assert!(png_bytes.starts_with(&[0x89, b'P', b'N', b'G']));

    let manifest_frames = store
        .get_series_frame_descriptors(CT_STUDY_UID, CT_SERIES_UID)
        .await
        .unwrap();
    let sop_uid = &manifest_frames[0].sop_instance_uid;
    let inst_thumb = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{sop_uid}/thumbnail"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .header(header::ACCEPT, "image/png")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inst_thumb.status(), StatusCode::OK);
    let inst_png = inst_thumb.into_body().collect().await.unwrap().to_bytes();
    assert!(inst_png.starts_with(&[0x89, b'P', b'N', b'G']));

    let missing_thumb = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/1.2.3.404/thumbnail"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_thumb.status(), StatusCode::NOT_FOUND);

    // 4. Verify durable audit log records both study_archive_export & series_archive_export with deidentified=true
    let audit_report = audit.read_tail_and_verify(20);
    assert!(audit_report.chain_valid, "{:?}", audit_report.error);
    assert!(audit_report
        .entries
        .iter()
        .any(|e| e.event == "study_archive_export" && e.details["deidentified"] == true));
    assert!(audit_report
        .entries
        .iter()
        .any(|e| e.event == "series_archive_export" && e.details["deidentified"] == true));
}


#[tokio::test]
async fn test_v012_oidc_jwks_jwt_rbac_and_claims() {
    use axum::routing::get;
    use tomo::audit::AuditSink;
    use tomo::jobs::JobManager;
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

    // Start ephemeral mock OIDC IdP exposing discovery + JWKS
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let issuer = format!("http://127.0.0.1:{}", addr.port());
    let jwks_url = format!("{issuer}/jwks.json");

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
    let discovery_doc = serde_json::json!({
        "issuer": issuer.clone(),
        "jwks_uri": jwks_url,
    });
    let mock_idp = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get({
                let discovery_doc = discovery_doc.clone();
                move || async move { Json(discovery_doc) }
            }),
        )
        .route(
            "/jwks.json",
            get({
                let jwks_doc = jwks_doc.clone();
                move || async move { Json(jwks_doc) }
            }),
        );
    let idp_task = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_idp).await;
    });

    let dir = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    let audit_path = dir.path().join("audit-oidc.ndjson");
    let audit = Arc::new(AuditSink::open(&audit_path).unwrap());

    let cfg = ServerConfig {
        api_token: Some("legacy-static-admin-token".to_string()),
        oidc: Some(OidcConfig {
            issuer: issuer.clone(),
            audience: Some("tomo-api".to_string()),
            jwks_url: None,
            role_claim: "realm_access.roles".to_string(),
            default_role: None,
            jwks_cache_ttl_secs: 300,
            tenant_claim: None,
            expected_tenant: None,
        }),
        ..Default::default()
    };
    let app = build_router_with_metrics_jobs_and_audit(
        store,
        None,
        cfg,
        Arc::new(AppMetrics::new()),
        Arc::new(JobManager::new()),
        audit.clone(),
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let rsa_key = EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_PEM_K1.as_bytes()).unwrap();
    let mut hdr = Header::new(Algorithm::RS256);
    hdr.kid = Some("k1".to_string());

    let sign_rs256 = |claims: serde_json::Value| encode(&hdr, &claims, &rsa_key).unwrap();

    // 1. Reader JWT via Keycloak-style nested `realm_access.roles` -> 200 /api/stats (oidc_enabled=true) & 403 /api/audit
    let reader_jwt = sign_rs256(serde_json::json!({
        "iss": issuer,
        "aud": "tomo-api",
        "sub": "alice-reader",
        "exp": now + 300,
        "realm_access": { "roles": ["offline_access", "viewer"] },
    }));
    let stats_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .header(header::AUTHORIZATION, format!("Bearer {reader_jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stats_resp.status(), StatusCode::OK);
    let stats_json: serde_json::Value =
        serde_json::from_slice(&stats_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(stats_json["auth_enabled"], true);
    assert_eq!(stats_json["oidc_enabled"], true);
    assert_eq!(stats_json["rbac_enabled"], true);
    assert_eq!(stats_json["current_role"], "read");

    let reader_audit_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/audit")
                .header(header::AUTHORIZATION, format!("Bearer {reader_jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reader_audit_resp.status(), StatusCode::FORBIDDEN);

    // 2. Admin JWT (`tomo:admin`) -> 200 /api/audit & non-reversible `oidc:<12-hex>` recorded in audit sink
    let admin_jwt = sign_rs256(serde_json::json!({
        "iss": issuer,
        "aud": "tomo-api",
        "sub": "bob-admin",
        "exp": now + 300,
        "realm_access": { "roles": ["tomo:admin"] },
    }));
    let admin_audit_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/audit?limit=10")
                .header(header::AUTHORIZATION, format!("Bearer {admin_jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_audit_resp.status(), StatusCode::OK);
    let admin_audit_json: serde_json::Value = serde_json::from_slice(
        &admin_audit_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    let entries = admin_audit_json["entries"].as_array().unwrap();
    assert!(entries.iter().any(|e| {
        e["event"] == "auth_forbidden"
            && e["actor_fingerprint"]
                .as_str()
                .is_some_and(|fp| fp.starts_with("oidc:"))
    }));

    // 3. Valid JWT with no recognized role claim -> 403 Forbidden (MissingRole)
    let no_role_jwt = sign_rs256(serde_json::json!({
        "iss": issuer,
        "aud": "tomo-api",
        "sub": "carol-no-role",
        "exp": now + 300,
        "realm_access": { "roles": ["unrelated-group"] },
    }));
    let no_role_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .header(header::AUTHORIZATION, format!("Bearer {no_role_jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_role_resp.status(), StatusCode::FORBIDDEN);

    // 4. Expired, wrong audience, wrong issuer, and HS256 alg-confusion tokens -> 401 Unauthorized
    let expired_jwt = sign_rs256(serde_json::json!({
        "iss": issuer,
        "aud": "tomo-api",
        "sub": "alice",
        "exp": now.saturating_sub(120),
        "realm_access": { "roles": ["admin"] },
    }));
    let wrong_aud_jwt = sign_rs256(serde_json::json!({
        "iss": issuer,
        "aud": "different-app",
        "sub": "alice",
        "exp": now + 300,
        "realm_access": { "roles": ["admin"] },
    }));
    let hs256_jwt = encode(
        &Header::new(Algorithm::HS256),
        &serde_json::json!({
            "iss": issuer,
            "aud": "tomo-api",
            "sub": "attacker",
            "exp": now + 300,
            "realm_access": { "roles": ["admin"] },
        }),
        &EncodingKey::from_secret(b"not-an-asymmetric-key"),
    )
    .unwrap();

    for bad_jwt in [expired_jwt, wrong_aud_jwt, hs256_jwt] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/stats")
                    .header(header::AUTHORIZATION, format!("Bearer {bad_jwt}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // 5. Static API token continues to work alongside OIDC
    let static_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .header(header::AUTHORIZATION, "Bearer legacy-static-admin-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(static_resp.status(), StatusCode::OK);

    idp_task.abort();
}


#[tokio::test]
async fn test_webhooks_signed_dispatch_retry_rbac_metrics_and_openapi() {
    struct CapturedWebhook {
        event: String,
        delivery_id: String,
        signature: String,
        body: Vec<u8>,
    }

    #[derive(Clone)]
    struct ReceiverState {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        received: Arc<tokio::sync::Mutex<Vec<CapturedWebhook>>>,
    }

    async fn receive_hook(
        axum::extract::State(state): axum::extract::State<ReceiverState>,
        headers: axum::http::HeaderMap,
        body: axum::body::Bytes,
    ) -> StatusCode {
        let n = state
            .calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        let ev = headers
            .get("x-tomo-event")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let dlv = headers
            .get("x-tomo-delivery")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let sig = headers
            .get("x-tomo-signature-256")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        state.received.lock().await.push(CapturedWebhook {
            event: ev,
            delivery_id: dlv,
            signature: sig,
            body: body.to_vec(),
        });
        StatusCode::OK
    }

    let recv_state = ReceiverState {
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        received: Arc::new(tokio::sync::Mutex::new(Vec::new())),
    };
    let hook_router = Router::new()
        .route("/hook", post(receive_hook))
        .with_state(recv_state.clone());
    let hook_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook_listener.local_addr().unwrap();
    let hook_task = tokio::spawn(async move {
        let _ = axum::serve(hook_listener, hook_router).await;
    });

    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let metrics = Arc::new(AppMetrics::new());
    let jobs = Arc::new(tomo::jobs::JobManager::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::new(
        Vec::new(),
        Arc::clone(&metrics),
    ));

    let read_tok = "wh-read-tok";
    let ann_tok = "wh-ann-tok";
    let admin_tok = "wh-admin-tok";
    let cfg = ServerConfig {
        read_tokens: vec![read_tok.to_string()],
        annotate_tokens: vec![ann_tok.to_string()],
        admin_tokens: vec![admin_tok.to_string()],
        ..ServerConfig::default()
    };
    let app = build_router_with_metrics_jobs_audit_and_webhooks(
        store.clone(),
        None,
        cfg,
        Arc::clone(&metrics),
        jobs,
        audit,
        Arc::clone(&webhooks),
    );

    // 1. RBAC denies non-admin callers on /api/webhooks
    for tok in [read_tok, ann_tok] {
        let forbidden_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/webhooks")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbidden_res.status(), StatusCode::FORBIDDEN);
    }

    // 2. Admin registers HMAC-signed webhook endpoint
    let secret = "pipeline-hmac-secret-99";
    let hook_url = format!("http://{hook_addr}/hook");
    let create_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/webhooks")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "url": hook_url,
                        "secret": secret,
                        "events": ["study.ingested", "sr.created", "study.deleted"],
                        "max_retries": 3,
                        "timeout_ms": 2000
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_res.status(), StatusCode::CREATED);
    let created: serde_json::Value =
        serde_json::from_slice(&create_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let wh_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["has_secret"], true);
    assert!(created.get("secret").is_none());

    // 3. /test endpoint retries after initial 503 and signs body with HMAC-SHA256
    let test_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/webhooks/{wh_id}/test"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(test_res.status(), StatusCode::OK);
    let test_rec: serde_json::Value =
        serde_json::from_slice(&test_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(test_rec["ok"], true);
    assert_eq!(test_rec["status_code"], 200);
    assert!(test_rec["attempts"].as_u64().unwrap() >= 2);

    {
        let got = recv_state.received.lock().await;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].event, "webhook.test");
        assert!(!got[0].delivery_id.is_empty());
        let expected_sig = format!(
            "sha256={}",
            tomo::webhooks::hmac_sha256_hex(secret.as_bytes(), &got[0].body)
        );
        assert_eq!(got[0].signature, expected_sig);
    }

    // 4. Lifecycle events: study.ingested -> sr.created -> study.deleted
    let seed_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ingest/seed-phantoms")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seed_res.status(), StatusCode::OK);

    let sr_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/measurements/sr"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {ann_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "series_description": "Webhook Triggered SR",
                        "measurements": [{
                            "tool": "Length",
                            "label": "RUL Nodule",
                            "sop_instance_uid": format!("{CT_SERIES_UID}.1"),
                            "frame_number": 1,
                            "length_mm": 12.4
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sr_res.status(), StatusCode::OK);

    let del_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/studies/{MR_STUDY_UID}"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_res.status(), StatusCode::OK);

    // Wait up to 3s for async background dispatcher to deliver all 3 events (plus initial 1 test = 4 total)
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if recv_state.received.lock().await.len() >= 4 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for async webhook deliveries"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let got_events: Vec<String> = recv_state
        .received
        .lock()
        .await
        .iter()
        .map(|item| item.event.clone())
        .collect();
    assert!(got_events.contains(&"webhook.test".to_string()));
    assert!(got_events.contains(&"study.ingested".to_string()));
    assert!(got_events.contains(&"sr.created".to_string()));
    assert!(got_events.contains(&"study.deleted".to_string()));

    // 5. Verify OpenAPI, /metrics, and DELETE /api/webhooks/{id}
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
    assert!(openapi_json["paths"]["/api/webhooks"].is_object());
    assert!(openapi_json["paths"]["/api/webhooks/{id}/test"].is_object());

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
    let prom_text = String::from_utf8(
        metrics_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(prom_text.contains("tomo_webhook_deliveries_total"));

    let remove_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/webhooks/{wh_id}"))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(remove_res.status(), StatusCode::OK);

    let stats_res = app
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let stats_json: serde_json::Value =
        serde_json::from_slice(&stats_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(stats_json["webhooks_configured"], 0);

    hook_task.abort();
}


#[tokio::test]
async fn test_api_docs_self_contained_explorer_is_public_and_cdn_free() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let cfg = ServerConfig {
        api_token: Some("docs-secret-token".to_string()),
        ..ServerConfig::default()
    };
    let app = build_router_with_config(store, None, cfg);

    // 1. /api/docs HTML shell stays public without Bearer auth
    let docs_res = app
        .clone()
        .oneshot(Request::builder().uri("/api/docs").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(docs_res.status(), StatusCode::OK);
    let ct = docs_res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.starts_with("text/html"));
    let html = String::from_utf8(
        docs_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("OpenAPI 3.1 Explorer"));
    assert!(html.contains("/api/openapi.json"));
    assert!(!html.contains("cdn."));
    assert!(!html.contains("unpkg.com"));
    assert!(!html.contains("localStorage"));
    assert!(!html.contains("sessionStorage"));

    // 2. OpenAPI spec advertises /api/docs as public while protected routes remain authenticated
    let spec_res = app
        .oneshot(
            Request::builder()
                .uri("/api/openapi.json")
                .header(header::AUTHORIZATION, "Bearer docs-secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(spec_res.status(), StatusCode::OK);
    let spec: serde_json::Value =
        serde_json::from_slice(&spec_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(spec["paths"]["/api/docs"]["get"]["x-required-role"], "public");
}


#[tokio::test]
async fn test_deid_profiles_longitudinal_safe_private_and_preview_api() {
    use tomo::deid::{shift_dicom_date, DeidProfile};

    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let metrics = Arc::new(AppMetrics::new());
    let read_tok = "deid-read-tok";
    let ann_tok = "deid-ann-tok";
    let admin_tok = "deid-admin-tok";

    let cfg = ServerConfig {
        read_tokens: vec![read_tok.to_string()],
        annotate_tokens: vec![ann_tok.to_string()],
        admin_tokens: vec![admin_tok.to_string()],
        deid: DeidConfig::enabled_with_salt("site-longitudinal-salt")
            .with_profile(DeidProfile::RetainLongitudinalDates),
        ..ServerConfig::default()
    };
    let app = build_router_with_metrics(store, None, cfg, metrics);

    // 1. /api/stats exposes deid_profile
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
    let stats_json: serde_json::Value =
        serde_json::from_slice(&stats_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(stats_json["deidentify_enabled"], true);
    assert_eq!(stats_json["deid_profile"], "retain_longitudinal_dates");

    // 2. RBAC blocks read and annotate callers from /api/deid/preview
    for tok in [read_tok, ann_tok] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/deid/preview")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"dicom_json":{"00100010":{"vr":"PN","Value":[{"Alphabetic":"Doe^Jane"}]}}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    // 3. RetainLongitudinalDates shifts StudyDate across two visits by identical patient offset
    let sample_baseline = serde_json::json!({
        "00100020": { "vr": "LO", "Value": ["PAT-LONG-42"] },
        "00100010": { "vr": "PN", "Value": [{"Alphabetic": "Doe^Jane"}] },
        "00100040": { "vr": "CS", "Value": ["F"] },
        "00080020": { "vr": "DA", "Value": ["20240228"] },
        "00080070": { "vr": "LO", "Value": ["SIEMENS"] },
        "00080080": { "vr": "LO", "Value": ["General Hospital"] },
        "0020000D": { "vr": "UI", "Value": ["1.2.826.0.1.500.1"] }
    });
    let sample_followup = serde_json::json!({
        "00100020": { "vr": "LO", "Value": ["PAT-LONG-42"] },
        "00100010": { "vr": "PN", "Value": [{"Alphabetic": "Doe^Jane"}] },
        "00080020": { "vr": "DA", "Value": ["20240305"] },
        "0020000D": { "vr": "UI", "Value": ["1.2.826.0.1.500.2"] }
    });

    let p1_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/deid/preview")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "dicom_json": sample_baseline,
                        "profile": "retain_longitudinal_dates"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(p1_res.status(), StatusCode::OK);
    let p1: serde_json::Value =
        serde_json::from_slice(&p1_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(p1["profile"], "retain_longitudinal_dates");
    assert_eq!(p1["date_strategy"], "shift_longitudinal");
    let shifted_d1 = p1["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["tag"] == "00080020")
        .unwrap()["after"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(shifted_d1, "20240228");

    let p2_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/deid/preview")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "dicom_json": sample_followup,
                        "profile": "retain_longitudinal_dates"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(p2_res.status(), StatusCode::OK);
    let p2: serde_json::Value =
        serde_json::from_slice(&p2_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let shifted_d2 = p2["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["tag"] == "00080020")
        .unwrap()["after"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(shift_dicom_date(&shifted_d1, 6).unwrap(), shifted_d2);

    // 4. research_custom honors keep_tags & remove_tags overrides + OpenAPI documents /api/deid/preview
    let custom_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/deid/preview")
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "dicom_json": sample_baseline,
                        "profile": "research_custom",
                        "date_strategy": "generalize_year",
                        "keep_tags": ["00100040"],
                        "remove_tags": ["00080070"]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(custom_res.status(), StatusCode::OK);
    let custom: serde_json::Value =
        serde_json::from_slice(&custom_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let sex_entry = custom["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["tag"] == "00100040")
        .unwrap();
    assert_eq!(sex_entry["action"], "retained");
    assert_eq!(sex_entry["after"], "F");
    let mfg_entry = custom["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["tag"] == "00080070")
        .unwrap();
    assert_eq!(mfg_entry["action"], "removed");

    let spec_res = app
        .oneshot(
            Request::builder()
                .uri("/api/openapi.json")
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let spec: serde_json::Value =
        serde_json::from_slice(&spec_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(spec["paths"]["/api/deid/preview"].is_object());
}


#[tokio::test]
async fn m05_oidc_tenant_claim_enforcement_allows_matching_and_rejects_mismatch() {
    use jsonwebtoken::{Algorithm as JwtAlg, EncodingKey, Header as JwtHeader};

    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));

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
    let cfg = OidcConfig {
        issuer: "https://idp.example.org".to_string(),
        audience: Some("tomo-api".to_string()),
        jwks_url: None,
        role_claim: "roles".to_string(),
        default_role: None,
        jwks_cache_ttl_secs: 300,
        tenant_claim: Some("tenant_slug".to_string()),
        expected_tenant: Some("east-clinic".to_string()),
    };
    let verifier = tomo::auth::OidcVerifier::with_static_jwks(cfg.clone(), jwks);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let rsa_key = EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_PEM_K1.as_bytes()).unwrap();
    let mut header = JwtHeader::new(JwtAlg::RS256);
    header.kid = Some("k1".to_string());

    let mint = |tenant: Option<&str>| {
        let mut claims = serde_json::json!({
            "iss": "https://idp.example.org",
            "aud": "tomo-api",
            "sub": "user-tenant-check",
            "exp": now + 600,
            "roles": ["read"],
        });
        if let Some(t) = tenant {
            claims["tenant_slug"] = serde_json::Value::String(t.to_string());
        }
        jsonwebtoken::encode(&header, &claims, &rsa_key).unwrap()
    };

    let ok_tok = mint(Some("east-clinic"));
    let (role, _) = verifier.verify_token(&ok_tok).await.unwrap();
    assert_eq!(role, tomo::auth::Role::Read);

    let wrong_tok = mint(Some("west-clinic"));
    assert!(matches!(
        verifier.verify_token(&wrong_tok).await,
        Err(tomo::auth::OidcAuthError::TenantMismatch { .. })
    ));

    let missing_tok = mint(None);
    assert!(matches!(
        verifier.verify_token(&missing_tok).await,
        Err(tomo::auth::OidcAuthError::TenantMismatch { .. })
    ));

    // HTTP middleware integration check -> 403 Forbidden on TenantMismatch
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let jwks_router = Router::new().route(
        "/jwks.json",
        axum::routing::get(|| async {
            Json(serde_json::json!({
                "keys": [{
                    "kty": "RSA",
                    "use": "sig",
                    "alg": "RS256",
                    "kid": "k1",
                    "n": TEST_RSA_N_K1,
                    "e": "AQAB"
                }]
            }))
        }),
    );
    let idp_task = tokio::spawn(async move {
        let _ = axum::serve(listener, jwks_router).await;
    });

    let server_cfg = ServerConfig {
        oidc: Some(OidcConfig {
            jwks_url: Some(format!("http://{addr}/jwks.json")),
            ..cfg
        }),
        ..ServerConfig::default()
    };
    let app = build_router_with_config(store, None, server_cfg);

    let resp_wrong = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .header(header::AUTHORIZATION, format!("Bearer {wrong_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_wrong.status(), StatusCode::FORBIDDEN);

    let resp_ok = app
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .header(header::AUTHORIZATION, format!("Bearer {ok_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);

    idp_task.abort();
}
