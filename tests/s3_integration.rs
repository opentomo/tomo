#![cfg(feature = "cloud-s3")]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tomo::api::{build_router_with_config, seed_phantoms_into_store, ServerConfig};
use tomo::phantom::{CT_SERIES_UID, CT_STUDY_UID};
use tomo::sql::{execute_lance_sql, format_batches, QueryFormat, QueryOptions};
use tomo::store::DicomLanceStore;
use http_body_util::BodyExt;
use tower::ServiceExt;

#[tokio::test]
async fn test_v013_s3_minio_lakehouse_dicomweb_wado_and_datafusion_sql() {
    let s3_uri = match std::env::var("TOMO_S3_TEST_URI") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => {
            eprintln!("skipping S3 MinIO E2E test: TOMO_S3_TEST_URI is not set");
            return;
        }
    };

    let store = Arc::new(DicomLanceStore::from_uri(&s3_uri).expect("parse S3 dataset URI"));
    assert!(store.storage_root().is_remote());

    seed_phantoms_into_store(&store)
        .await
        .expect("seed built-in phantoms into S3/MinIO");

    let stats = store.get_stats().await.expect("read S3 store stats");
    assert_eq!(stats.series_dataset.row_count, 4);
    assert_eq!(stats.frames_dataset.row_count, 128);
    assert_eq!(stats.frames_dataset.storage_version, "2.2");
    assert_eq!(stats.blob_v2_kind_sample.as_deref(), Some("Packed"));

    let versions = store
        .list_dataset_versions()
        .await
        .expect("list S3 dataset versions");
    assert!(!versions.series.is_empty());
    assert!(!versions.frames.is_empty());

    let app = build_router_with_config(Arc::clone(&store), None, ServerConfig::default());

    // 1. Hybrid search backed by S3 FTS + vector index
    let search_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?q=spiculated+nodule")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search_resp.status(), StatusCode::OK);
    let search_bytes = search_resp.into_body().collect().await.unwrap().to_bytes();
    let search_json: serde_json::Value = serde_json::from_slice(&search_bytes).unwrap();
    let studies = search_json["studies"].as_array().unwrap();
    assert!(!studies.is_empty());
    assert_eq!(studies[0]["study_instance_uid"], CT_STUDY_UID);

    // 2. Streaming WADO-RS Blob V2 frame retrieve from S3
    let sop_uid = format!("{CT_SERIES_UID}.1");
    let frame_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{sop_uid}/frames/1"
                ))
                .header(header::ACCEPT, "multipart/related; type=\"application/octet-stream\"")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(frame_resp.status(), StatusCode::OK);
    let frame_body = frame_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(frame_body.len() > 1024);

    // 3. Legacy WADO-URI PNG render from S3 Blob V2
    let wado_uri_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/wado?requestType=WADO&studyUID={CT_STUDY_UID}&seriesUID={CT_SERIES_UID}&objectUID={sop_uid}&contentType=image/png&windowCenter=-600&windowWidth=1500"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wado_uri_resp.status(), StatusCode::OK);
    let png_bytes = wado_uri_resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    // 4. Study Part-10 ZIP export from S3
    let zip_resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/studies/{CT_STUDY_UID}/archive.zip"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(zip_resp.status(), StatusCode::OK);
    let zip_bytes = zip_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(zip_bytes.starts_with(b"PK\x03\x04"));

    // 5. Embedded Apache DataFusion SQL JOIN directly over s3:// Lance tables
    let opts = QueryOptions {
        dataset_uri: s3_uri,
        format: QueryFormat::Json,
        series_version: None,
        frames_version: None,
    };
    let batches = execute_lance_sql(
        "SELECT s.modality, COUNT(f.sop_instance_uid) AS frames \
         FROM dicom_series s \
         JOIN dicom_frames f USING (study_instance_uid, series_instance_uid) \
         GROUP BY s.modality \
         ORDER BY s.modality",
        &opts,
    )
    .await
    .expect("execute DataFusion SQL over s3://");
    let json_out = format_batches(&batches, QueryFormat::Json).unwrap();
    let rows: Vec<serde_json::Value> = serde_json::from_str(&json_out).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["modality"], "CT");
    assert_eq!(rows[0]["frames"], 64);
    assert_eq!(rows[1]["modality"], "MR");
    assert_eq!(rows[1]["frames"], 48);
    assert_eq!(rows[2]["modality"], "SEG");
    assert_eq!(rows[2]["frames"], 16);
}

#[tokio::test]
async fn test_s3_minio_staging_uri_native_upload_and_remote_fallback() {
    use lance::io::{ObjectStore, ObjectStoreParams, ObjectStoreRegistry, StorageOptionsAccessor};
    use std::collections::BTreeSet;
    use tomo::phantom::generate_phantom_dicom_files;
    use tomo::spool::{IngestMode, SopEnvelope, SpoolConfig, SpoolPayload, StudyManifest, StudySpooler};
    use tomo::store::build_storage_options_from_env;

    let s3_uri = match std::env::var("TOMO_S3_TEST_URI") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => {
            eprintln!("skipping S3 MinIO staging upload test: TOMO_S3_TEST_URI is not set");
            return;
        }
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let phantom_dir = tmp.path().join("phantoms");
    let all_files = generate_phantom_dicom_files(&phantom_dir).expect("generate phantom files");
    assert!(all_files.len() >= 2);

    // Pick two Part-10 files belonging to the same CT study for a deterministic single-study batch.
    let mut selected: Vec<(String, String, Vec<u8>)> = Vec::new();
    let mut target_study: Option<String> = None;
    for path in all_files {
        let obj = dicom_object::open_file(&path).expect("open phantom dicom");
        let study_uid = obj
            .element(dicom_dictionary_std::tags::STUDY_INSTANCE_UID)
            .ok()
            .and_then(|e| e.to_str().ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if study_uid != CT_STUDY_UID {
            continue;
        }
        let sop_class_uid = obj
            .element(dicom_dictionary_std::tags::SOP_CLASS_UID)
            .ok()
            .and_then(|e| e.to_str().ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let sop_instance_uid = obj
            .element(dicom_dictionary_std::tags::SOP_INSTANCE_UID)
            .ok()
            .and_then(|e| e.to_str().ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if target_study.is_none() {
            target_study = Some(study_uid);
        }
        selected.push((
            sop_class_uid,
            sop_instance_uid,
            std::fs::read(&path).expect("read phantom bytes"),
        ));
        if selected.len() == 2 {
            break;
        }
    }
    assert_eq!(selected.len(), 2);

    let staging_uri = format!("{}/staging-e2e", s3_uri.trim_end_matches('/'));
    let (_, storage_options) = build_storage_options_from_env();
    let local_spool = tmp.path().join("spool");
    let spooler = StudySpooler::open(
        SpoolConfig {
            spool_dir: local_spool.clone(),
            staging_uri: Some(staging_uri.clone()),
            staging_storage_options: storage_options.clone(),
            ingest_mode: IngestMode::Staging,
            grace_ms: 60_000,
            idle_debounce_ms: 60_000,
            max_study_wait_ms: 120_000,
            scan_interval_ms: 50,
            ..SpoolConfig::default()
        },
        None,
        None,
        None,
    )
    .expect("open spooler");

    let expected_bytes: BTreeSet<Vec<u8>> = selected.iter().map(|(_, _, b)| b.clone()).collect();
    for (sop_class_uid, sop_instance_uid, raw) in selected {
        spooler
            .accept_sop(SopEnvelope {
                sop_class_uid,
                sop_instance_uid,
                transfer_syntax_uid: dicom_dictionary_std::uids::EXPLICIT_VR_LITTLE_ENDIAN
                    .to_string(),
                study_instance_uid: Some(CT_STUDY_UID.to_string()),
                series_instance_uid: None,
                calling_ae: Some("CT_E2E".to_string()),
                called_ae: Some("TOMO".to_string()),
                association_id: Some(1),
                payload: SpoolPayload::Part10Bytes(bytes::Bytes::from(raw)),
            })
            .await
            .expect("accept SOP");
    }

    let summary = spooler
        .flush_all()
        .await
        .expect("flush staging batch to MinIO")
        .into_iter()
        .next()
        .expect("summary");
    assert!(summary.manifest_claim_uri.starts_with("s3://"));
    assert!(summary.manifest_claim_uri.ends_with("/manifest.json"));

    let registry = Arc::new(ObjectStoreRegistry::default());
    let params = if storage_options.is_empty() {
        ObjectStoreParams::default()
    } else {
        ObjectStoreParams {
            storage_options_accessor: Some(Arc::new(
                StorageOptionsAccessor::with_static_options(storage_options),
            )),
            ..ObjectStoreParams::default()
        }
    };
    let (manifest_store, manifest_path) =
        ObjectStore::from_uri_and_params(Arc::clone(&registry), &summary.manifest_claim_uri, &params)
            .await
            .expect("resolve remote manifest URI");
    let manifest_bytes = manifest_store
        .read_one_all(&manifest_path)
        .await
        .expect("read manifest from MinIO");
    let manifest: StudyManifest =
        serde_json::from_slice(&manifest_bytes).expect("parse remote manifest");

    let mut minio_part10_bytes = BTreeSet::new();
    for s in &manifest.series {
        for rel in &s.staged_part10_paths {
            let obj_uri = format!("{staging_uri}/{rel}");
            let (obj_store, obj_path) =
                ObjectStore::from_uri_and_params(Arc::clone(&registry), &obj_uri, &params)
                    .await
                    .expect("resolve remote part10 URI");
            let data = obj_store
                .read_one_all(&obj_path)
                .await
                .expect("read part10 from MinIO");
            minio_part10_bytes.insert(data.to_vec());
        }
    }
    assert_eq!(minio_part10_bytes, expected_bytes);

    // Delete local staged files and manifest to verify transparent MinIO fallback recovery.
    std::fs::remove_dir_all(local_spool.join("staging")).expect("remove local staging");
    std::fs::remove_dir_all(local_spool.join("manifests")).expect("remove local manifests");

    let (recovered_uid, recovered_files) = spooler
        .read_staged_part10_files(&summary.study_uid_sha256, None)
        .await
        .expect("recover part10 from MinIO")
        .expect("study found on MinIO");
    assert_eq!(recovered_uid, CT_STUDY_UID);
    let recovered_set: BTreeSet<Vec<u8>> = recovered_files.into_iter().collect();
    assert_eq!(recovered_set, expected_bytes);

    spooler.shutdown().await.expect("shutdown spooler");
}
