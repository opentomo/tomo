use super::common::*;


#[tokio::test]
async fn lakehouse_time_travel_versions_and_cohort_export_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();
    let app = build_router(store.clone(), None);

    // 1. Query committed Lance versions before deletion
    let ver_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/datasets/versions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ver_res.status(), StatusCode::OK);
    let versions: serde_json::Value =
        serde_json::from_slice(&ver_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let initial_series_ver = versions["series_latest_version"].as_u64().unwrap();
    let initial_frames_ver = versions["frames_latest_version"].as_u64().unwrap();
    assert!(initial_series_ver >= 1);
    assert!(initial_frames_ver >= 1);

    // 2. Delete MR study (advances both Lance datasets to newer versions)
    let del_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/studies/{MR_STUDY_UID}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_res.status(), StatusCode::OK);

    // 3. Latest series CSV export reflects deletion (header + 3 CT/SR/SEG series rows)
    let latest_csv_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/export/series?format=csv")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(latest_csv_res.status(), StatusCode::OK);
    assert_eq!(
        latest_csv_res.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/csv; charset=utf-8"
    );
    let latest_ver_hdr: u64 = latest_csv_res
        .headers()
        .get("x-lance-dataset-version")
        .unwrap()
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(latest_ver_hdr > initial_series_ver);
    let latest_csv = String::from_utf8(
        latest_csv_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let latest_records = parse_csv_records_rfc4180(&latest_csv);
    assert_eq!(latest_records.len(), 4);
    assert!(latest_records.iter().skip(1).all(|r| r.len() == 23));

    // 4. Time-travel series JSON export at initial_series_ver recovers all 4 series including MR
    let tt_series_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/export/series?format=json&version={initial_series_ver}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tt_series_res.status(), StatusCode::OK);
    assert_eq!(
        tt_series_res
            .headers()
            .get("x-lance-dataset-version")
            .unwrap()
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap(),
        initial_series_ver
    );
    let tt_series: Vec<serde_json::Value> = serde_json::from_slice(
        &tt_series_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(tt_series.len(), 4);
    assert!(tt_series
        .iter()
        .any(|s| s["study_instance_uid"] == MR_STUDY_UID));

    // 5. Frames NDJSON export: latest has 80 (CT 64 + SEG 16), time-travel recovers all 128 frames
    let latest_frames_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/export/frames?format=ndjson")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(latest_frames_res.status(), StatusCode::OK);
    let latest_ndjson = String::from_utf8(
        latest_frames_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(latest_ndjson.lines().count(), CT_SLICES + CT_SEG_FRAMES);

    let tt_frames_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/export/frames?format=ndjson&version={initial_frames_ver}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tt_frames_res.status(), StatusCode::OK);
    let tt_ndjson = String::from_utf8(
        tt_frames_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(
        tt_ndjson.lines().count(),
        CT_SLICES + CT_SEG_FRAMES + MR_SLICES
    );
    let first_frame: serde_json::Value =
        serde_json::from_str(tt_ndjson.lines().next().unwrap()).unwrap();
    assert!(first_frame.get("pixel_bytes").is_none());

    // 6. Modality filter, 400 on invalid format, and 404 on unknown snapshot version
    let ct_only = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/export/frames?format=csv&modality=CT")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ct_only.status(), StatusCode::OK);
    let ct_csv = String::from_utf8(
        ct_only
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(ct_csv.lines().count(), CT_SLICES + 1);

    let bad_fmt = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/export/series?format=xml")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_fmt.status(), StatusCode::BAD_REQUEST);

    let missing_ver = app
        .oneshot(
            Request::builder()
                .uri("/api/export/frames?format=json&version=999999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_ver.status(), StatusCode::NOT_FOUND);
}


#[tokio::test]
async fn test_v08_async_jobs_progress_cancel_and_graceful_shutdown() {
    let tmp = TempDir::new().unwrap();
    let metrics = Arc::new(AppMetrics::new());
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();
    let app = build_router_with_metrics(
        store.clone(),
        None,
        ServerConfig::default(),
        metrics.clone(),
    );

    // 1. Async re-embed returns 202 Accepted + Location and reaches succeeded
    let reembed_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/reembed?async=true")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{\"batch_size\":32}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reembed_res.status(), StatusCode::ACCEPTED);
    let loc = reembed_res
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let queued_job: serde_json::Value =
        serde_json::from_slice(&reembed_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let job_id = queued_job["id"].as_str().unwrap().to_string();
    assert_eq!(loc, format!("/api/jobs/{job_id}"));

    let done_reembed = poll_job_until_terminal(&app, &job_id).await;
    assert_eq!(done_reembed["status"], "succeeded");
    assert_eq!(done_reembed["progress"]["percent"], 100);
    assert_eq!(done_reembed["result"]["series_reembedded"], 4);

    // Cancelling already-finished job returns 409 Conflict
    let conflict_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/jobs/{job_id}/cancel"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(conflict_res.status(), StatusCode::CONFLICT);

    // 2. Async compaction succeeds + Prometheus tracks job metrics
    let compact_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/compact?async=true")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{\"retain_versions\":1}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(compact_res.status(), StatusCode::ACCEPTED);
    let queued_compact: serde_json::Value =
        serde_json::from_slice(&compact_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let compact_id = queued_compact["id"].as_str().unwrap();
    let done_compact = poll_job_until_terminal(&app, compact_id).await;
    assert_eq!(done_compact["status"], "succeeded");

    let list_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/jobs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_res.status(), StatusCode::OK);
    let list_json: serde_json::Value =
        serde_json::from_slice(&list_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(list_json["jobs"].as_array().unwrap().len() >= 2);

    // 3. Cooperative cancellation aborts SlowTestEmbedder before committing Lance versions
    let slow_store = Arc::new(DicomLanceStore::new(tmp.path()).with_embedder(Arc::new(
        SlowTestEmbedder {
            inner: LocalMultimodalEmbedder,
            delay: std::time::Duration::from_millis(25),
        },
    )));
    let before_cancel_stats = slow_store.get_stats().await.unwrap();
    let slow_app = build_router_with_metrics(
        slow_store.clone(),
        None,
        ServerConfig::default(),
        metrics.clone(),
    );

    let slow_start = slow_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/reembed?async=true")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{\"batch_size\":4}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(slow_start.status(), StatusCode::ACCEPTED);
    let slow_job: serde_json::Value =
        serde_json::from_slice(&slow_start.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let slow_id = slow_job["id"].as_str().unwrap().to_string();

    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    let cancel_res = slow_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/jobs/{slow_id}/cancel"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancel_res.status(), StatusCode::OK);

    let cancelled_job = poll_job_until_terminal(&slow_app, &slow_id).await;
    assert_eq!(cancelled_job["status"], "cancelled");

    let after_cancel_stats = slow_store.get_stats().await.unwrap();
    assert_eq!(
        after_cancel_stats.series_dataset.version,
        before_cancel_stats.series_dataset.version
    );
    assert_eq!(
        after_cancel_stats.frames_dataset.version,
        before_cancel_stats.frames_dataset.version
    );

    let prom_res = slow_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let prom_text = String::from_utf8(
        prom_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(prom_text.contains("tomo_jobs_active 0"));
    assert!(prom_text.contains("tomo_jobs_total{kind=\"reembed\",status=\"succeeded\"} 1"));
    assert!(prom_text.contains("tomo_jobs_total{kind=\"compact\",status=\"succeeded\"} 1"));
    assert!(prom_text.contains("tomo_jobs_total{kind=\"reembed\",status=\"cancelled\"} 1"));

    // 4. Graceful DIMSE SCP shutdown test
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dimse_addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let dimse_handle = tokio::spawn(serve_dimse_scp_with_shutdown(
        listener,
        store,
        DimseConfig::default(),
        metrics,
        shutdown_rx,
    ));

    let echo_status = send_c_echo(dimse_addr, "TESTSCU", "TOMO")
        .await
        .unwrap();
    assert_eq!(echo_status, 0x0000);

    let _ = shutdown_tx.send(true);
    let joined = tokio::time::timeout(std::time::Duration::from_secs(3), dimse_handle)
        .await
        .expect("DIMSE server exited promptly on shutdown")
        .unwrap();
    assert!(joined.is_ok());
}


#[tokio::test]
async fn test_v08_cohort_tagging_search_export_and_legacy_evolution() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();
    let app = build_router(store.clone(), None);

    // 1. PUT cohort tags on Chest CT series (normalized, sorted, deduplicated)
    let put_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/tags"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"tags":["Lung-RADS-4B","baseline","baseline"]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);
    let put_json: serde_json::Value =
        serde_json::from_slice(&put_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        put_json["cohort_tags"],
        serde_json::json!(["baseline", "lung-rads-4b"])
    );

    // Invalid tag rejected (400) and unknown series rejected (404)
    let bad_tag_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/tags"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"tags":["invalid tag!"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_tag_res.status(), StatusCode::BAD_REQUEST);

    let missing_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/1.2.3.9999/tags"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"tags":["baseline"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_res.status(), StatusCode::NOT_FOUND);

    // 2. /api/stats exposes sorted unique available_tags
    let stats_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stats_res.status(), StatusCode::OK);
    let stats_json: serde_json::Value =
        serde_json::from_slice(&stats_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        stats_json["available_tags"],
        serde_json::json!(["baseline", "lung-rads-4b"])
    );

    // 3. /api/search?tag=... matches exact token only (no partial prefix false positives)
    let exact_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?tag=LUNG-RADS-4B")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(exact_res.status(), StatusCode::OK);
    let exact_json: serde_json::Value =
        serde_json::from_slice(&exact_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let studies = exact_json["studies"].as_array().unwrap();
    assert_eq!(studies.len(), 1);
    assert_eq!(studies[0]["study_instance_uid"], CT_STUDY_UID);
    assert_eq!(
        studies[0]["series"][0]["cohort_tags"],
        serde_json::json!(["baseline", "lung-rads-4b"])
    );

    let prefix_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?tag=lung")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prefix_res.status(), StatusCode::OK);
    let prefix_json: serde_json::Value =
        serde_json::from_slice(&prefix_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert!(prefix_json["studies"].as_array().unwrap().is_empty());

    // 4. Cohort export (/api/export/series?tag=...) includes cohort_tags in CSV & JSON
    let csv_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/export/series?tag=baseline&format=csv")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(csv_res.status(), StatusCode::OK);
    let csv_text = String::from_utf8(
        csv_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let records = parse_csv_records_rfc4180(&csv_text);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].len(), 23);
    assert_eq!(records[0][22], "cohort_tags");
    assert_eq!(records[1][22], "baseline;lung-rads-4b");

    let json_export_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/export/series?tag=lung-rads-4b&format=json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(json_export_res.status(), StatusCode::OK);
    let exported_rows: serde_json::Value = serde_json::from_slice(
        &json_export_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(exported_rows.as_array().unwrap().len(), 1);
    assert_eq!(
        exported_rows[0]["cohort_tags"],
        serde_json::json!(["baseline", "lung-rads-4b"])
    );

    // 5. Re-ingesting DICOM phantoms preserves existing curated cohort_tags
    seed_phantoms_into_store(&store).await.unwrap();
    let preserved = store
        .get_series_summary(CT_STUDY_UID, CT_SERIES_UID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(preserved.cohort_tags, vec!["baseline", "lung-rads-4b"]);

    // 6. Legacy dataset evolution: drop cohort_tags, verify safe read/search + automatic column restore on PUT
    drop(app);
    drop(store);
    let series_uri = tmp.path().join("lance").join("dicom_series.lance");
    let mut legacy_series = lance::Dataset::open(series_uri.to_str().unwrap())
        .await
        .unwrap();
    legacy_series.drop_columns(&["cohort_tags"]).await.unwrap();

    let reopened_store = Arc::new(DicomLanceStore::new(tmp.path()));
    let reopened_app = build_router(reopened_store.clone(), None);
    let legacy_stats = reopened_store.get_stats().await.unwrap();
    assert!(legacy_stats.available_tags.is_empty());

    let legacy_search = reopened_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?tag=baseline")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(legacy_search.status(), StatusCode::OK);
    let legacy_search_json: serde_json::Value = serde_json::from_slice(
        &legacy_search
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert!(legacy_search_json["studies"].as_array().unwrap().is_empty());

    let evolve_put = reopened_app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/studies/{MR_STUDY_UID}/series/{MR_SERIES_UID}/tags"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"tags":["neuro-followup"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(evolve_put.status(), StatusCode::OK);
    let mr_summary = reopened_store
        .get_series_summary(MR_STUDY_UID, MR_SERIES_UID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mr_summary.cohort_tags, vec!["neuro-followup"]);
}


#[tokio::test]
async fn test_v09_bulk_cohort_tagging_single_commit_and_validation() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();
    let app = build_router(store.clone(), None);

    let stats_before_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stats_before_res.status(), StatusCode::OK);
    let stats_before: serde_json::Value = serde_json::from_slice(
        &stats_before_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    let v_series_before = stats_before["series_dataset"]["version"].as_u64().unwrap();
    let v_frames_before = stats_before["frames_dataset"]["version"].as_u64().unwrap();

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
    let search_json: serde_json::Value =
        serde_json::from_slice(&search_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let mut targets = Vec::new();
    for study in search_json["studies"].as_array().unwrap() {
        for series in study["series"].as_array().unwrap() {
            targets.push(serde_json::json!({
                "study_instance_uid": series["study_instance_uid"],
                "series_instance_uid": series["series_instance_uid"],
            }));
        }
    }
    let seeded_series_count = targets.len();
    assert!(seeded_series_count >= 3);

    // Include one nonexistent series to verify partial-missing reporting
    let mut targets_with_missing = targets.clone();
    targets_with_missing.push(serde_json::json!({
        "study_instance_uid": "1.2.999.1",
        "series_instance_uid": "1.2.999.1.1",
    }));

    // 1. Bulk add tags across all N series in one constant column-rewrite operation
    let bulk_payload = serde_json::json!({
        "series": targets_with_missing,
        "add_tags": ["Pneumo-Cohort", "train_batch_1"]
    });
    let bulk_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tags/bulk")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(bulk_payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bulk_res.status(), StatusCode::OK);
    let bulk_report: serde_json::Value =
        serde_json::from_slice(&bulk_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(bulk_report["series_matched"], seeded_series_count);
    assert_eq!(bulk_report["series_updated"], seeded_series_count);
    assert_eq!(bulk_report["series_missing"], 1);
    assert_eq!(
        bulk_report["added_tags"],
        serde_json::json!(["pneumo-cohort", "train_batch_1"])
    );
    assert_eq!(bulk_report["removed_tags"], serde_json::json!([]));
    let v_series_after = bulk_report["series_version"].as_u64().unwrap();
    assert!(v_series_after > v_series_before);
    assert!(
        v_series_after - v_series_before <= 2,
        "bulk tag update across {seeded_series_count} series used {} versions",
        v_series_after - v_series_before
    );

    let stats_after_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stats")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let stats_after: serde_json::Value = serde_json::from_slice(
        &stats_after_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(stats_after["frames_dataset"]["version"], v_frames_before);
    assert_eq!(stats_after["series_dataset"]["version"], v_series_after);

    // 2. Idempotent repeat performs 0 commits (series_updated == 0, series_version unchanged)
    let noop_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tags/bulk")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(bulk_payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(noop_res.status(), StatusCode::OK);
    let noop_report: serde_json::Value =
        serde_json::from_slice(&noop_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(noop_report["series_updated"], 0);
    assert_eq!(noop_report["series_version"], v_series_after);

    // 3. Combined add_tags + remove_tags delta across CT + MR series
    let delta_payload = serde_json::json!({
        "series": [
            { "study_instance_uid": CT_STUDY_UID, "series_instance_uid": CT_SERIES_UID },
            { "study_instance_uid": MR_STUDY_UID, "series_instance_uid": MR_SERIES_UID },
        ],
        "add_tags": ["validated"],
        "remove_tags": ["train_batch_1"],
    });
    let delta_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tags/bulk")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(delta_payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(delta_res.status(), StatusCode::OK);
    let delta_report: serde_json::Value =
        serde_json::from_slice(&delta_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(delta_report["series_matched"], 2);
    assert_eq!(delta_report["series_updated"], 2);
    assert_eq!(delta_report["series_missing"], 0);

    let validated_search = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?tag=validated")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(validated_search.status(), StatusCode::OK);
    let validated_json: serde_json::Value = serde_json::from_slice(
        &validated_search
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(validated_json["studies"].as_array().unwrap().len(), 2);

    let csv_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/export/series?tag=validated&format=csv")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(csv_res.status(), StatusCode::OK);
    let csv_text = String::from_utf8(
        csv_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let records = parse_csv_records_rfc4180(&csv_text);
    assert_eq!(records.len(), 3);
    assert!(records
        .iter()
        .skip(1)
        .all(|r| r[22] == "pneumo-cohort;validated"));

    // 4. Validation errors return 400 BAD_REQUEST and never partially mutate
    for invalid_body in [
        serde_json::json!({ "series": [], "add_tags": ["a"] }),
        serde_json::json!({ "series": targets }),
        serde_json::json!({ "series": targets, "add_tags": ["Dup"], "remove_tags": ["dup"] }),
        serde_json::json!({ "series": targets, "add_tags": ["bad tag!"] }),
    ] {
        let bad_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tags/bulk")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(invalid_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_res.status(), StatusCode::BAD_REQUEST);
    }

    // 5. Per-series 32-tag cap failure rejects the whole batch before touching MR
    let thirty_two_tags: Vec<String> = (0..32).map(|i| format!("cap-{i:02}")).collect();
    store
        .update_series_tags(CT_STUDY_UID, CT_SERIES_UID, &thirty_two_tags)
        .await
        .unwrap();
    let mr_before = store
        .get_series_summary(MR_STUDY_UID, MR_SERIES_UID)
        .await
        .unwrap()
        .unwrap();

    let overflow_payload = serde_json::json!({
        "series": [
            { "study_instance_uid": MR_STUDY_UID, "series_instance_uid": MR_SERIES_UID },
            { "study_instance_uid": CT_STUDY_UID, "series_instance_uid": CT_SERIES_UID },
        ],
        "add_tags": ["overflow-tag"],
    });
    let overflow_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tags/bulk")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(overflow_payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(overflow_res.status(), StatusCode::BAD_REQUEST);
    let mr_after = store
        .get_series_summary(MR_STUDY_UID, MR_SERIES_UID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mr_after.cohort_tags, mr_before.cohort_tags);
}


#[tokio::test]
async fn test_v010_retention_policy_dry_run_tag_protection_and_apply() {
    let dir = tempfile::tempdir().unwrap();
    let audit_path = dir.path().join("retention-audit.ndjson");
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    // Protect Chest CT (study date 20261115) with tag "validated"; leave Brain MR (20261118) untagged
    store
        .update_series_tags(CT_STUDY_UID, CT_SERIES_UID, &["validated".to_string()])
        .await
        .unwrap();

    let metrics = Arc::new(AppMetrics::new());
    let audit = Arc::new(tomo::audit::AuditSink::open(&audit_path).unwrap());
    let cfg = ServerConfig {
        audit_log_path: Some(audit_path.clone()),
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

    // 1. Dry-run with cutoff 20270101 & exclude_tags=["validated"] selects ONLY Brain MR and spares Chest CT
    let dry_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/retention")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"older_than_date":"2027-01-01","exclude_tags":["Validated"],"dry_run":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dry_res.status(), StatusCode::OK);
    let dry_json: serde_json::Value =
        serde_json::from_slice(&dry_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(dry_json["dry_run"], true);
    assert_eq!(dry_json["cutoff_date"], "20270101");
    assert_eq!(dry_json["matched_studies"], 1);
    assert_eq!(dry_json["protected_by_tags"], 1);
    assert_eq!(dry_json["deleted_studies"], 0);
    assert_eq!(
        dry_json["candidates"][0]["study_instance_uid"],
        MR_STUDY_UID
    );
    assert_eq!(store.get_stats().await.unwrap().series_dataset.row_count, 4);

    // 2. Apply retention with compact_after=true deletes Brain MR and preserves tagged Chest CT
    let apply_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/retention")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"older_than_date":"2027-01-01","exclude_tags":["validated"],"dry_run":false,"compact_after":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(apply_res.status(), StatusCode::OK);
    let apply_json: serde_json::Value =
        serde_json::from_slice(&apply_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(apply_json["dry_run"], false);
    assert_eq!(apply_json["matched_studies"], 1);
    assert_eq!(apply_json["protected_by_tags"], 1);
    assert_eq!(apply_json["deleted_studies"], 1);
    assert_eq!(apply_json["deleted_frames"], MR_SLICES);
    assert_eq!(apply_json["compacted"], true);

    assert!(store
        .get_series_summary(MR_STUDY_UID, MR_SERIES_UID)
        .await
        .unwrap()
        .is_none());
    assert!(store
        .get_series_summary(CT_STUDY_UID, CT_SERIES_UID)
        .await
        .unwrap()
        .is_some());

    let audit_report = audit.read_tail_and_verify(20);
    assert!(audit_report.chain_valid, "{:?}", audit_report.error);
    assert!(audit_report
        .entries
        .iter()
        .any(|e| e.event == "retention_policy_run" && e.outcome == "ok"));

    let metrics_res = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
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
    assert!(metrics_text.contains(r#"tomo_retention_runs_total{mode="dry_run"} 1"#));
    assert!(metrics_text.contains(r#"tomo_retention_runs_total{mode="apply"} 1"#));
}


#[tokio::test]
async fn test_v013_embedded_datafusion_sql_query_and_formats() {
    use tomo::sql::{execute_lance_sql, format_batches, QueryFormat, QueryOptions};

    let dir = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    let dataset_uri = dir.path().to_string_lossy().to_string();
    let opts = QueryOptions {
        dataset_uri: dataset_uri.clone(),
        format: QueryFormat::Json,
        series_version: None,
        frames_version: None,
    };

    // 1. Multi-table JOIN across dicom_series + dicom_frames (zero blob projection)
    let join_sql = "\
        SELECT s.modality, COUNT(f.sop_instance_uid) AS frames, \
               MIN(f.ipp_z) AS z_min, MAX(f.ipp_z) AS z_max \
        FROM dicom_series s \
        JOIN dicom_frames f USING (study_instance_uid, series_instance_uid) \
        GROUP BY s.modality \
        ORDER BY s.modality";
    let batches = execute_lance_sql(join_sql, &opts).await.unwrap();

    let json_out = format_batches(&batches, QueryFormat::Json).unwrap();
    let rows: Vec<serde_json::Value> = serde_json::from_str(&json_out).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["modality"], "CT");
    assert_eq!(rows[0]["frames"], 64);
    assert_eq!(rows[1]["modality"], "MR");
    assert_eq!(rows[1]["frames"], 48);
    assert_eq!(rows[2]["modality"], "SEG");
    assert_eq!(rows[2]["frames"], 16);

    let ndjson_out = format_batches(&batches, QueryFormat::Ndjson).unwrap();
    assert_eq!(ndjson_out.lines().count(), 3);

    let csv_out = format_batches(&batches, QueryFormat::Csv).unwrap();
    assert!(csv_out.starts_with("modality,frames,z_min,z_max\n"));

    let table_out = format_batches(&batches, QueryFormat::Table).unwrap();
    assert!(table_out.contains("(3 rows)"));

    // 2. Time-travel query pinned to snapshot version 1
    let versions = store.list_dataset_versions().await.unwrap();
    let v1_opts = QueryOptions {
        dataset_uri,
        format: QueryFormat::Json,
        series_version: Some(versions.series.first().unwrap().version),
        frames_version: Some(versions.frames.first().unwrap().version),
    };
    let v1_batches = execute_lance_sql("SELECT COUNT(*) AS series_cnt FROM dicom_series", &v1_opts)
        .await
        .unwrap();
    let v1_json: Vec<serde_json::Value> =
        serde_json::from_str(&format_batches(&v1_batches, QueryFormat::Json).unwrap()).unwrap();
    assert_eq!(v1_json[0]["series_cnt"], 4);

    // 3. Read-only enforcement rejects DDL / DML / stacked statements
    for bad in [
        "DROP TABLE dicom_series",
        "DELETE FROM dicom_series",
        "SELECT 1; SELECT 2",
    ] {
        assert!(execute_lance_sql(bad, &opts).await.is_err());
    }
}


#[tokio::test]
async fn test_v014_api_sql_query_truncation_csv_rbac_and_guards() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    let cfg = ServerConfig {
        read_tokens: vec!["sql-read-tok".to_string()],
        ..ServerConfig::default()
    };
    let app = build_router_with_config(store, None, cfg);

    // 1. Unauthenticated POST /api/sql -> 401
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sql")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"sql":"SELECT COUNT(*) AS cnt FROM dicom_series"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Read-token JOIN across dicom_series + dicom_frames -> 200
    let join_sql = "SELECT s.modality, COUNT(f.sop_instance_uid) AS frames FROM dicom_series s JOIN dicom_frames f USING (study_instance_uid, series_instance_uid) GROUP BY s.modality ORDER BY s.modality";
    let ok_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sql")
                .header(header::AUTHORIZATION, "Bearer sql-read-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "sql": join_sql }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_bytes = ok_resp.into_body().collect().await.unwrap().to_bytes();
    let ok_json: serde_json::Value = serde_json::from_slice(&ok_bytes).unwrap();
    assert_eq!(ok_json["row_count"], 3);
    assert_eq!(ok_json["truncated"], false);
    assert_eq!(ok_json["rows"][0], serde_json::json!(["CT", 64]));
    assert_eq!(ok_json["rows"][1], serde_json::json!(["MR", 48]));
    assert_eq!(ok_json["rows"][2], serde_json::json!(["SEG", 16]));

    // 3. max_rows caps result and flags truncated=true
    let capped_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sql")
                .header(header::AUTHORIZATION, "Bearer sql-read-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "sql": "SELECT sop_instance_uid FROM dicom_frames",
                        "max_rows": 2
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(capped_resp.status(), StatusCode::OK);
    let capped_bytes = capped_resp.into_body().collect().await.unwrap().to_bytes();
    let capped_json: serde_json::Value = serde_json::from_slice(&capped_bytes).unwrap();
    assert_eq!(capped_json["row_count"], 2);
    assert_eq!(capped_json["truncated"], true);

    // 4. Binary and embedding vectors project compact placeholders
    let blob_vec_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sql")
                .header(header::AUTHORIZATION, "Bearer sql-read-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"sql":"SELECT thumbnail_png, series_embedding FROM dicom_series WHERE modality = 'CT' LIMIT 1"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blob_vec_resp.status(), StatusCode::OK);
    let bv_bytes = blob_vec_resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let bv_json: serde_json::Value = serde_json::from_slice(&bv_bytes).unwrap();
    assert!(bv_json["rows"][0][0]
        .as_str()
        .unwrap()
        .starts_with("<binary "));
    assert_eq!(bv_json["rows"][0][1], "<vector[768]>");

    // 5. CSV output format
    let csv_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/sql")
                .header(header::AUTHORIZATION, "Bearer sql-read-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"sql":"SELECT modality, frame_count FROM dicom_series ORDER BY modality","format":"csv"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(csv_resp.status(), StatusCode::OK);
    assert!(csv_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/csv"));
    let csv_text = String::from_utf8(
        csv_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(csv_text.starts_with("modality,frame_count\n"));
    assert!(csv_text.contains("CT,64\n"));

    // 6. Read-only guard rejects DML/DDL/multi-statement and invalid format -> 400
    for bad_body in [
        r#"{"sql":"DROP TABLE dicom_series"}"#,
        r#"{"sql":"SELECT 1; SELECT 2"}"#,
        r#"{"sql":"SELECT 1","format":"parquet"}"#,
    ] {
        let bad_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/sql")
                    .header(header::AUTHORIZATION, "Bearer sql-read-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(bad_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
    }

    // 7. OpenAPI advertises POST /api/sql
    let openapi_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/openapi.json")
                .header(header::AUTHORIZATION, "Bearer sql-read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(openapi_resp.status(), StatusCode::OK);
    let openapi_bytes = openapi_resp.into_body().collect().await.unwrap().to_bytes();
    let openapi_json: serde_json::Value = serde_json::from_slice(&openapi_bytes).unwrap();
    assert!(openapi_json["paths"]["/api/sql"]["post"].is_object());
}


#[tokio::test]
async fn test_parquet_cohort_export_and_live_sse_events() {
    let temp_dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(temp_dir.path().to_path_buf()));
    seed_phantoms_into_store(&store).await.unwrap();

    let metrics = Arc::new(AppMetrics::new());
    let cfg = ServerConfig {
        read_tokens: vec!["sse-read".to_string()],
        annotate_tokens: vec!["sse-ann".to_string()],
        ..ServerConfig::default()
    };
    let app = build_router_with_metrics(store, None, cfg, Arc::clone(&metrics));

    // 1. Export series & frames as Apache Parquet (?format=parquet and Accept header)
    let pq_series_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/export/series?format=parquet")
                .header(header::AUTHORIZATION, "Bearer sse-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pq_series_res.status(), StatusCode::OK);
    assert_eq!(
        pq_series_res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        "application/vnd.apache.parquet"
    );
    let pq_series_bytes = pq_series_res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&pq_series_bytes[..4], b"PAR1");
    let series_reader = ParquetRecordBatchReaderBuilder::try_new(pq_series_bytes)
        .unwrap()
        .build()
        .unwrap();
    let series_rows: usize = series_reader
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .iter()
        .map(|b| b.num_rows())
        .sum();
    assert_eq!(series_rows, 4);

    let pq_frames_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/export/frames?limit=10")
                .header(header::AUTHORIZATION, "Bearer sse-read")
                .header(header::ACCEPT, "application/vnd.apache.parquet")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pq_frames_res.status(), StatusCode::OK);
    let pq_frames_bytes = pq_frames_res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&pq_frames_bytes[..4], b"PAR1");
    let frames_reader = ParquetRecordBatchReaderBuilder::try_new(pq_frames_bytes)
        .unwrap()
        .build()
        .unwrap();
    let frames_rows: usize = frames_reader
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .iter()
        .map(|b| b.num_rows())
        .sum();
    assert_eq!(frames_rows, 10);

    // 2. Unauthenticated SSE /api/events returns 401
    let unauth_sse = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_sse.status(), StatusCode::UNAUTHORIZED);

    // 3. Authenticated live SSE stream over TCP receives connected + live mutation event
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let sse_resp = client
        .get(format!("http://{addr}/api/events"))
        .header("Authorization", "Bearer sse-read")
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), reqwest::StatusCode::OK);
    let mut sse_resp = sse_resp;

    // First chunk is immediate `event: connected`
    let first_chunk = tokio::time::timeout(std::time::Duration::from_secs(5), sse_resp.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let first_text = String::from_utf8_lossy(&first_chunk);
    assert!(
        first_text.contains("event: connected"),
        "expected connected SSE frame, got: {first_text}"
    );

    // Trigger cohort tag mutation and assert SSE client receives `event: tags.updated`
    let tag_res = client
        .put(format!(
            "http://{addr}/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/tags"
        ))
        .header("Authorization", "Bearer sse-ann")
        .json(&serde_json::json!({ "tags": ["sse-live"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(tag_res.status(), reqwest::StatusCode::OK);

    let second_chunk = tokio::time::timeout(std::time::Duration::from_secs(5), sse_resp.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let second_text = String::from_utf8_lossy(&second_chunk);
    assert!(
        second_text.contains("event: tags.updated") && second_text.contains("sse-live"),
        "expected tags.updated SSE frame, got: {second_text}"
    );

    // Check active SSE gauge before & after drop + metrics counter
    let metrics_mid = client
        .get(format!("http://{addr}/metrics"))
        .header("Authorization", "Bearer sse-read")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_mid.contains("tomo_sse_clients_active 1"));
    assert!(metrics_mid.contains("tomo_sse_events_sent_total 1"));

    drop(sse_resp);
    server_handle.abort();
}


#[tokio::test]
async fn test_v017_arrow_ipc_export_and_saved_sql_queries() {
    use std::io::Cursor;

    let dir = tempfile::tempdir().unwrap();
    let store_arc = Arc::new(DicomLanceStore::new(dir.path().to_path_buf()));
    seed_phantoms_into_store(&store_arc).await.unwrap();

    let cfg = ServerConfig {
        read_tokens: vec!["t3-read".to_string()],
        annotate_tokens: vec!["t3-ann".to_string()],
        admin_tokens: vec!["t3-admin".to_string()],
        ..Default::default()
    };
    let app = build_router_with_config(store_arc.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 1. Apache Arrow IPC export (?format=arrow, ?format=ipc, and Accept header)
    let arrow_series = client
        .get(format!("http://{addr}/api/export/series?format=arrow"))
        .header("Authorization", "Bearer t3-read")
        .send()
        .await
        .unwrap();
    assert_eq!(arrow_series.status(), reqwest::StatusCode::OK);
    assert_eq!(
        arrow_series
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "application/vnd.apache.arrow.file"
    );
    assert!(arrow_series
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .contains(".arrow"));
    let s_bytes = arrow_series.bytes().await.unwrap();
    assert!(s_bytes.starts_with(b"ARROW1"));
    let s_reader =
        arrow_ipc::reader::FileReader::try_new(Cursor::new(s_bytes.as_ref()), None).unwrap();
    let s_batches: Vec<arrow_array::RecordBatch> =
        s_reader.collect::<Result<Vec<_>, _>>().unwrap();
    let total_series: usize = s_batches.iter().map(|b| b.num_rows()).sum();
    assert!(total_series >= 2);

    let arrow_frames = client
        .get(format!("http://{addr}/api/export/frames?format=ipc"))
        .header("Authorization", "Bearer t3-read")
        .send()
        .await
        .unwrap();
    assert_eq!(arrow_frames.status(), reqwest::StatusCode::OK);
    let f_bytes = arrow_frames.bytes().await.unwrap();
    assert!(f_bytes.starts_with(b"ARROW1"));
    let f_reader =
        arrow_ipc::reader::FileReader::try_new(Cursor::new(f_bytes.as_ref()), None).unwrap();
    let f_batches: Vec<arrow_array::RecordBatch> =
        f_reader.collect::<Result<Vec<_>, _>>().unwrap();
    let total_frames: usize = f_batches.iter().map(|b| b.num_rows()).sum();
    assert!(total_frames >= 2);

    let accept_arrow = client
        .get(format!("http://{addr}/api/export/series"))
        .header("Authorization", "Bearer t3-read")
        .header(header::ACCEPT, "application/vnd.apache.arrow.file")
        .send()
        .await
        .unwrap();
    assert_eq!(accept_arrow.status(), reqwest::StatusCode::OK);
    assert_eq!(
        accept_arrow
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "application/vnd.apache.arrow.file"
    );

    // 2. Durable Saved SQL RBAC, read-only guard, persistence, and delete
    let forbid_post = client
        .post(format!("http://{addr}/api/sql/saved"))
        .header("Authorization", "Bearer t3-read")
        .json(&serde_json::json!({
            "name": "Denied",
            "sql": "SELECT COUNT(*) FROM dicom_series"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(forbid_post.status(), reqwest::StatusCode::FORBIDDEN);

    let bad_sql = client
        .post(format!("http://{addr}/api/sql/saved"))
        .header("Authorization", "Bearer t3-ann")
        .json(&serde_json::json!({
            "name": "Mutate",
            "sql": "DELETE FROM dicom_series"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_sql.status(), reqwest::StatusCode::BAD_REQUEST);

    let create_sql = client
        .post(format!("http://{addr}/api/sql/saved"))
        .header("Authorization", "Bearer t3-ann")
        .json(&serde_json::json!({
            "name": "CT Series Inventory",
            "description": "Count CT series",
            "sql": "SELECT modality, COUNT(*) AS cnt FROM dicom_series GROUP BY modality;"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_sql.status(), reqwest::StatusCode::CREATED);
    let created_json: serde_json::Value = create_sql.json().await.unwrap();
    let saved_id = created_json["id"].as_str().unwrap().to_string();
    assert_eq!(created_json["name"], "CT Series Inventory");
    assert_eq!(
        created_json["sql"],
        "SELECT modality, COUNT(*) AS cnt FROM dicom_series GROUP BY modality"
    );

    let listed: serde_json::Value = client
        .get(format!("http://{addr}/api/sql/saved"))
        .header("Authorization", "Bearer t3-read")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(listed["queries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|q| q["id"] == saved_id));

    // Verify durable disk persistence file
    let persisted_path = dir.path().join("saved_sql_queries.json");
    let reloaded = tomo::sql::SavedSqlStore::new(Some(persisted_path)).unwrap();
    assert!(reloaded.list().iter().any(|q| q.id == saved_id));

    // Annotate role cannot delete (Admin required)
    let forbid_del = client
        .delete(format!("http://{addr}/api/sql/saved/{saved_id}"))
        .header("Authorization", "Bearer t3-ann")
        .send()
        .await
        .unwrap();
    assert_eq!(forbid_del.status(), reqwest::StatusCode::FORBIDDEN);

    let admin_del = client
        .delete(format!("http://{addr}/api/sql/saved/{saved_id}"))
        .header("Authorization", "Bearer t3-admin")
        .send()
        .await
        .unwrap();
    assert_eq!(admin_del.status(), reqwest::StatusCode::OK);

    let openapi: serde_json::Value = client
        .get(format!("http://{addr}/api/openapi.json"))
        .header("Authorization", "Bearer t3-read")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(openapi["paths"]["/api/sql/saved"].is_object());
    assert!(openapi["paths"]["/api/sql/saved/{id}"].is_object());

    server_handle.abort();
}
