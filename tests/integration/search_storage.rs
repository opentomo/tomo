use super::common::*;


#[tokio::test]
async fn hybrid_vector_search_similar_slices_and_dataset_cache() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let report = seed_phantoms_into_store(&store).await.unwrap();
    assert_eq!(report.series_ingested, 4);
    assert_eq!(
        report.frames_ingested,
        CT_SLICES + MR_SLICES + CT_SEG_FRAMES
    );

    let app = build_router(store.clone(), None);

    // 1. Subword vector recall: "nodular" has zero exact BM25 token match for "nodule",
    // yet 768-d multimodal char-4gram embeddings recall Chest CT / Lung-RADS SR.
    for mode in ["vector", "hybrid"] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/search?q=nodular&mode={mode}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["mode"], mode);
        let studies = body["studies"].as_array().unwrap();
        assert!(
            !studies.is_empty(),
            "expected non-empty {mode} results for subword query"
        );
        assert_eq!(studies[0]["patient_name"], "Rivera^Elena");
    }

    // Explicit BM25 mode returns only BM25 keyword matches
    let bm25_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?q=spiculated&mode=bm25")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bm25_res.status(), StatusCode::OK);
    let bm25_body: serde_json::Value =
        serde_json::from_slice(&bm25_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(bm25_body["mode"], "bm25");
    assert_eq!(bm25_body["studies"][0]["patient_name"], "Rivera^Elena");

    // 2. Find Similar Slices via 768-d Cosine KNN on Chest CT nodule slice 23
    let nodule_sop = format!("{CT_SERIES_UID}.23");
    let sim_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{nodule_sop}/frames/1/similar?limit=5"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sim_res.status(), StatusCode::OK);
    let sim_json: serde_json::Value =
        serde_json::from_slice(&sim_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let hits = sim_json["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 5);
    for hit in hits {
        assert_eq!(hit["series_instance_uid"], CT_SERIES_UID);
        assert_ne!(hit["sop_instance_uid"], nodule_sop);
        let sim = hit["similarity"].as_f64().unwrap();
        assert!(
            sim > 0.85,
            "expected high intra-series cosine similarity, got {sim}"
        );
        let inst = hit["instance_number"].as_i64().unwrap();
        assert!(
            (inst - 23).abs() <= 6,
            "expected close axial neighbor near slice 23, got slice {inst}"
        );
    }

    // 3. Verify dataset handle caching increments hits and refreshes atomically after ingest
    let (s_before, f_before) = store.cache_hits();
    let _ = store
        .get_series_wado_metadata(CT_STUDY_UID, CT_SERIES_UID)
        .await
        .unwrap();
    let _ = store
        .read_frame_blobs(CT_STUDY_UID, CT_SERIES_UID, &nodule_sop, &[1], None)
        .await
        .unwrap();
    let _ = store.get_stats().await.unwrap();
    let (s_after, f_after) = store.cache_hits();
    assert!(s_after > s_before, "expected series cache hit increment");
    assert!(f_after > f_before, "expected frames cache hit increment");

    let stats_v1 = store.get_stats().await.unwrap();
    assert_eq!(stats_v1.embedder, "local-multimodal-768");
    let _ = seed_phantoms_into_store(&store).await.unwrap();
    let stats_v2 = store.get_stats().await.unwrap();
    assert!(stats_v2.series_dataset.version > stats_v1.series_dataset.version);
    assert!(stats_v2.frames_dataset.version > stats_v1.frames_dataset.version);

    store.invalidate_cache().await;
    let stats_reopened = store.get_stats().await.unwrap();
    assert_eq!(
        stats_reopened.series_dataset.version,
        stats_v2.series_dataset.version
    );

    let inv_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/cache/invalidate")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inv_res.status(), StatusCode::OK);
    let inv_stats: StoreStats =
        serde_json::from_slice(&inv_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        inv_stats.series_dataset.version,
        stats_v2.series_dataset.version
    );

    // 4. Verify HttpEmbedder against an ephemeral OpenAI-compatible mock endpoint
    let mock_router = Router::new().route(
        "/v1/embeddings",
        post(
            |headers: axum::http::HeaderMap, Json(payload): Json<serde_json::Value>| async move {
                let auth = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                assert_eq!(auth, "Bearer test-api-key");
                assert_eq!(payload["model"], "biomed-clip-test");
                let mut vec = vec![0.0_f32; 64];
                vec[0] = 3.0;
                vec[1] = 4.0;
                Json(serde_json::json!({
                    "data": [{ "embedding": vec }]
                }))
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_handle = tokio::spawn(async move {
        axum::serve(listener, mock_router).await.unwrap();
    });

    let http_embedder = HttpEmbedder::new(
        format!("http://{addr}/v1/embeddings"),
        Some("test-api-key".to_string()),
        "biomed-clip-test".to_string(),
    );
    let emb = http_embedder.embed_text("pulmonary nodule").await.unwrap();
    assert_eq!(emb.len(), EMBEDDING_DIM as usize);
    let norm: f32 = emb.iter().map(|v| v * v).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() < 1e-4);
    assert!((emb[0] - 0.6).abs() < 1e-4);
    assert!((emb[1] - 0.8).abs() < 1e-4);
    srv_handle.abort();
}


#[tokio::test]
async fn remote_shared_memory_uri_end_to_end() {
    if cfg!(not(feature = "cloud-s3")) {
        let s3_err = parse_storage_root("s3://clinical-dicom-bucket/archive").unwrap_err();
        assert!(
            s3_err.to_string().contains("cloud-s3"),
            "expected helpful cloud-s3 build hint, got: {s3_err}"
        );
    }

    let remote_uri = "shared-memory://tomo-integration/v2-suite";
    let store = Arc::new(DicomLanceStore::from_uri(remote_uri).unwrap());
    assert!(store.local_root_dir().is_none());
    assert!(store.storage_root().is_remote());

    let report = seed_phantoms_into_store(&store).await.unwrap();
    assert_eq!(report.series_ingested, 4);
    assert_eq!(
        report.frames_ingested,
        CT_SLICES + MR_SLICES + CT_SEG_FRAMES
    );

    let stats = store.get_stats().await.unwrap();
    assert_eq!(stats.storage_uri, remote_uri);
    assert_eq!(stats.frames_dataset.storage_version, "2.2");
    assert_eq!(stats.blob_v2_kind_sample.as_deref(), Some("Packed"));

    let hybrid = store
        .search_series_with_mode(Some("ring-enhancing"), None, None, 10, SearchMode::Hybrid)
        .await
        .unwrap();
    assert_eq!(hybrid.len(), 1);
    assert_eq!(hybrid[0].patient_name, "Chen^Marcus");

    let nodule_sop = format!("{CT_SERIES_UID}.23");
    let blobs = store
        .read_frame_blobs(CT_STUDY_UID, CT_SERIES_UID, &nodule_sop, &[1], None)
        .await
        .unwrap();
    assert_eq!(blobs.len(), 1);
    assert_eq!(blobs[0].bytes.len(), CT_DIM * CT_DIM * 2);

    let sim_hits = store
        .find_similar_frames(CT_STUDY_UID, CT_SERIES_UID, &nodule_sop, 1, 4, true)
        .await
        .unwrap();
    assert_eq!(sim_hits.len(), 4);
    assert!(sim_hits
        .iter()
        .all(|h| h.series_instance_uid == CT_SERIES_UID));
}


#[tokio::test]
async fn delete_study_and_lance_compact_cleanup_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let app = build_router(store.clone(), None);

    seed_phantoms_into_store(&store).await.unwrap();

    // 1. Delete Chest CT study (3 series: CT + SR + SEG, 80 frames)
    let del_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/studies/{CT_STUDY_UID}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_res.status(), StatusCode::OK);
    let del_json: serde_json::Value =
        serde_json::from_slice(&del_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(del_json["study_instance_uid"], CT_STUDY_UID);
    assert_eq!(del_json["series_deleted"], 3);
    assert_eq!(del_json["frames_deleted"], CT_SLICES + CT_SEG_FRAMES);

    // Repeat delete returns 404 Not Found
    let repeat_del = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/studies/{CT_STUDY_UID}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(repeat_del.status(), StatusCode::NOT_FOUND);

    // Deleted study is absent from hybrid/FTS search immediately
    let sp_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?q=spiculated&mode=hybrid")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sp_res.status(), StatusCode::OK);
    let sp_json: serde_json::Value =
        serde_json::from_slice(&sp_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(sp_json["studies"].as_array().unwrap().len(), 0);

    // 2. Compact deleted fragments and prune old Lance versions + Blob V2 data files
    let compact_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/compact")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"retain_versions":1,"delete_unverified":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(compact_res.status(), StatusCode::OK);
    let compact_json: serde_json::Value =
        serde_json::from_slice(&compact_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(compact_json["series"]["row_count"], 1);
    assert_eq!(compact_json["frames"]["row_count"], MR_SLICES);
    assert!(
        compact_json["series"]["old_versions_removed"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(
        compact_json["frames"]["old_versions_removed"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(compact_json["series"]["fragment_count"].as_u64().unwrap() <= 1);
    assert!(compact_json["frames"]["fragment_count"].as_u64().unwrap() <= 1);

    // 3. Remaining MR study + Blob V2 Packed reads + Range + Hybrid search still work post-compaction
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
    assert_eq!(stats_json["frames_dataset"]["storage_version"], "2.2");
    assert_eq!(stats_json["blob_v2_kind_sample"], "Packed");

    let mr_search = store
        .search_series_with_mode(Some("ring-enhancing"), None, None, 10, SearchMode::Hybrid)
        .await
        .unwrap();
    assert_eq!(mr_search.len(), 1);
    assert_eq!(mr_search[0].study_instance_uid, MR_STUDY_UID);
    let mr_ser = &mr_search[0].series[0].series_instance_uid;

    let mr_manifest = store
        .get_series_frame_descriptors(MR_STUDY_UID, mr_ser)
        .await
        .unwrap();
    assert_eq!(mr_manifest.len(), MR_SLICES);
    let first_sop = &mr_manifest[0].sop_instance_uid;
    let range_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{MR_STUDY_UID}/series/{mr_ser}/instances/{first_sop}/frames/1"
                ))
                .header(header::RANGE, "bytes=0-63")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(range_res.status(), StatusCode::OK);
    let range_part = extract_multipart_part(
        &range_res.into_body().collect().await.unwrap().to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(range_part.len(), 64);

    // 4. Deleting the last study and compacting 0-row tables succeeds cleanly
    let del_last = app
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
    assert_eq!(del_last.status(), StatusCode::OK);

    let compact_empty = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/compact")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(compact_empty.status(), StatusCode::OK);
    let empty_json: serde_json::Value = serde_json::from_slice(
        &compact_empty
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(empty_json["series"]["row_count"], 0);
    assert_eq!(empty_json["frames"]["row_count"], 0);
}


#[test]
fn ivf_scaling_helpers_are_monotonic_and_bounded() {
    assert_eq!(compute_ivf_partitions(0, 4, 256), 4);
    assert_eq!(compute_ivf_partitions(256, 4, 256), 16);
    assert_eq!(compute_ivf_partitions(1024, 4, 256), 32);
    assert_eq!(compute_ivf_partitions(10_240, 4, 256), 101);
    assert_eq!(compute_ivf_partitions(200_000, 4, 256), 256);

    assert!(!should_use_ivf_pq(24_999));
    assert!(should_use_ivf_pq(25_000));

    assert!(compute_ivf_nprobes(500) <= compute_ivf_nprobes(20_000));
    assert!(compute_ivf_nprobes(20_000) <= compute_ivf_nprobes(80_000));
}


#[tokio::test]
async fn incremental_multi_batch_ingest_optimizes_indexes_and_preserves_knn() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));

    let make_batch = |study_idx: usize, count: usize| -> IngestedSeries {
        let study_uid = format!("1.2.826.0.1.3680043.10.5432.99{study_idx:02}");
        let series_uid = format!("{study_uid}.1");
        let mut frames = Vec::with_capacity(count);
        for z in 0..count {
            let mut emb = vec![0.0_f32; EMBEDDING_DIM as usize];
            emb[(study_idx * 17 + z) % 256] = 1.0;
            emb[512 + (z % 128)] = 0.5;
            let norm = emb.iter().map(|v| v * v).sum::<f32>().sqrt();
            for v in &mut emb {
                *v /= norm;
            }
            frames.push(FrameRecord {
                study_instance_uid: study_uid.clone(),
                series_instance_uid: series_uid.clone(),
                sop_instance_uid: format!("{series_uid}.{}", z + 1),
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                instance_number: (z + 1) as i32,
                frame_number: 1,
                slice_sort_index: z as i32,
                rows: 16,
                columns: 16,
                samples_per_pixel: 1,
                bits_allocated: 16,
                bits_stored: 12,
                high_bit: 11,
                pixel_representation: 0,
                photometric_interpretation: "MONOCHROME2".to_string(),
                transfer_syntax_uid: TS_EXPLICIT_VR_LE.to_string(),
                rescale_slope: 1.0,
                rescale_intercept: -1024.0,
                window_center: -600.0,
                window_width: 1500.0,
                slice_location: z as f64,
                slice_thickness: 1.0,
                pixel_spacing_row_mm: 1.0,
                pixel_spacing_col_mm: 1.0,
                ipp_x: 0.0,
                ipp_y: 0.0,
                ipp_z: z as f64,
                iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                dicom_json_header: r#"{"00280010":{"vr":"US","Value":[16]}}"#.to_string(),
                frame_embedding: Some(emb),
                pixel_bytes: vec![0u8; 16 * 16 * 2],
                embedding_model: None,
            });
        }
        IngestedSeries {
            series: SeriesRecord {
                study_instance_uid: study_uid,
                series_instance_uid: series_uid,
                patient_id: format!("INC-{study_idx}"),
                patient_name: format!("Inc^Subject{study_idx}"),
                accession_number: format!("ACC-INC-{study_idx}"),
                study_date: "20261128".to_string(),
                study_description: "Incremental Scale Test".to_string(),
                modality: "CT".to_string(),
                body_part_examined: "CHEST".to_string(),
                series_number: 1,
                series_description: "Thin".to_string(),
                instance_count: count as i32,
                frame_count: count as i32,
                rows: 16,
                columns: 16,
                spacing_x_mm: 1.0,
                spacing_y_mm: 1.0,
                spacing_z_mm: 1.0,
                window_center_default: -600.0,
                window_width_default: 1500.0,
                is_volumetric: true,
                sr_text: String::new(),
                searchable_text: format!("INC-{study_idx} Thin CT"),
                series_embedding: None,
                thumbnail_png: None,
                updated_at_micros: 1_764_180_000_000_000,
                embedding_model: None,
                cohort_tags: Vec::new(),
                ..Default::default()
            },
            frames,
        }
    };

    // First batch >= 256 triggers IVF_FLAT creation on frame_embedding
    store.ingest(&[make_batch(1, 280)]).await.unwrap();
    // Second incremental batch exercises OptimizeOptions::append() path
    store.ingest(&[make_batch(2, 64)]).await.unwrap();

    let stats = store.get_stats().await.unwrap();
    assert_eq!(stats.frames_dataset.row_count, 344);
    assert!(
        stats
            .frames_dataset
            .indexes
            .iter()
            .any(|name| name == "frame_embedding_ivf_flat"),
        "expected IVF index after incremental append, got {:?}",
        stats.frames_dataset.indexes
    );

    let hits = store
        .find_similar_frames(
            "1.2.826.0.1.3680043.10.5432.9902",
            "1.2.826.0.1.3680043.10.5432.9902.1",
            "1.2.826.0.1.3680043.10.5432.9902.1.1",
            1,
            5,
            true,
        )
        .await
        .unwrap();
    assert_eq!(hits.len(), 5);
}


#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reembed_in_place_preserves_blob_v2_and_supports_study_scoping() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    let nodule_sop = format!("{CT_SERIES_UID}.23");
    let before_blob = store
        .read_frame_blobs(CT_STUDY_UID, CT_SERIES_UID, &nodule_sop, &[1], None)
        .await
        .unwrap();
    let before_stats = store.get_stats().await.unwrap();
    assert_eq!(before_stats.blob_v2_kind_sample.as_deref(), Some("Packed"));

    let metrics = Arc::new(AppMetrics::new());
    let app = build_router_with_metrics(
        Arc::clone(&store),
        None,
        ServerConfig::default(),
        Arc::clone(&metrics),
    );

    // 1. Study-scoped re-embedding updates only CT study (CT + SR + SEG = 3 series, 80 frames)
    let scoped_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/reembed")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    "{{\"study_uid\":\"{CT_STUDY_UID}\",\"batch_size\":16}}"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(scoped_res.status(), StatusCode::OK);
    let scoped_json: serde_json::Value =
        serde_json::from_slice(&scoped_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(scoped_json["embedder"], "local-multimodal-768");
    assert_eq!(scoped_json["study_uid"], CT_STUDY_UID);
    assert_eq!(scoped_json["series_reembedded"], 3);
    assert_eq!(scoped_json["frames_reembedded"], CT_SLICES + CT_SEG_FRAMES);
    assert!(scoped_json["series_version"].as_u64().unwrap() > before_stats.series_dataset.version);
    assert!(scoped_json["frames_version"].as_u64().unwrap() > before_stats.frames_dataset.version);

    // 2. Full catalog re-embedding (4 series, 128 frames) & byte-exact pixel Blob V2 preservation
    let full_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/reembed")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(full_res.status(), StatusCode::OK);
    let full_json: serde_json::Value =
        serde_json::from_slice(&full_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(full_json["series_reembedded"], 4);
    assert_eq!(
        full_json["frames_reembedded"],
        CT_SLICES + CT_SEG_FRAMES + MR_SLICES
    );

    let after_stats = store.get_stats().await.unwrap();
    assert_eq!(after_stats.blob_v2_kind_sample.as_deref(), Some("Packed"));
    let after_blob = store
        .read_frame_blobs(CT_STUDY_UID, CT_SERIES_UID, &nodule_sop, &[1], None)
        .await
        .unwrap();
    assert_eq!(after_blob[0].bytes, before_blob[0].bytes);

    let sim_hits = store
        .find_similar_frames(CT_STUDY_UID, CT_SERIES_UID, &nodule_sop, 1, 5, false)
        .await
        .unwrap();
    assert_eq!(sim_hits.len(), 5);
    let search_hits = store
        .search_series_with_mode(Some("spiculated"), None, None, 10, SearchMode::Hybrid)
        .await
        .unwrap();
    assert!(!search_hits.is_empty());

    // 3. Metrics & unknown study 404 check
    let metrics_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(metrics_res.status(), StatusCode::OK);
    let prom_body = String::from_utf8(
        metrics_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(prom_body.contains("tomo_reembeds_total 2"));

    let missing_res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/reembed")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{\"study_uid\":\"1.2.3.99999\"}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_res.status(), StatusCode::NOT_FOUND);
}


#[tokio::test]
async fn test_v08_facets_visual_search_provenance_and_legacy_evolution() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();
    let app = build_router(store.clone(), None);

    // 1. /api/stats reports available_body_parts and fresh embedding_provenance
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
    let body_parts = stats_json["available_body_parts"].as_array().unwrap();
    assert!(body_parts.iter().any(|v| v == "CHEST"));
    assert!(body_parts.iter().any(|v| v == "BRAIN"));
    assert_eq!(
        stats_json["embedding_provenance"]["active_embedder"],
        "local-multimodal-768"
    );
    assert_eq!(stats_json["embedding_provenance"]["stale_series_count"], 0);
    assert_eq!(stats_json["embedding_provenance"]["stale_frames_count"], 0);

    // 2. Facet filters: body_part and study_date_from / study_date_to
    let chest_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?body_part=chest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chest_res.status(), StatusCode::OK);
    let chest_json: serde_json::Value =
        serde_json::from_slice(&chest_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let chest_studies = chest_json["studies"].as_array().unwrap();
    assert_eq!(chest_studies.len(), 1);
    assert_eq!(chest_studies[0]["patient_name"], "Rivera^Elena");

    let date_hit_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?study_date_from=2026-11-15&study_date_to=2026-11-15")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(date_hit_res.status(), StatusCode::OK);
    let date_hit_json: serde_json::Value =
        serde_json::from_slice(&date_hit_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert!(!date_hit_json["studies"].as_array().unwrap().is_empty());

    let date_miss_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?study_date_from=2099-01-01")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(date_miss_res.status(), StatusCode::OK);
    let date_miss_json: serde_json::Value = serde_json::from_slice(
        &date_miss_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(date_miss_json["studies"].as_array().unwrap().len(), 0);

    let bad_range_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?study_date_from=20261201&study_date_to=20260101")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_range_res.status(), StatusCode::BAD_REQUEST);

    let bad_date_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?study_date_from=notadate")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_date_res.status(), StatusCode::BAD_REQUEST);

    // 3. Visual Search (POST /api/search/by-image) with rendered PNG and raw DICOM Part-10
    let nodule_sop = format!("{CT_SERIES_UID}.23");
    let png_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{nodule_sop}/frames/1/rendered"
                ))
                .header(header::ACCEPT, "image/png")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(png_res.status(), StatusCode::OK);
    let png_bytes = png_res.into_body().collect().await.unwrap().to_bytes();

    let boundary = "v08-visual-boundary";
    let png_body = build_multipart_image_body(
        boundary,
        "file",
        "slice23.png",
        "image/png",
        &png_bytes,
        &[("modality", "CT"), ("limit", "4"), ("text_hint", "nodule")],
    );
    let img_search_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/search/by-image")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(png_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(img_search_res.status(), StatusCode::OK);
    let img_json: serde_json::Value = serde_json::from_slice(
        &img_search_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(img_json["embedder"], "local-multimodal-768");
    assert_eq!(img_json["query"]["source_kind"], "image");
    let hits = img_json["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 4);
    assert!(hits.iter().all(|h| h["modality"] == "CT"));
    assert!(hits[0]["similarity"].as_f64().unwrap() > 0.7);

    let query_dcm_paths = generate_phantom_dicom_files(&tmp.path().join("query_phantoms")).unwrap();
    let first_dcm = query_dcm_paths
        .iter()
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("slice") || n.starts_with("ct_"))
        })
        .unwrap_or(&query_dcm_paths[0]);
    let dcm_bytes = std::fs::read(first_dcm).unwrap();
    let dcm_body = build_multipart_image_body(
        boundary,
        "image",
        "query.dcm",
        "application/dicom",
        &dcm_bytes,
        &[("limit", "3")],
    );
    let dcm_search_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/search/by-image")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(dcm_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dcm_search_res.status(), StatusCode::OK);
    let dcm_json: serde_json::Value = serde_json::from_slice(
        &dcm_search_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(dcm_json["query"]["source_kind"], "dicom");
    assert_eq!(dcm_json["hits"].as_array().unwrap().len(), 3);

    let corrupt_body = build_multipart_image_body(
        boundary,
        "file",
        "bad.bin",
        "application/octet-stream",
        b"not-a-valid-image",
        &[],
    );
    let bad_img_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/search/by-image")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(corrupt_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_img_res.status(), StatusCode::BAD_REQUEST);

    // 4. Incremental only_stale re-embed when already fresh -> 0 re-embedded, versions unchanged
    let v_before = store.get_stats().await.unwrap();
    let skip_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/reembed")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{\"only_stale\":true}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(skip_res.status(), StatusCode::OK);
    let skip_json: serde_json::Value =
        serde_json::from_slice(&skip_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(skip_json["series_reembedded"], 0);
    assert_eq!(skip_json["frames_reembedded"], 0);
    assert_eq!(skip_json["series_skipped"], 4);
    assert_eq!(
        skip_json["frames_skipped"],
        CT_SLICES + CT_SEG_FRAMES + MR_SLICES
    );
    assert_eq!(skip_json["series_version"], v_before.series_dataset.version);
    assert_eq!(skip_json["frames_version"], v_before.frames_dataset.version);

    // 5. Switch active embedder -> stale gauges + only_stale incremental re-embed clears staleness
    let alt_store = Arc::new(DicomLanceStore::new(tmp.path()).with_embedder(Arc::new(
        AltNameEmbedder {
            inner: LocalMultimodalEmbedder,
        },
    )));
    let alt_app = build_router(alt_store.clone(), None);
    let alt_stats = alt_store.get_stats().await.unwrap();
    assert_eq!(alt_stats.embedding_provenance.stale_series_count, 4);
    assert_eq!(
        alt_stats.embedding_provenance.stale_frames_count,
        CT_SLICES + CT_SEG_FRAMES + MR_SLICES
    );
    assert_eq!(
        alt_stats
            .embedding_provenance
            .series_by_model
            .get("local-multimodal-768")
            .copied(),
        Some(4)
    );

    let alt_metrics = alt_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let alt_prom = String::from_utf8(
        alt_metrics
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(alt_prom.contains("tomo_stale_series_embeddings 4"));
    assert!(alt_prom.contains(&format!(
        "tomo_stale_frames_embeddings {}",
        CT_SLICES + CT_SEG_FRAMES + MR_SLICES
    )));

    let alt_reembed_res = alt_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/maintenance/reembed")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{\"only_stale\":true}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alt_reembed_res.status(), StatusCode::OK);
    let alt_reembed_json: serde_json::Value = serde_json::from_slice(
        &alt_reembed_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(alt_reembed_json["series_reembedded"], 4);
    assert_eq!(
        alt_reembed_json["frames_reembedded"],
        CT_SLICES + CT_SEG_FRAMES + MR_SLICES
    );
    assert_eq!(alt_reembed_json["series_skipped"], 0);
    assert_eq!(alt_reembed_json["frames_skipped"], 0);
    let after_alt_stats = alt_store.get_stats().await.unwrap();
    assert_eq!(after_alt_stats.embedding_provenance.stale_series_count, 0);
    assert_eq!(after_alt_stats.embedding_provenance.stale_frames_count, 0);

    // 6. Legacy dataset evolution: drop embedding_model column and confirm stats + MergeInsert recovery
    drop(alt_app);
    drop(alt_store);
    drop(app);
    drop(store);

    let series_uri = tmp.path().join("lance").join("dicom_series.lance");
    let frames_uri = tmp.path().join("lance").join("dicom_frames.lance");
    let mut legacy_series = lance::Dataset::open(series_uri.to_str().unwrap())
        .await
        .unwrap();
    legacy_series
        .drop_columns(&["embedding_model"])
        .await
        .unwrap();
    let mut legacy_frames = lance::Dataset::open(frames_uri.to_str().unwrap())
        .await
        .unwrap();
    legacy_frames
        .drop_columns(&["embedding_model"])
        .await
        .unwrap();

    let reopened_store = Arc::new(DicomLanceStore::new(tmp.path()));
    let legacy_stats = reopened_store.get_stats().await.unwrap();
    assert_eq!(
        legacy_stats
            .embedding_provenance
            .series_by_model
            .get("unknown")
            .copied(),
        Some(4)
    );
    assert_eq!(legacy_stats.embedding_provenance.stale_series_count, 4);
    assert_eq!(
        legacy_stats.embedding_provenance.stale_frames_count,
        CT_SLICES + CT_SEG_FRAMES + MR_SLICES
    );

    seed_phantoms_into_store(&reopened_store).await.unwrap();
    let evolved_stats = reopened_store.get_stats().await.unwrap();
    assert_eq!(evolved_stats.embedding_provenance.stale_series_count, 0);
    assert_eq!(evolved_stats.embedding_provenance.stale_frames_count, 0);
}


#[tokio::test]
async fn m01_legacy_v017_series_upgrade_read_and_ingest() {
    use arrow_array::builder::{FixedSizeListBuilder, Float32Builder};
    use arrow_array::{
        BooleanArray, Float64Array, Int32Array, Int64Array, RecordBatch, RecordBatchIterator,
        StringArray,
    };
    use arrow_schema::{DataType, Field, Schema};
    use lance::Dataset;

    let tmp = TempDir::new().unwrap();
    let lance_dir = tmp.path().join("lance");
    std::fs::create_dir_all(&lance_dir).unwrap();
    let series_uri = lance_dir.join("dicom_series.lance").to_string_lossy().to_string();

    // 1. Seed a legacy v0.17 dicom_series.lance dataset omitting the 13 v0.18 acquisition columns
    let v017_schema = Arc::new(Schema::new(vec![
        Field::new("study_instance_uid", DataType::Utf8, false),
        Field::new("series_instance_uid", DataType::Utf8, false),
        Field::new("patient_id", DataType::Utf8, false),
        Field::new("patient_name", DataType::Utf8, false),
        Field::new("accession_number", DataType::Utf8, false),
        Field::new("study_date", DataType::Utf8, false),
        Field::new("study_description", DataType::Utf8, false),
        Field::new("modality", DataType::Utf8, false),
        Field::new("body_part_examined", DataType::Utf8, false),
        Field::new("series_number", DataType::Int32, false),
        Field::new("series_description", DataType::Utf8, false),
        Field::new("instance_count", DataType::Int32, false),
        Field::new("frame_count", DataType::Int32, false),
        Field::new("rows", DataType::Int32, false),
        Field::new("columns", DataType::Int32, false),
        Field::new("spacing_x_mm", DataType::Float64, false),
        Field::new("spacing_y_mm", DataType::Float64, false),
        Field::new("spacing_z_mm", DataType::Float64, false),
        Field::new("window_center_default", DataType::Float64, false),
        Field::new("window_width_default", DataType::Float64, false),
        Field::new("is_volumetric", DataType::Boolean, false),
        Field::new("sr_text", DataType::Utf8, false),
        Field::new("searchable_text", DataType::Utf8, false),
        Field::new(
            "series_embedding",
            DataType::FixedSizeList(
                Arc::new(Field::new("item", DataType::Float32, true)),
                EMBEDDING_DIM,
            ),
            true,
        ),
        Field::new("thumbnail_png", DataType::Binary, true),
        Field::new("updated_at_micros", DataType::Int64, false),
        Field::new("embedding_model", DataType::Utf8, true),
        Field::new("cohort_tags", DataType::Utf8, true),
    ]));

    let mut emb_builder = FixedSizeListBuilder::new(Float32Builder::new(), EMBEDDING_DIM);
    for _ in 0..EMBEDDING_DIM {
        emb_builder.values().append_value(0.0);
    }
    emb_builder.append(true);

    let legacy_batch = RecordBatch::try_new(
        Arc::clone(&v017_schema),
        vec![
            Arc::new(StringArray::from(vec!["1.2.840.9999.1"])),
            Arc::new(StringArray::from(vec!["1.2.840.9999.1.1"])),
            Arc::new(StringArray::from(vec!["PAT-V017"])),
            Arc::new(StringArray::from(vec!["Legacy^Patient"])),
            Arc::new(StringArray::from(vec!["ACC-V017"])),
            Arc::new(StringArray::from(vec!["20261201"])),
            Arc::new(StringArray::from(vec!["Legacy Study"])),
            Arc::new(StringArray::from(vec!["CT"])),
            Arc::new(StringArray::from(vec!["HEAD"])),
            Arc::new(Int32Array::from(vec![1])),
            Arc::new(StringArray::from(vec!["Legacy CT"])),
            Arc::new(Int32Array::from(vec![1])),
            Arc::new(Int32Array::from(vec![0])),
            Arc::new(Int32Array::from(vec![0])),
            Arc::new(Int32Array::from(vec![0])),
            Arc::new(Float64Array::from(vec![1.0])),
            Arc::new(Float64Array::from(vec![1.0])),
            Arc::new(Float64Array::from(vec![1.0])),
            Arc::new(Float64Array::from(vec![40.0])),
            Arc::new(Float64Array::from(vec![400.0])),
            Arc::new(BooleanArray::from(vec![false])),
            Arc::new(StringArray::from(vec![""])),
            Arc::new(StringArray::from(vec!["PAT-V017 Legacy Study"])),
            Arc::new(emb_builder.finish()),
            Arc::new(arrow_array::BinaryArray::from_opt_vec(vec![None])),
            Arc::new(Int64Array::from(vec![1_764_180_000_000_000])),
            Arc::new(StringArray::from(vec![Some("legacy-model")])),
            Arc::new(StringArray::from(vec![Some("|v017|")])),
        ],
    )
    .unwrap();

    Dataset::write(
        RecordBatchIterator::new(vec![Ok(legacy_batch)].into_iter(), v017_schema),
        &series_uri,
        None,
    )
    .await
    .unwrap();

    // 2. Verify reading legacy v0.17 dataset returns None / empty Vec for the 13 new columns
    let store = DicomLanceStore::new(tmp.path());
    let legacy_summary = store
        .get_series_summary("1.2.840.9999.1", "1.2.840.9999.1.1")
        .await
        .unwrap()
        .expect("legacy series readable");
    assert_eq!(legacy_summary.patient_id, "PAT-V017");
    assert_eq!(legacy_summary.cohort_tags, vec!["v017"]);
    assert!(legacy_summary.convolution_kernel.is_none());
    assert!(legacy_summary.slice_thickness_mm.is_none());
    assert!(legacy_summary.ctdi_vol.is_none());
    assert!(legacy_summary.referenced_series_uids.is_empty());

    // 3. Ingest a v0.18 series + SR into the legacy dataset -> verify add_columns evolves schema cleanly
    let new_ct = IngestedSeries {
        series: SeriesRecord {
            study_instance_uid: "1.2.840.9999.2".to_string(),
            series_instance_uid: "1.2.840.9999.2.1".to_string(),
            patient_id: "PAT-V018".to_string(),
            patient_name: "Tomo^Patient".to_string(),
            accession_number: "ACC-V018".to_string(),
            study_date: "20261213".to_string(),
            study_description: "CT Head".to_string(),
            modality: "CT".to_string(),
            body_part_examined: "HEAD".to_string(),
            series_number: 2,
            series_description: "Thin Bone".to_string(),
            instance_count: 1,
            frame_count: 0,
            rows: 0,
            columns: 0,
            spacing_x_mm: 1.0,
            spacing_y_mm: 1.0,
            spacing_z_mm: 0.625,
            window_center_default: 40.0,
            window_width_default: 400.0,
            is_volumetric: false,
            sr_text: String::new(),
            searchable_text: "PAT-V018 Thin Bone CT".to_string(),
            series_embedding: None,
            thumbnail_png: None,
            updated_at_micros: 1_765_600_000_000_000,
            embedding_model: None,
            cohort_tags: Vec::new(),
            study_time: Some("103015".to_string()),
            institution_name: Some("General Hospital".to_string()),
            station_name: Some("ED_CT3".to_string()),
            device_serial_number: Some("SN-CT3".to_string()),
            manufacturer: Some("GE".to_string()),
            manufacturer_model_name: Some("Apex".to_string()),
            scanner_software_version: Some("v2.1".to_string()),
            protocol_name: Some("STROKE HEAD".to_string()),
            convolution_kernel: Some("BONE".to_string()),
            reconstruction_method: Some("DLIR".to_string()),
            slice_thickness_mm: Some(0.625),
            ctdi_vol: Some(41.2),
            referenced_series_uids: vec!["1.2.840.9999.2.9".to_string()],
        },
        frames: Vec::new(),
    };

    store.ingest(&[new_ct]).await.expect("ingest v0.18 into upgraded v0.17 store");

    let legacy_after = store
        .get_series_summary("1.2.840.9999.1", "1.2.840.9999.1.1")
        .await
        .unwrap()
        .expect("legacy series preserved");
    assert!(legacy_after.convolution_kernel.is_none());
    assert!(legacy_after.slice_thickness_mm.is_none());

    let new_after = store
        .get_series_summary("1.2.840.9999.2", "1.2.840.9999.2.1")
        .await
        .unwrap()
        .expect("new v0.18 series stored");
    assert_eq!(new_after.station_name.as_deref(), Some("ED_CT3"));
    assert_eq!(new_after.convolution_kernel.as_deref(), Some("BONE"));
    assert_eq!(new_after.slice_thickness_mm, Some(0.625));
    assert_eq!(new_after.ctdi_vol, Some(41.2));
    assert_eq!(new_after.referenced_series_uids, vec!["1.2.840.9999.2.9"]);

    // Verify QIDO-RS JSON projects populated acquisition attributes
    let studies = store
        .search_series_with_mode(None, None, Some("PAT-V018"), 10, SearchMode::default())
        .await
        .unwrap();
    let include = tomo::qido::IncludeFields::default();
    let study_qido = tomo::qido::format_study_qido_json(&studies[0], &include);
    assert_eq!(study_qido["00080030"]["Value"][0], "103015");
    assert_eq!(study_qido["00080080"]["Value"][0], "General Hospital");
    let series_qido = tomo::qido::format_series_qido_json(&new_after, &include);
    assert_eq!(series_qido["00081010"]["Value"][0], "ED_CT3");
    assert_eq!(series_qido["00181210"]["Value"][0], "BONE");
    assert_eq!(series_qido["00180050"]["Value"][0], "0.625");
}


#[tokio::test]
async fn test_acquisition_metadata_search_facets_and_stats() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();
    let app = build_router(store.clone(), None);

    // 1. /api/stats exposes populated acquisition facet lists from seeded phantoms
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
    let mfrs = stats_json["available_manufacturers"].as_array().unwrap();
    assert!(mfrs.iter().any(|v| v == "Siemens Healthineers"));
    assert!(mfrs.iter().any(|v| v == "GE MEDICAL SYSTEMS"));
    let insts = stats_json["available_institutions"].as_array().unwrap();
    assert!(insts.iter().any(|v| v == "Tomo Clinical Research Hospital"));
    assert!(insts.iter().any(|v| v == "Tomo Neuro Imaging Center"));
    let protos = stats_json["available_protocols"].as_array().unwrap();
    assert!(protos.iter().any(|v| v == "CHEST_LOWDOSE_CONTRAST"));
    assert!(protos.iter().any(|v| v == "BRAIN_T1_MPRAGE_POST"));
    let kernels = stats_json["available_kernels"].as_array().unwrap();
    assert!(kernels.iter().any(|v| v == "Br40f"));

    // 2. Case-insensitive manufacturer filter matches only Chest CT
    let mfr_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?manufacturer=siemens%20healthineers")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mfr_res.status(), StatusCode::OK);
    let mfr_json: serde_json::Value =
        serde_json::from_slice(&mfr_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let studies = mfr_json["studies"].as_array().unwrap();
    assert_eq!(studies.len(), 1);
    let ct_ser = &studies[0]["series"][0];
    assert_eq!(ct_ser["modality"], "CT");
    assert_eq!(ct_ser["manufacturer"], "Siemens Healthineers");
    assert_eq!(ct_ser["manufacturer_model_name"], "SOMATOM Force");
    assert_eq!(ct_ser["convolution_kernel"], "Br40f");
    assert_eq!(ct_ser["protocol_name"], "CHEST_LOWDOSE_CONTRAST");
    assert_eq!(ct_ser["ctdi_vol"], 6.4);

    // 3. Institution filter matches only Brain MR
    let inst_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?institution=Tomo%20Neuro%20Imaging%20Center")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inst_res.status(), StatusCode::OK);
    let inst_json: serde_json::Value =
        serde_json::from_slice(&inst_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let studies = inst_json["studies"].as_array().unwrap();
    assert_eq!(studies.len(), 1);
    assert_eq!(studies[0]["series"][0]["modality"], "MR");

    // 4. Combined kernel + dose/thickness upper-bound filters
    let ok_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?kernel=br40f&max_ctdi_vol=10.0&max_slice_thickness_mm=3.0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_res.status(), StatusCode::OK);
    let ok_json: serde_json::Value =
        serde_json::from_slice(&ok_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(ok_json["studies"].as_array().unwrap().len(), 1);

    let low_dose_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?max_ctdi_vol=2.0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(low_dose_res.status(), StatusCode::OK);
    let low_dose_json: serde_json::Value = serde_json::from_slice(
        &low_dose_res.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    assert_eq!(low_dose_json["studies"].as_array().unwrap().len(), 0);

    let thin_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?max_slice_thickness_mm=2.0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(thin_res.status(), StatusCode::OK);
    let thin_json: serde_json::Value =
        serde_json::from_slice(&thin_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(thin_json["studies"].as_array().unwrap().len(), 0);

    // 5. POST /api/search JSON body supports acquisition filters
    let post_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/search")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"protocol":"BRAIN_T1_MPRAGE_POST","max_slice_thickness_mm":3.5}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(post_res.status(), StatusCode::OK);
    let post_json: serde_json::Value =
        serde_json::from_slice(&post_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(post_json["studies"].as_array().unwrap().len(), 1);
    assert_eq!(post_json["studies"][0]["series"][0]["modality"], "MR");

    // 6. Invalid numeric cap and SQL injection attempt return 400 Bad Request
    let bad_num_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?max_ctdi_vol=-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_num_res.status(), StatusCode::BAD_REQUEST);

    let sqli_res = app
        .oneshot(
            Request::builder()
                .uri("/api/search?manufacturer=foo%27%20OR%201%3D1--")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sqli_res.status(), StatusCode::BAD_REQUEST);
}
