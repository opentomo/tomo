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
