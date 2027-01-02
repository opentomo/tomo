use std::io::Read;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use dicom_core::value::{DataSetSequence, PixelFragmentSequence};
use dicom_core::{DataElement, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use tomo::api::{
    build_router, build_router_with_config, build_router_with_metrics,
    build_router_with_metrics_jobs_and_audit, build_router_with_metrics_jobs_audit_and_webhooks,
    encode_multipart_related, seed_phantoms_into_store, seed_phantoms_into_store_with_deid,
    split_multipart_related, ServerConfig,
};
use tomo::auth::OidcConfig;
use tomo::codecs::{
    encode_deflated_image_frame, encode_rle_lossless_frame, TS_DEFLATED_EXPLICIT_VR_LE,
    TS_DEFLATED_IMAGE_FRAME, TS_EXPLICIT_VR_LE, TS_IMPLICIT_VR_LE, TS_RLE_LOSSLESS,
};
use tomo::deid::DeidConfig;
use tomo::dicom_ingest::IngestedSeries;
use tomo::dimse::{
    send_c_echo, send_c_echo_tls, send_c_find, send_c_get, send_c_store_part10_batch,
    send_c_store_part10_batch_tls, serve_dimse_scp, serve_dimse_scp_with_audit_and_shutdown,
    serve_dimse_scp_with_metrics, serve_dimse_scp_with_shutdown, DimseConfig, DimseError,
    DimseTlsClientConfig, DimseTlsConfig, DIMSE_STATUS_WARNING_SUBOPS_FAILURES,
    PATIENT_ROOT_QR_FIND_UID, STUDY_ROOT_QR_FIND_UID, STUDY_ROOT_QR_GET_UID,
};
use tomo::embedding::{
    BoxFuture, EmbedError, Embedder, HttpEmbedder, LocalMultimodalEmbedder,
};
use tomo::export::parse_csv_records_rfc4180;
use tomo::metrics::{AppMetrics, PROMETHEUS_CONTENT_TYPE};
use tomo::nifti::{decode_nifti_volume, encode_nifti_volume, NiftiSliceInput};
use tomo::phantom::{
    generate_phantom_dicom_files, CT_DIM, CT_SEG_FRAMES, CT_SEG_SERIES_UID, CT_SERIES_UID,
    CT_SLICES, CT_SR_SERIES_UID, CT_STUDY_UID, MR_SERIES_UID, MR_SLICES, MR_STUDY_UID,
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use tomo::schema::{FrameRecord, SeriesRecord, EMBEDDING_DIM};
use tomo::seg::{rgb_to_dicom_cielab, SEGMENTATION_STORAGE_UID};
use tomo::store::{
    compute_ivf_nprobes, compute_ivf_partitions, parse_storage_root, should_use_ivf_pq,
    DicomLanceStore, SearchMode, StoreStats,
};
use dicom_object::{from_reader, FileMetaTableBuilder, InMemDicomObject};
use dicom_pixeldata::{PixelDecoder, Transcode};
use dicom_transfer_syntax_registry::entries::{
    DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN, DEFLATED_IMAGE_FRAME_COMPRESSION, JPEG_BASELINE,
    JPEG_XL_LOSSLESS,
};
use flate2::read::DeflateDecoder;
use http_body_util::BodyExt;
use tempfile::TempDir;
use tower::ServiceExt;

fn extract_multipart_part(body: &[u8], boundary: &str) -> Vec<u8> {
    let delim = format!("--{boundary}").into_bytes();
    let start = body
        .windows(delim.len())
        .position(|w| w == delim.as_slice())
        .expect("opening boundary")
        + delim.len();
    let after_crlf = if &body[start..start + 2] == b"\r\n" {
        start + 2
    } else {
        start
    };
    let hdr_end = body[after_crlf..]
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("part header terminator")
        + after_crlf
        + 4;
    let end_delim = format!("\r\n--{boundary}").into_bytes();
    let payload_end = body[hdr_end..]
        .windows(end_delim.len())
        .position(|w| w == end_delim.as_slice())
        .expect("closing boundary")
        + hdr_end;
    body[hdr_end..payload_end].to_vec()
}

#[tokio::test]
async fn end_to_end_tomo_v2_2_stow_search_and_wado_rs() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let app = build_router(store.clone(), None);

    // 1. Generate real Part-10 .dcm files on disk and ingest via STOW-RS multipart/related
    let dcm_dir = tmp.path().join("raw_phantoms");
    let dcm_paths = generate_phantom_dicom_files(&dcm_dir).unwrap();
    assert_eq!(dcm_paths.len(), CT_SLICES + 2 + MR_SLICES);

    let stow_boundary = "test-stow-boundary";
    let mut stow_body = Vec::new();
    for p in &dcm_paths {
        let bytes = std::fs::read(p).unwrap();
        stow_body.extend_from_slice(
            format!("--{stow_boundary}\r\nContent-Type: application/dicom\r\n\r\n").as_bytes(),
        );
        stow_body.extend_from_slice(&bytes);
        stow_body.extend_from_slice(b"\r\n");
    }
    stow_body.extend_from_slice(format!("--{stow_boundary}--\r\n").as_bytes());

    let stow_req = Request::builder()
        .method("POST")
        .uri("/dicomweb/studies")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/related; type=\"application/dicom\"; boundary=\"{stow_boundary}\""),
        )
        .body(Body::from(stow_body))
        .unwrap();
    let stow_res = app.clone().oneshot(stow_req).await.unwrap();
    assert_eq!(stow_res.status(), StatusCode::OK);
    let stow_json: serde_json::Value =
        serde_json::from_slice(&stow_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(stow_json["series_ingested"], 4);
    assert_eq!(
        stow_json["frames_ingested"],
        CT_SLICES + MR_SLICES + CT_SEG_FRAMES
    );

    // 2. Verify Lance v2.2 telemetry, FTS index, and Packed Blob V2 storage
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
    let stats: StoreStats =
        serde_json::from_slice(&stats_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(stats.series_dataset.row_count, 4);
    assert_eq!(
        stats.frames_dataset.row_count,
        CT_SLICES + MR_SLICES + CT_SEG_FRAMES
    );
    assert_eq!(stats.frames_dataset.storage_version, "2.2");
    assert_eq!(stats.blob_v2_kind_sample.as_deref(), Some("Packed"));
    assert!(
        stats
            .series_dataset
            .indexes
            .iter()
            .any(|n| n == "searchable_text_fts"),
        "expected BM25 FTS index on searchable_text, got {:?}",
        stats.series_dataset.indexes
    );

    // 3. Verify BM25 FTS queries and SQL modality prefiltering
    let ct_search_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?q=spiculated%20right%20upper%20lobe")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ct_search_res.status(), StatusCode::OK);
    let ct_search: serde_json::Value = serde_json::from_slice(
        &ct_search_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    let studies = ct_search["studies"].as_array().unwrap();
    assert_eq!(studies.len(), 1);
    assert_eq!(studies[0]["patient_name"], "Rivera^Elena");
    assert!(studies[0]["max_score"].as_f64().unwrap() > 0.0);

    let mr_search_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?q=ring-enhancing%20frontal&modality=MR")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mr_search_res.status(), StatusCode::OK);
    let mr_search: serde_json::Value = serde_json::from_slice(
        &mr_search_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    let mr_studies = mr_search["studies"].as_array().unwrap();
    assert_eq!(mr_studies.len(), 1);
    assert_eq!(mr_studies[0]["patient_name"], "Chen^Marcus");

    // 4. Verify WADO-RS metadata projects JSON headers (00020010 present, 7FE00010 exposes BulkDataURI without inline pixels)
    let meta_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/metadata"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(meta_res.status(), StatusCode::OK);
    let meta_json: Vec<serde_json::Value> =
        serde_json::from_slice(&meta_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(meta_json.len(), CT_SLICES);
    assert_eq!(meta_json[0]["00020010"]["Value"][0], "1.2.840.10008.1.2.1");
    assert_eq!(meta_json[0]["7FE00010"]["vr"], "OW");
    assert!(meta_json[0]["7FE00010"].get("Value").is_none());
    assert!(meta_json[0]["7FE00010"].get("InlineBinary").is_none());
    assert!(meta_json[0]["7FE00010"]["BulkDataURI"]
        .as_str()
        .is_some_and(|u| u.ends_with("/bulkdata/7FE00010")));

    // 5. Verify WADO-RS frame retrieval via take_blobs & exact 16-bit HU values on slice 23 (z_idx=22)
    let nodule_sop = format!("{CT_SERIES_UID}.23");
    let frame_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{nodule_sop}/frames/1"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(frame_res.status(), StatusCode::OK);
    let ct_header = frame_res
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(ct_header.contains("multipart/related"));
    let frame_body = frame_res.into_body().collect().await.unwrap().to_bytes();
    let raw_pixels = extract_multipart_part(&frame_body, "tomo-boundary");
    assert_eq!(raw_pixels.len(), CT_DIM * CT_DIM * 2);

    let read_hu = |row: usize, col: usize| -> i32 {
        let idx = (row * CT_DIM + col) * 2;
        let stored = u16::from_le_bytes([raw_pixels[idx], raw_pixels[idx + 1]]) as i32;
        stored - 1024
    };
    // RUL spiculated nodule core at (-56, -12, -25) -> row 86, col 51
    assert_eq!(read_hu(86, 51), 38);
    // Normal aerated right lung at (-40, 0, -25) -> row 96, col 64
    assert_eq!(read_hu(96, 64), -780);

    // 6. Verify HTTP Range read via BlobFile::read_range
    let range_res = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{nodule_sop}/frames/1"
                ))
                .header(header::RANGE, "bytes=0-1023")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(range_res.status(), StatusCode::OK);
    let range_body = range_res.into_body().collect().await.unwrap().to_bytes();
    let range_part = extract_multipart_part(&range_body, "tomo-boundary");
    assert_eq!(range_part.len(), 1024);
    assert_eq!(range_part, &raw_pixels[..1024]);
}

#[tokio::test]
async fn api_error_paths_and_malformed_inputs() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let app = build_router(store.clone(), None);

    // 1. Empty STOW-RS body -> 400
    let empty_stow = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/dicomweb/studies")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_stow.status(), StatusCode::BAD_REQUEST);

    // 2. Corrupt non-DICOM upload -> 400
    let corrupt_stow = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/dicomweb/studies")
                .header(header::CONTENT_TYPE, "application/dicom")
                .body(Body::from(&b"not-a-valid-dicom-part10-stream"[..]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(corrupt_stow.status(), StatusCode::BAD_REQUEST);

    // 3. Seed one study so subsequent negative/range checks hit populated datasets
    let dcm_dir = tmp.path().join("raw_phantoms");
    generate_phantom_dicom_files(&dcm_dir).unwrap();
    let dir_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ingest/directory")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "path": dcm_dir.to_string_lossy() }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dir_res.status(), StatusCode::OK);

    let nodule_sop = format!("{CT_SERIES_UID}.23");

    // 4. Invalid frame lists -> 400
    for bad_frames in ["1,bogus", "0", "-1", "1,,2"] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{nodule_sop}/frames/{bad_frames}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for frames/{bad_frames}"
        );
    }

    // 5. Unknown study/series/SOP -> 404
    let miss_meta = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dicomweb/studies/1.2.3.404/series/1.2.3.404.1/metadata")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(miss_meta.status(), StatusCode::NOT_FOUND);

    let miss_frame = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dicomweb/studies/1.2.3.404/series/1.2.3.404.1/instances/1.2.3.404.1.1/frames/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(miss_frame.status(), StatusCode::NOT_FOUND);

    let miss_thumb = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/series/1.2.3.404/1.2.3.404.1/thumbnail")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(miss_thumb.status(), StatusCode::NOT_FOUND);

    // 6. SQL-injection attempt in UID path -> 400
    let sqli_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/series/1.2'OR'1'='1/1.2.3/thumbnail")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sqli_res.status(), StatusCode::BAD_REQUEST);

    // 7. u64::MAX Range must not panic and falls back cleanly to full frame; open-ended Range returns exact suffix
    let full_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{nodule_sop}/frames/1"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let full_bytes = extract_multipart_part(
        &full_res.into_body().collect().await.unwrap().to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(full_bytes.len(), CT_DIM * CT_DIM * 2);

    let umax_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{nodule_sop}/frames/1"
                ))
                .header(header::RANGE, format!("bytes=0-{}", u64::MAX))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(umax_res.status(), StatusCode::OK);
    let umax_bytes = extract_multipart_part(
        &umax_res.into_body().collect().await.unwrap().to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(umax_bytes, full_bytes);

    let open_res = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{nodule_sop}/frames/1"
                ))
                .header(header::RANGE, "bytes=1024-")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(open_res.status(), StatusCode::OK);
    let open_bytes = extract_multipart_part(
        &open_res.into_body().collect().await.unwrap().to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(open_bytes, &full_bytes[1024..]);
}

#[tokio::test]
async fn qido_rs_upload_directory_ingest_and_duplicate_frames() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let app = build_router(store.clone(), None);

    // 1. Directory ingest error cases
    let bad_dir = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ingest/directory")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "path": tmp.path().join("does-not-exist").to_string_lossy() })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_dir.status(), StatusCode::BAD_REQUEST);

    let empty_dir = tmp.path().join("empty_dir");
    std::fs::create_dir_all(&empty_dir).unwrap();
    let empty_dir_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ingest/directory")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "path": empty_dir.to_string_lossy() }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_dir_res.status(), StatusCode::BAD_REQUEST);

    // 2. Upload via POST /api/ingest/upload (multipart/form-data)
    let dcm_dir = tmp.path().join("phantoms");
    let dcm_paths = generate_phantom_dicom_files(&dcm_dir).unwrap();
    let boundary = "form-upload-boundary";
    let mut form_body = Vec::new();
    for p in dcm_paths.iter().take(5) {
        let filename = p.file_name().unwrap().to_string_lossy();
        let bytes = std::fs::read(p).unwrap();
        form_body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"{filename}\"\r\nContent-Type: application/dicom\r\n\r\n"
            )
            .as_bytes(),
        );
        form_body.extend_from_slice(&bytes);
        form_body.extend_from_slice(b"\r\n");
    }
    form_body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let upload_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ingest/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(form_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upload_res.status(), StatusCode::OK);
    let upload_json: serde_json::Value =
        serde_json::from_slice(&upload_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(upload_json["series_ingested"], 1);
    assert_eq!(upload_json["frames_ingested"], 5);

    // 3. Ingest all phantoms via POST /api/ingest/directory
    let dir_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ingest/directory")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({ "path": dcm_dir.to_string_lossy() }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dir_res.status(), StatusCode::OK);

    // 4. QIDO-RS studies & series endpoints
    let qido_studies_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dicomweb/studies?q=nodule&modality=CT")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(qido_studies_res.status(), StatusCode::OK);
    let qido_studies: Vec<serde_json::Value> = serde_json::from_slice(
        &qido_studies_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(qido_studies.len(), 1);
    assert_eq!(qido_studies[0]["0020000D"]["Value"][0], CT_STUDY_UID);
    assert_eq!(
        qido_studies[0]["00100010"]["Value"][0]["Alphabetic"],
        "Rivera^Elena"
    );
    assert!(qido_studies[0]["00080061"]["Value"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m == "CT"));

    let qido_series_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/dicomweb/studies/{CT_STUDY_UID}/series"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(qido_series_res.status(), StatusCode::OK);
    let qido_series: Vec<serde_json::Value> = serde_json::from_slice(
        &qido_series_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(qido_series.len(), 3);
    assert_eq!(qido_series[0]["0020000E"]["Value"][0], CT_SERIES_UID);

    // 5. Series PNG thumbnail endpoint
    let thumb_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/series/{CT_STUDY_UID}/{CT_SERIES_UID}/thumbnail"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(thumb_res.status(), StatusCode::OK);
    assert_eq!(
        thumb_res.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    let thumb_bytes = thumb_res.into_body().collect().await.unwrap().to_bytes();
    let decoder = png::Decoder::new(std::io::Cursor::new(&thumb_bytes));
    let reader = decoder.read_info().unwrap();
    assert_eq!((reader.info().width, reader.info().height), (128, 128));

    // 6. Duplicate frame request /frames/1,1 returns 2 identical multipart parts
    let nodule_sop = format!("{CT_SERIES_UID}.23");
    let dup_res = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{nodule_sop}/frames/1,1"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_res.status(), StatusCode::OK);
    let dup_body = dup_res.into_body().collect().await.unwrap().to_bytes();
    let parts = tomo::api::split_multipart_related(&dup_body, "tomo-boundary");
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0], parts[1]);
    assert_eq!(parts[0].len(), CT_DIM * CT_DIM * 2);
}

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

fn test_put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: &str) {
    obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
}

fn test_put_u16(obj: &mut InMemDicomObject, tag: Tag, val: u16) {
    obj.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(val)));
}

fn build_uncompressed_test_obj(
    study_uid: &str,
    series_uid: &str,
    sop_uid: &str,
    rows: u16,
    cols: u16,
    bits: u16,
    pixels: Vec<u8>,
) -> dicom_object::DefaultDicomObject {
    let mut obj = InMemDicomObject::new_empty();
    test_put_str(&mut obj, tags::PATIENT_ID, VR::LO, "PAT-CODEC-01");
    test_put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "Codec^Tester");
    test_put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
    test_put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
    test_put_str(
        &mut obj,
        tags::SOP_CLASS_UID,
        VR::UI,
        uids::CT_IMAGE_STORAGE,
    );
    test_put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop_uid);
    test_put_str(&mut obj, tags::MODALITY, VR::CS, "OT");
    test_put_str(&mut obj, tags::SERIES_DESCRIPTION, VR::LO, "Codec Series");
    test_put_str(&mut obj, tags::INSTANCE_NUMBER, VR::IS, "1");
    test_put_str(&mut obj, tags::SERIES_NUMBER, VR::IS, "1");
    test_put_u16(&mut obj, tags::ROWS, rows);
    test_put_u16(&mut obj, tags::COLUMNS, cols);
    test_put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
    test_put_str(
        &mut obj,
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        "MONOCHROME2",
    );
    test_put_u16(&mut obj, tags::BITS_ALLOCATED, bits);
    test_put_u16(&mut obj, tags::BITS_STORED, bits);
    test_put_u16(&mut obj, tags::HIGH_BIT, bits - 1);
    test_put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
    test_put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "1.0\\1.0");
    test_put_str(&mut obj, tags::SLICE_THICKNESS, VR::DS, "1.0");
    test_put_str(&mut obj, tags::IMAGE_POSITION_PATIENT, VR::DS, "0\\0\\0");
    test_put_str(
        &mut obj,
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        "1\\0\\0\\0\\1\\0",
    );
    obj.put_element(DataElement::new(
        tags::PIXEL_DATA,
        if bits == 8 { VR::OB } else { VR::OW },
        PrimitiveValue::from(pixels),
    ));
    obj.with_meta(
        FileMetaTableBuilder::new()
            .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
            .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
            .media_storage_sop_instance_uid(sop_uid),
    )
    .unwrap()
}

// Lossless 8x8 grayscale JPEG 2000 codestream (pixels 0..64)
const J2K_LOSSLESS_8X8_RAMP: &[u8] = &[
    0xff, 0x4f, 0xff, 0x51, 0x00, 0x29, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x08,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x08,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x07, 0x01, 0x01, 0xff, 0x52, 0x00,
    0x0c, 0x00, 0x00, 0x00, 0x01, 0x00, 0x03, 0x04, 0x04, 0x00, 0x01, 0xff, 0x5c, 0x00, 0x0d, 0x40,
    0x40, 0x48, 0x48, 0x50, 0x48, 0x48, 0x50, 0x48, 0x48, 0x50, 0xff, 0x64, 0x00, 0x25, 0x00, 0x01,
    0x43, 0x72, 0x65, 0x61, 0x74, 0x65, 0x64, 0x20, 0x62, 0x79, 0x20, 0x4f, 0x70, 0x65, 0x6e, 0x4a,
    0x50, 0x45, 0x47, 0x20, 0x76, 0x65, 0x72, 0x73, 0x69, 0x6f, 0x6e, 0x20, 0x32, 0x2e, 0x35, 0x2e,
    0x34, 0xff, 0x90, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x00, 0x01, 0xff, 0x93, 0xcf,
    0xb4, 0x08, 0x08, 0x3f, 0xc0, 0x7c, 0x20, 0xc3, 0xea, 0x02, 0x00, 0x03, 0x04, 0x3f, 0xc0, 0x3a,
    0x1c, 0x1f, 0x38, 0x30, 0x0c, 0xff, 0x7f, 0x0b, 0x3d, 0x87, 0xc0, 0x11, 0x40, 0xf9, 0x01, 0x80,
    0x22, 0x17, 0x03, 0x7f, 0xe7, 0xff, 0xd9,
];

#[tokio::test]
async fn compressed_transfer_syntaxes_and_wado_accept_negotiation() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let app = build_router(store.clone(), None);

    let study_uid = "1.2.826.0.1.3680043.10.5432.7700";

    // Build 16x16 16-bit lossless test pattern (256 pixels = 512 bytes)
    let mut raw_16 = Vec::with_capacity(16 * 16 * 2);
    for i in 0u16..(16 * 16) {
        let v = 300 + (i * 11) % 900;
        raw_16.extend_from_slice(&v.to_le_bytes());
    }

    // 1. Deflated Explicit VR Little Endian (1.2.840.10008.1.2.1.99)
    let mut deflated_ds_obj = build_uncompressed_test_obj(
        study_uid,
        &format!("{study_uid}.1"),
        &format!("{study_uid}.1.1"),
        16,
        16,
        16,
        raw_16.clone(),
    );
    deflated_ds_obj
        .transcode(&DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN.erased())
        .unwrap();
    let mut deflated_ds_bytes = Vec::new();
    deflated_ds_obj.write_all(&mut deflated_ds_bytes).unwrap();

    // 2. Deflated Image Frame Compression (1.2.840.10008.1.2.8.1)
    let mut deflated_frame_obj = build_uncompressed_test_obj(
        study_uid,
        &format!("{study_uid}.2"),
        &format!("{study_uid}.2.1"),
        16,
        16,
        16,
        raw_16.clone(),
    );
    deflated_frame_obj
        .transcode(&DEFLATED_IMAGE_FRAME_COMPRESSION.erased())
        .unwrap();
    let mut deflated_frame_bytes = Vec::new();
    deflated_frame_obj
        .write_all(&mut deflated_frame_bytes)
        .unwrap();

    // 3. RLE Lossless (1.2.840.10008.1.2.5)
    let rle_frag = encode_rle_lossless_frame(&raw_16, 16, 16, 1, 16).unwrap();
    let mut rle_inner = (*build_uncompressed_test_obj(
        study_uid,
        &format!("{study_uid}.3"),
        &format!("{study_uid}.3.1"),
        16,
        16,
        16,
        raw_16.clone(),
    ))
    .clone();
    rle_inner.put_element(DataElement::new_with_len(
        tags::PIXEL_DATA,
        VR::OB,
        Length::UNDEFINED,
        PixelFragmentSequence::new(vec![], vec![rle_frag]),
    ));
    let rle_obj = rle_inner
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(TS_RLE_LOSSLESS)
                .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(format!("{study_uid}.3.1")),
        )
        .unwrap();
    let mut rle_bytes = Vec::new();
    rle_obj.write_all(&mut rle_bytes).unwrap();

    // 4. JPEG Baseline 8-bit (1.2.840.10008.1.2.4.50)
    let raw_8: Vec<u8> = (0..16 * 16).map(|i| ((i * 7) % 256) as u8).collect();
    let mut jpeg_obj = build_uncompressed_test_obj(
        study_uid,
        &format!("{study_uid}.4"),
        &format!("{study_uid}.4.1"),
        16,
        16,
        8,
        raw_8,
    );
    jpeg_obj.transcode(&JPEG_BASELINE.erased()).unwrap();
    let mut jpeg_bytes = Vec::new();
    jpeg_obj.write_all(&mut jpeg_bytes).unwrap();

    // 5. JPEG XL Lossless (1.2.840.10008.1.2.4.110)
    let mut jxl_obj = build_uncompressed_test_obj(
        study_uid,
        &format!("{study_uid}.5"),
        &format!("{study_uid}.5.1"),
        16,
        16,
        16,
        raw_16.clone(),
    );
    jxl_obj.transcode(&JPEG_XL_LOSSLESS.erased()).unwrap();
    let mut jxl_bytes = Vec::new();
    jxl_obj.write_all(&mut jxl_bytes).unwrap();

    // 6. JPEG 2000 Lossless (1.2.840.10008.1.2.4.90) decoded via cmake-free bundled OpenJPEG (openjpeg-sys)
    let mut j2k_inner = (*build_uncompressed_test_obj(
        study_uid,
        &format!("{study_uid}.6"),
        &format!("{study_uid}.6.1"),
        8,
        8,
        8,
        vec![0u8; 64],
    ))
    .clone();
    j2k_inner.put_element(DataElement::new_with_len(
        tags::PIXEL_DATA,
        VR::OB,
        Length::UNDEFINED,
        PixelFragmentSequence::new(vec![], vec![J2K_LOSSLESS_8X8_RAMP.to_vec()]),
    ));
    let j2k_obj = j2k_inner
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::JPEG2000_LOSSLESS)
                .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(format!("{study_uid}.6.1")),
        )
        .unwrap();
    let mut j2k_bytes = Vec::new();
    j2k_obj.write_all(&mut j2k_bytes).unwrap();

    // Ingest all 6 compressed DICOM objects via STOW-RS
    let boundary = "codec-stow-bnd";
    let mut stow_body = Vec::new();
    for part in [
        deflated_ds_bytes,
        deflated_frame_bytes,
        rle_bytes,
        jpeg_bytes,
        jxl_bytes,
        j2k_bytes,
    ] {
        stow_body.extend_from_slice(
            format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").as_bytes(),
        );
        stow_body.extend_from_slice(&part);
        stow_body.extend_from_slice(b"\r\n");
    }
    stow_body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let stow_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/dicomweb/studies")
                .header(
                    header::CONTENT_TYPE,
                    format!(
                        "multipart/related; type=\"application/dicom\"; boundary=\"{boundary}\""
                    ),
                )
                .body(Body::from(stow_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stow_res.status(), StatusCode::OK);
    let stow_json: serde_json::Value =
        serde_json::from_slice(&stow_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(stow_json["series_ingested"], 6);
    assert_eq!(stow_json["frames_ingested"], 6);

    // Verify lossless pixel fidelity on Deflated Dataset, Deflated Frame, RLE, JXL, and J2K (openjp2)
    for ser_idx in [1, 2, 3, 5] {
        let ser_uid = format!("{study_uid}.{ser_idx}");
        let sop_uid = format!("{ser_uid}.1");
        let blobs = store
            .read_frame_blobs(study_uid, &ser_uid, &sop_uid, &[1], None)
            .await
            .unwrap();
        assert_eq!(
            blobs[0].bytes, raw_16,
            "lossless decode mismatch on series {ser_idx}"
        );
    }

    let j2k_ser = format!("{study_uid}.6");
    let j2k_sop = format!("{j2k_ser}.1");
    let j2k_blobs = store
        .read_frame_blobs(study_uid, &j2k_ser, &j2k_sop, &[1], None)
        .await
        .unwrap();
    let expected_ramp: Vec<u8> = (0u8..64).collect();
    assert_eq!(j2k_blobs[0].bytes, expected_ramp);

    // Verify JPEG Baseline decoded to 256 bytes (8-bit 16x16)
    let jpeg_ser = format!("{study_uid}.4");
    let jpeg_sop = format!("{jpeg_ser}.1");
    let jpeg_blobs = store
        .read_frame_blobs(study_uid, &jpeg_ser, &jpeg_sop, &[1], None)
        .await
        .unwrap();
    assert_eq!(jpeg_blobs[0].bytes.len(), 256);

    // Verify WADO-RS Accept negotiation on series 1
    let s1 = format!("{study_uid}.1");
    let sop1 = format!("{s1}.1");
    let frame_url = format!("/dicomweb/studies/{study_uid}/series/{s1}/instances/{sop1}/frames/1");

    // 1) Cornerstone3D wildcard -> Explicit VR Little Endian
    let wild_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&frame_url)
                .header(
                    header::ACCEPT,
                    "multipart/related; type=application/octet-stream; transfer-syntax=*",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wild_res.status(), StatusCode::OK);
    let wild_body = wild_res.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&wild_body[..120]).contains(TS_EXPLICIT_VR_LE));
    assert_eq!(
        extract_multipart_part(&wild_body, "tomo-boundary"),
        raw_16
    );

    // 2) RLE Lossless negotiation (1.2.840.10008.1.2.5) + round-trip decode check
    let rle_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&frame_url)
                .header(
                    header::ACCEPT,
                    format!("multipart/related; type=\"image/dicom-rle\"; transfer-syntax={TS_RLE_LOSSLESS}"),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rle_res.status(), StatusCode::OK);
    assert!(rle_res
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("image/dicom-rle"));
    let rle_resp_body = rle_res.into_body().collect().await.unwrap().to_bytes();
    let rle_part = extract_multipart_part(&rle_resp_body, "tomo-boundary");
    assert_eq!(
        rle_part,
        encode_rle_lossless_frame(&raw_16, 16, 16, 1, 16).unwrap()
    );

    // 3) Deflated Image Frame negotiation (1.2.840.10008.1.2.8.1) + raw inflate verify
    let def_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&frame_url)
                .header(
                    header::ACCEPT,
                    format!("multipart/related; type=\"application/octet-stream\"; transfer-syntax={TS_DEFLATED_IMAGE_FRAME}"),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(def_res.status(), StatusCode::OK);
    let def_body = def_res.into_body().collect().await.unwrap().to_bytes();
    let def_part = extract_multipart_part(&def_body, "tomo-boundary");
    let mut decoder = DeflateDecoder::new(def_part.as_slice());
    let mut inflated = Vec::new();
    decoder.read_to_end(&mut inflated).unwrap();
    assert_eq!(inflated, raw_16);

    // 4) Unsupported transfer syntax -> 406 Not Acceptable with supported list
    let res_406 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&frame_url)
                .header(
                    header::ACCEPT,
                    "multipart/related; type=\"image/jp2\"; transfer-syntax=1.2.840.10008.1.2.4.90",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_406.status(), StatusCode::NOT_ACCEPTABLE);
    let err_json: serde_json::Value =
        serde_json::from_slice(&res_406.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(
        err_json["supported_transfer_syntaxes"]
            .as_array()
            .unwrap()
            .len()
            >= 4
    );

    // 5) Range + compressed TS -> 406 Not Acceptable
    let range_rle_res = app
        .oneshot(
            Request::builder()
                .uri(&frame_url)
                .header(header::ACCEPT, "image/dicom-rle")
                .header(header::RANGE, "bytes=0-15")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(range_rle_res.status(), StatusCode::NOT_ACCEPTABLE);
}

#[tokio::test]
async fn enhanced_multiframe_and_dicom_seg_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));

    // 1. Seed phantom dataset (includes bit-packed Chest CT SEG overlay)
    let report = seed_phantoms_into_store(&store).await.unwrap();
    assert_eq!(report.series_ingested, 4);
    assert_eq!(
        report.frames_ingested,
        CT_SLICES + MR_SLICES + CT_SEG_FRAMES
    );

    // 2. Construct & ingest a 6-frame Enhanced Multi-Frame MR instance in reversed Z order
    let enh_study = "1.2.826.0.1.3680043.10.5432.6600";
    let enh_series = "1.2.826.0.1.3680043.10.5432.6600.1";
    let enh_sop = "1.2.826.0.1.3680043.10.5432.6600.1.1";

    let mut enh_obj = InMemDicomObject::new_empty();
    test_put_str(&mut enh_obj, tags::PATIENT_ID, VR::LO, "PAT-ENH-01");
    test_put_str(
        &mut enh_obj,
        tags::PATIENT_NAME,
        VR::PN,
        "Enhanced^MultiFrame",
    );
    test_put_str(&mut enh_obj, tags::STUDY_INSTANCE_UID, VR::UI, enh_study);
    test_put_str(&mut enh_obj, tags::SERIES_INSTANCE_UID, VR::UI, enh_series);
    test_put_str(&mut enh_obj, tags::SOP_INSTANCE_UID, VR::UI, enh_sop);
    test_put_str(
        &mut enh_obj,
        tags::SOP_CLASS_UID,
        VR::UI,
        uids::ENHANCED_MR_IMAGE_STORAGE,
    );
    test_put_str(&mut enh_obj, tags::MODALITY, VR::CS, "MR");
    test_put_str(
        &mut enh_obj,
        tags::SERIES_DESCRIPTION,
        VR::LO,
        "Enhanced Brain T2 Multi-Frame",
    );
    test_put_str(&mut enh_obj, tags::INSTANCE_NUMBER, VR::IS, "1");
    test_put_str(&mut enh_obj, tags::SERIES_NUMBER, VR::IS, "1");
    test_put_u16(&mut enh_obj, tags::ROWS, 16);
    test_put_u16(&mut enh_obj, tags::COLUMNS, 16);
    test_put_u16(&mut enh_obj, tags::SAMPLES_PER_PIXEL, 1);
    test_put_str(
        &mut enh_obj,
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        "MONOCHROME2",
    );
    test_put_u16(&mut enh_obj, tags::BITS_ALLOCATED, 16);
    test_put_u16(&mut enh_obj, tags::BITS_STORED, 12);
    test_put_u16(&mut enh_obj, tags::HIGH_BIT, 11);
    test_put_u16(&mut enh_obj, tags::PIXEL_REPRESENTATION, 0);
    test_put_str(&mut enh_obj, tags::NUMBER_OF_FRAMES, VR::IS, "6");

    let mut shared = InMemDicomObject::new_empty();
    let mut orient = InMemDicomObject::new_empty();
    test_put_str(
        &mut orient,
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        "1\\0\\0\\0\\1\\0",
    );
    shared.put_element(DataElement::new(
        tags::PLANE_ORIENTATION_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![orient], Length::UNDEFINED),
    ));
    let mut measures = InMemDicomObject::new_empty();
    test_put_str(&mut measures, tags::PIXEL_SPACING, VR::DS, "0.9\\0.9");
    test_put_str(&mut measures, tags::SLICE_THICKNESS, VR::DS, "3.0");
    shared.put_element(DataElement::new(
        tags::PIXEL_MEASURES_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![measures], Length::UNDEFINED),
    ));
    enh_obj.put_element(DataElement::new(
        tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![shared], Length::UNDEFINED),
    ));

    let z_order = [5usize, 3, 1, 4, 2, 0];
    let mut pf_items = Vec::with_capacity(6);
    let mut enh_pixels = Vec::with_capacity(6 * 16 * 16 * 2);
    for &z_idx in &z_order {
        let z_mm = (z_idx as f64) * 3.0;
        let mut fg = InMemDicomObject::new_empty();
        let mut ppos = InMemDicomObject::new_empty();
        test_put_str(
            &mut ppos,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            &format!("-7.2\\-7.2\\{z_mm:.2}"),
        );
        fg.put_element(DataElement::new(
            tags::PLANE_POSITION_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![ppos], Length::UNDEFINED),
        ));
        let mut voi = InMemDicomObject::new_empty();
        test_put_str(
            &mut voi,
            tags::WINDOW_CENTER,
            VR::DS,
            &(400 + (z_idx as i32) * 25).to_string(),
        );
        test_put_str(&mut voi, tags::WINDOW_WIDTH, VR::DS, "800");
        fg.put_element(DataElement::new(
            tags::FRAME_VOILUT_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![voi], Length::UNDEFINED),
        ));
        pf_items.push(fg);

        let val = 200u16 + (z_idx as u16) * 50;
        for _ in 0..(16 * 16) {
            enh_pixels.extend_from_slice(&val.to_le_bytes());
        }
    }
    enh_obj.put_element(DataElement::new(
        tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(pf_items, Length::UNDEFINED),
    ));
    enh_obj.put_element(DataElement::new(
        tags::PIXEL_DATA,
        VR::OW,
        PrimitiveValue::from(enh_pixels),
    ));

    let enh_file = enh_obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(uids::ENHANCED_MR_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(enh_sop),
        )
        .unwrap();
    let mut enh_bytes = Vec::new();
    enh_file.write_all(&mut enh_bytes).unwrap();

    let app = build_router(store.clone(), None);
    let ingest_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/dicomweb/studies")
                .header(header::CONTENT_TYPE, "application/dicom")
                .body(Body::from(enh_bytes))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ingest_res.status(), StatusCode::OK);

    // Check Enhanced Multi-Frame metadata retains functional groups and frames-manifest sorts by Z
    let meta_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{enh_study}/series/{enh_series}/metadata"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(meta_res.status(), StatusCode::OK);
    let meta_json: Vec<serde_json::Value> =
        serde_json::from_slice(&meta_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(meta_json.len(), 1);
    assert!(meta_json[0].get("52009229").is_some());
    assert_eq!(
        meta_json[0]["52009230"]["Value"].as_array().unwrap().len(),
        6
    );

    let manifest_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/studies/{enh_study}/series/{enh_series}/frames-manifest"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(manifest_res.status(), StatusCode::OK);
    let manifest_json: serde_json::Value =
        serde_json::from_slice(&manifest_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let enh_frames = manifest_json["frames"].as_array().unwrap();
    assert_eq!(enh_frames.len(), 6);
    for (idx, f) in enh_frames.iter().enumerate() {
        assert_eq!(f["slice_sort_index"], idx as i64);
        assert!((f["ipp_z"].as_f64().unwrap() - (idx as f64) * 3.0).abs() < 1e-4);
        assert!(
            (f["window_center"].as_f64().unwrap() - (400.0 + (idx as f64) * 25.0)).abs() < 1e-4
        );
    }

    // 3. Verify DICOM SEG overlay API + bit-packed mask pixel values on Chest CT slice 23
    let seg_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/segmentations"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seg_res.status(), StatusCode::OK);
    let seg_json: serde_json::Value =
        serde_json::from_slice(&seg_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let segs = seg_json["segmentations"].as_array().unwrap();
    assert_eq!(segs.len(), 1);
    let seg = &segs[0];
    assert_eq!(seg["seg_series_instance_uid"], CT_SEG_SERIES_UID);
    assert_eq!(seg["segmentation_type"], "BINARY");

    let segments = seg["segments"].as_array().unwrap();
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[0]["segment_label"], "RUL Nodule Solid Core");
    assert_eq!(segments[1]["segment_label"], "Ground-Glass Halo");

    // Verify CIELab round-trip preserved approximate red color [239, 68, 68]
    let lab = rgb_to_dicom_cielab(239, 68, 68);
    assert_eq!(lab.len(), 3);
    let c0 = segs[0]["segments"][0]["color_rgba"].as_array().unwrap();
    assert!((c0[0].as_i64().unwrap() - 239).abs() <= 4);
    assert!((c0[1].as_i64().unwrap() - 68).abs() <= 4);

    let slice23_sop = format!("{CT_SERIES_UID}.23");
    let seg_frames = seg["frames"].as_array().unwrap();
    assert_eq!(seg_frames.len(), CT_SEG_FRAMES);
    let core_slice23 = seg_frames
        .iter()
        .find(|f| {
            f["segment_number"] == 1 && f["referenced_sop_instance_uid"] == slice23_sop.as_str()
        })
        .expect("SEG core mapping for slice 23");
    let seg_frame_num = core_slice23["seg_frame_number"].as_i64().unwrap();
    let seg_sop = seg["seg_sop_instance_uid"].as_str().unwrap();

    // Fetch unpacked 8-bit SEG mask via WADO-RS
    let wado_seg_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SEG_SERIES_UID}/instances/{seg_sop}/frames/{seg_frame_num}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wado_seg_res.status(), StatusCode::OK);
    let seg_part = extract_multipart_part(
        &wado_seg_res.into_body().collect().await.unwrap().to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(seg_part.len(), CT_DIM * CT_DIM);
    // RUL nodule core (86, 51) == 255; distant normal right lung (96, 64) == 0
    assert_eq!(seg_part[86 * CT_DIM + 51], 255);
    assert_eq!(seg_part[96 * CT_DIM + 64], 0);

    // Ensure SEG frames are excluded from clinical CT similarity results
    let ct_sim_hits = store
        .find_similar_frames(CT_STUDY_UID, CT_SERIES_UID, &slice23_sop, 1, 12, true)
        .await
        .unwrap();
    assert!(ct_sim_hits
        .iter()
        .all(|h| h.series_instance_uid != CT_SEG_SERIES_UID));

    // Also verify sanity check on from_reader / SEGMENTATION_STORAGE_UID usage
    let parsed_check = from_reader(std::io::Cursor::new(
        std::fs::read(tmp.path().join("phantoms/chest_seg/rul_nodule_seg.dcm")).unwrap(),
    ))
    .unwrap();
    assert_eq!(
        parsed_check
            .element(tags::SOP_CLASS_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches('\0'),
        SEGMENTATION_STORAGE_UID
    );
}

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

#[tokio::test]
async fn measurement_tid1500_sr_stow_rs_round_trip_and_hybrid_search() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();
    let app = build_router(store.clone(), None);

    let frames = store
        .get_series_frame_descriptors(CT_STUDY_UID, CT_SERIES_UID)
        .await
        .unwrap();
    let target_frame = &frames[23];

    // 1. Validation rejects empty measurements array with 400 Bad Request
    let empty_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/measurements/sr"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/dicom")
                .body(Body::from(
                    serde_json::json!({
                        "series_description": "Empty SR",
                        "measurements": []
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_res.status(), StatusCode::BAD_REQUEST);

    // 2. Unknown parent series returns 404 Not Found
    let missing_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/1.2.3.4.999999/measurements/sr"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/dicom")
                .body(Body::from(
                    serde_json::json!({
                        "measurements": [{
                            "tool": "Length",
                            "label": "Missing",
                            "length_mm": 10.0
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_res.status(), StatusCode::NOT_FOUND);

    // 3. Serialize TID 1500 DICOM SR (Accept: application/dicom) & store via STOW-RS
    let sr_payload = serde_json::json!({
        "series_description": "Viewer Measurement Report (TID 1500)",
        "findings_note": "Spiculated RUL nodule shows 18.4 mm diameter requiring PET-CT correlation.",
        "measurements": [
            {
                "tool": "Length",
                "label": "RUL Index Lesion AX",
                "sop_instance_uid": target_frame.sop_instance_uid,
                "frame_number": target_frame.frame_number,
                "slice_z_mm": target_frame.ipp_z,
                "length_mm": 18.4,
                "unit": "mm",
                "points_world": [[-65.0, -12.0, target_frame.ipp_z], [-46.6, -12.0, target_frame.ipp_z]]
            },
            {
                "tool": "Bidirectional",
                "label": "RUL RECIST Target",
                "sop_instance_uid": target_frame.sop_instance_uid,
                "frame_number": target_frame.frame_number,
                "slice_z_mm": target_frame.ipp_z,
                "length_mm": 18.4,
                "width_mm": 14.1,
                "unit": "mm"
            },
            {
                "tool": "EllipticalROI",
                "label": "Core Attenuation ROI",
                "sop_instance_uid": target_frame.sop_instance_uid,
                "frame_number": target_frame.frame_number,
                "slice_z_mm": target_frame.ipp_z,
                "area_mm2": 142.5,
                "mean_hu": 42.3,
                "std_dev_hu": 18.7,
                "unit": "mm2"
            }
        ]
    });

    let sr_dcm_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/measurements/sr"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/dicom")
                .body(Body::from(sr_payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sr_dcm_res.status(), StatusCode::OK);
    assert_eq!(
        sr_dcm_res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/dicom"
    );
    let generated_series_uid = sr_dcm_res
        .headers()
        .get("x-series-instance-uid")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let dcm_bytes = sr_dcm_res.into_body().collect().await.unwrap().to_bytes();

    let parsed_dcm = from_reader(std::io::Cursor::new(&dcm_bytes)).unwrap();
    assert_eq!(
        parsed_dcm
            .element(tags::SOP_CLASS_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches('\0'),
        uids::COMPREHENSIVE_SR_STORAGE
    );

    let boundary = "sr-stow-boundary";
    let mut multipart = Vec::new();
    multipart.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Type: application/dicom\r\nContent-Length: {}\r\n\r\n",
            dcm_bytes.len()
        )
        .as_bytes(),
    );
    multipart.extend_from_slice(&dcm_bytes);
    multipart.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let stow_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/dicomweb/studies")
                .header(
                    header::CONTENT_TYPE,
                    format!(
                        "multipart/related; type=\"application/dicom\"; boundary=\"{boundary}\""
                    ),
                )
                .body(Body::from(multipart))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stow_res.status(), StatusCode::OK);
    let stow_json: serde_json::Value =
        serde_json::from_slice(&stow_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(stow_json["series_ingested"], 1);
    assert_eq!(stow_json["frames_ingested"], 0);

    // Hybrid search immediately retrieves the newly stored TID 1500 SR under CT_STUDY_UID
    let search_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/search?q=PET-CT+correlation&mode=hybrid")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search_res.status(), StatusCode::OK);
    let search_json: serde_json::Value =
        serde_json::from_slice(&search_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    let studies = search_json["studies"].as_array().unwrap();
    let ct_study = studies
        .iter()
        .find(|s| s["study_instance_uid"] == CT_STUDY_UID)
        .expect("CT study present in hybrid search after SR STOW-RS");
    let matching_sr = ct_study["series"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["series_instance_uid"] == generated_series_uid)
        .expect("Generated TID 1500 SR series present in study");
    assert_eq!(matching_sr["modality"], "SR");
    let sr_text = matching_sr["sr_text"].as_str().unwrap();
    assert!(sr_text.contains("RUL Index Lesion AX"));
    assert!(sr_text.contains("PET-CT correlation"));

    // 4. Direct JSON mode (Accept: application/json) ingests immediately without client STOW-RS
    let direct_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/measurements/sr"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "series_description": "Direct JSON Measurement SR",
                        "findings_note": "Followup bronchoscopy correlation recommended.",
                        "measurements": [{
                            "tool": "Length",
                            "label": "Halo Diameter",
                            "length_mm": 22.1,
                            "unit": "mm"
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(direct_res.status(), StatusCode::OK);
    let direct_json: serde_json::Value =
        serde_json::from_slice(&direct_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(direct_json["series_ingested"], 1);
    assert_eq!(direct_json["frames_ingested"], 0);
    let direct_series_uid = direct_json["series_instance_uid"].as_str().unwrap();
    assert!(direct_series_uid.starts_with("2.25."));

    let bm25_res = app
        .oneshot(
            Request::builder()
                .uri("/api/search?q=bronchoscopy+correlation&mode=bm25")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bm25_res.status(), StatusCode::OK);
    let bm25_json: serde_json::Value =
        serde_json::from_slice(&bm25_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let direct_found = bm25_json["studies"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["series"].as_array().unwrap().iter())
        .any(|ser| ser["series_instance_uid"] == direct_series_uid);
    assert!(direct_found);
}

#[tokio::test]
async fn wado_rs_rendered_png_jpeg_window_viewport_and_multipart() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();
    let app = build_router(store.clone(), None);

    let frames = store
        .get_series_frame_descriptors(CT_STUDY_UID, CT_SERIES_UID)
        .await
        .unwrap();
    let sop1 = &frames[0].sop_instance_uid;
    let sop_mid = &frames[frames.len() / 2].sop_instance_uid;

    // 1. Default Accept + series-level /rendered renders middle slice as PNG
    let series_png_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/rendered?window=-600,1500&viewport=128,128&iccprofile=srgb"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(series_png_res.status(), StatusCode::OK);
    assert_eq!(
        series_png_res.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert!(series_png_res.headers().contains_key(header::CACHE_CONTROL));
    let series_png_bytes = series_png_res
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    assert!(series_png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    // 2. Instance /rendered returns JPEG when Accept prefers image/jpeg with SIGMOID VOI LUT
    let inst_jpeg_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{sop_mid}/rendered?window=-600,1500,SIGMOID&viewport=96,96&quality=70"
                ))
                .header(header::ACCEPT, "image/png;q=0.4, image/jpeg;q=0.95")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inst_jpeg_res.status(), StatusCode::OK);
    assert_eq!(
        inst_jpeg_res.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/jpeg"
    );
    let inst_jpeg_bytes = inst_jpeg_res
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    assert!(inst_jpeg_bytes.starts_with(&[0xff, 0xd8]));
    assert!(inst_jpeg_bytes.ends_with(&[0xff, 0xd9]));

    // 3. Explicit /frames/1/rendered honors viewport scaling (exact PNG IHDR dimensions)
    let frame_png_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{sop1}/frames/1/rendered?viewport=64,96"
                ))
                .header(header::ACCEPT, "image/png")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(frame_png_res.status(), StatusCode::OK);
    let frame_png_bytes = frame_png_res
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    assert!(frame_png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let w = u32::from_be_bytes(frame_png_bytes[16..20].try_into().unwrap());
    let h = u32::from_be_bytes(frame_png_bytes[20..24].try_into().unwrap());
    assert_eq!((w, h), (64, 64));

    // 4. Multi-frame /frames/1,1/rendered returns multipart/related image/jpeg
    let multi_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{sop1}/frames/1,1/rendered"
                ))
                .header(header::ACCEPT, "multipart/related; type=\"image/jpeg\"")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(multi_res.status(), StatusCode::OK);
    let multi_ct = multi_res
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(multi_ct.starts_with("multipart/related; type=\"image/jpeg\""));
    let multi_bytes = multi_res.into_body().collect().await.unwrap().to_bytes();
    let part = extract_multipart_part(&multi_bytes, "tomo-boundary");
    assert!(part.starts_with(&[0xff, 0xd8]));

    // 5. Unsupported Accept triggers 406 Not Acceptable; invalid window/viewport/quality return 400
    let not_acc_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/rendered"
                ))
                .header(header::ACCEPT, "image/webp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(not_acc_res.status(), StatusCode::NOT_ACCEPTABLE);

    for bad_qs in [
        "window=40,-10",
        "window=40,400,BOGUS",
        "viewport=0,128",
        "quality=0",
        "iccprofile=cmyk",
    ] {
        let bad_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/rendered?{bad_qs}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            bad_res.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for {bad_qs}"
        );
    }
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
async fn streaming_multiframe_wado_rs_matches_individual_frames_byte_for_byte() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));

    let study_uid = "1.2.826.0.1.3680043.10.5432.8801";
    let series_uid = format!("{study_uid}.1");
    let sop_uid = format!("{series_uid}.1");
    let dim = 32usize;
    let total_frames = 20usize;

    let mut raw_frames = Vec::with_capacity(total_frames);
    let mut records = Vec::with_capacity(total_frames);
    for idx in 0..total_frames {
        let mut px = Vec::with_capacity(dim * dim * 2);
        for px_i in 0..(dim * dim) {
            let val = ((idx * 131 + px_i) & 0x0fff) as u16;
            px.extend_from_slice(&val.to_le_bytes());
        }
        raw_frames.push(px.clone());
        records.push(FrameRecord {
            study_instance_uid: study_uid.to_string(),
            series_instance_uid: series_uid.clone(),
            sop_instance_uid: sop_uid.clone(),
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2.1".to_string(),
            instance_number: 1,
            frame_number: (idx + 1) as i32,
            slice_sort_index: idx as i32,
            rows: dim as i32,
            columns: dim as i32,
            samples_per_pixel: 1,
            bits_allocated: 16,
            bits_stored: 12,
            high_bit: 11,
            pixel_representation: 0,
            photometric_interpretation: "MONOCHROME2".to_string(),
            transfer_syntax_uid: TS_EXPLICIT_VR_LE.to_string(),
            rescale_slope: 1.0,
            rescale_intercept: -1024.0,
            window_center: 40.0,
            window_width: 400.0,
            slice_location: idx as f64 * 1.5,
            slice_thickness: 1.5,
            pixel_spacing_row_mm: 0.75,
            pixel_spacing_col_mm: 0.75,
            ipp_x: -50.0,
            ipp_y: -50.0,
            ipp_z: idx as f64 * 1.5,
            iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            dicom_json_header: r#"{"00280008":{"vr":"IS","Value":["20"]}}"#.to_string(),
            frame_embedding: None,
            pixel_bytes: px,
            embedding_model: None,
        });
    }

    store
        .ingest(&[IngestedSeries {
            series: SeriesRecord {
                study_instance_uid: study_uid.to_string(),
                series_instance_uid: series_uid.clone(),
                patient_id: "STREAM-01".to_string(),
                patient_name: "Stream^Patient".to_string(),
                accession_number: "ACC-STREAM".to_string(),
                study_date: "20261128".to_string(),
                study_description: "Enhanced CT MultiFrame Stream".to_string(),
                modality: "CT".to_string(),
                body_part_examined: "CHEST".to_string(),
                series_number: 1,
                series_description: "Stream Volume".to_string(),
                instance_count: 1,
                frame_count: total_frames as i32,
                rows: dim as i32,
                columns: dim as i32,
                spacing_x_mm: 0.75,
                spacing_y_mm: 0.75,
                spacing_z_mm: 1.5,
                window_center_default: 40.0,
                window_width_default: 400.0,
                is_volumetric: true,
                sr_text: String::new(),
                searchable_text: "STREAM-01 CT Chest".to_string(),
                series_embedding: None,
                thumbnail_png: None,
                updated_at_micros: 1_764_180_000_000_000,
                embedding_model: None,
                cohort_tags: Vec::new(),
                ..Default::default()
            },
            frames: records,
        }])
        .await
        .unwrap();

    let app = build_router(store.clone(), None);
    let all_list = (1..=total_frames)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",");

    // 1. All 20 frames across chunk boundary (WADO_STREAM_CHUNK_FRAMES = 8) ExplicitVRLittleEndian
    let res_raw = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/frames/{all_list}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_raw.status(), StatusCode::OK);
    let body_raw = res_raw.into_body().collect().await.unwrap().to_bytes();
    let expected_raw_parts: Vec<(&str, &[u8])> = raw_frames
        .iter()
        .map(|b| {
            (
                "application/octet-stream; transfer-syntax=1.2.840.10008.1.2.1",
                b.as_slice(),
            )
        })
        .collect();
    assert_eq!(
        body_raw.as_ref(),
        encode_multipart_related("tomo-boundary", &expected_raw_parts).as_slice()
    );

    // 2. Duplicate / out-of-order frames (`3,1,3`) preserve requested order & bytes
    let res_dup = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/frames/3,1,3"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_dup.status(), StatusCode::OK);
    let parts_dup = split_multipart_related(
        &res_dup.into_body().collect().await.unwrap().to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(parts_dup.len(), 3);
    assert_eq!(parts_dup[0].as_ref(), raw_frames[2].as_slice());
    assert_eq!(parts_dup[1].as_ref(), raw_frames[0].as_slice());
    assert_eq!(parts_dup[2].as_ref(), raw_frames[2].as_slice());

    // 3. Streaming RLELossless (1..20)
    let res_rle = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/frames/{all_list}"
                ))
                .header(
                    header::ACCEPT,
                    format!("multipart/related; type=\"image/dicom-rle\"; transfer-syntax={TS_RLE_LOSSLESS}"),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_rle.status(), StatusCode::OK);
    let parts_rle = split_multipart_related(
        &res_rle.into_body().collect().await.unwrap().to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(parts_rle.len(), total_frames);
    for (idx, part) in parts_rle.iter().enumerate() {
        let expected = encode_rle_lossless_frame(&raw_frames[idx], dim, dim, 1, 16).unwrap();
        assert_eq!(part.as_ref(), expected.as_slice());
    }

    // 4. Streaming DeflatedImageFrame (1..5)
    let res_deflate = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/frames/1,2,3,4,5"
                ))
                .header(
                    header::ACCEPT,
                    format!(
                        "multipart/related; type=\"application/octet-stream\"; transfer-syntax={TS_DEFLATED_IMAGE_FRAME}"
                    ),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_deflate.status(), StatusCode::OK);
    let parts_deflate = split_multipart_related(
        &res_deflate.into_body().collect().await.unwrap().to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(parts_deflate.len(), 5);
    for (idx, part) in parts_deflate.iter().enumerate() {
        let expected = encode_deflated_image_frame(&raw_frames[idx]).unwrap();
        assert_eq!(part.as_ref(), expected.as_slice());
    }

    // 5. Missing frame rejects upfront with 404 before streaming 200 OK
    let res_missing = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/frames/1,999"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_missing.status(), StatusCode::NOT_FOUND);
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

#[tokio::test]
async fn dimse_c_echo_c_store_deid_and_strict_ae_end_to_end() {
    // 1. Start DIMSE SCP on ephemeral TCP port
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scp_addr = listener.local_addr().unwrap();
    let scp_task = tokio::spawn(serve_dimse_scp(
        listener,
        store.clone(),
        DimseConfig::default(),
    ));

    // C-ECHO verification
    let echo_status = send_c_echo(scp_addr, "MODALITY_SCU", "TOMO")
        .await
        .unwrap();
    assert_eq!(echo_status, 0);

    // Generate full CT + SR + 16-frame SEG + MR phantom .dcm files and push via C-STORE
    let dcm_dir = tmp.path().join("dimse_phantoms");
    let paths = generate_phantom_dicom_files(&dcm_dir).unwrap();
    let mut raw_files = Vec::with_capacity(paths.len() + 1);
    for p in &paths {
        raw_files.push(std::fs::read(p).unwrap());
    }

    // Also build a compressed RLELossless CT slice pushed over DIMSE C-STORE
    let rle_sop = "1.2.826.0.1.3680043.10.5432.7701.1.1";
    let rle_study = "1.2.826.0.1.3680043.10.5432.7701";
    let rle_series = "1.2.826.0.1.3680043.10.5432.7701.1";
    let mut rle_pixels = Vec::with_capacity(32 * 32 * 2);
    for i in 0..(32 * 32) {
        let val = ((1024 + (i % 64)) as u16).to_le_bytes();
        rle_pixels.extend_from_slice(&val);
    }
    let encoded_rle = encode_rle_lossless_frame(&rle_pixels, 32, 32, 1, 16).unwrap();
    let mut rle_obj = InMemDicomObject::new_empty();
    rle_obj.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(rle_study),
    ));
    rle_obj.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(rle_series),
    ));
    rle_obj.put_element(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(rle_sop),
    ));
    rle_obj.put_element(DataElement::new(
        tags::SOP_CLASS_UID,
        VR::UI,
        PrimitiveValue::from(uids::CT_IMAGE_STORAGE),
    ));
    rle_obj.put_element(DataElement::new(
        tags::PATIENT_ID,
        VR::LO,
        PrimitiveValue::from("DIMSE-RLE"),
    ));
    rle_obj.put_element(DataElement::new(
        tags::PATIENT_NAME,
        VR::PN,
        PrimitiveValue::from("Dimse^Compressed"),
    ));
    rle_obj.put_element(DataElement::new(
        tags::MODALITY,
        VR::CS,
        PrimitiveValue::from("CT"),
    ));
    rle_obj.put_element(DataElement::new(
        tags::SERIES_NUMBER,
        VR::IS,
        PrimitiveValue::from("1"),
    ));
    rle_obj.put_element(DataElement::new(
        tags::INSTANCE_NUMBER,
        VR::IS,
        PrimitiveValue::from("1"),
    ));
    rle_obj.put_element(DataElement::new(
        tags::ROWS,
        VR::US,
        PrimitiveValue::from(32u16),
    ));
    rle_obj.put_element(DataElement::new(
        tags::COLUMNS,
        VR::US,
        PrimitiveValue::from(32u16),
    ));
    rle_obj.put_element(DataElement::new(
        tags::SAMPLES_PER_PIXEL,
        VR::US,
        PrimitiveValue::from(1u16),
    ));
    rle_obj.put_element(DataElement::new(
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        PrimitiveValue::from("MONOCHROME2"),
    ));
    rle_obj.put_element(DataElement::new(
        tags::BITS_ALLOCATED,
        VR::US,
        PrimitiveValue::from(16u16),
    ));
    rle_obj.put_element(DataElement::new(
        tags::BITS_STORED,
        VR::US,
        PrimitiveValue::from(12u16),
    ));
    rle_obj.put_element(DataElement::new(
        tags::HIGH_BIT,
        VR::US,
        PrimitiveValue::from(11u16),
    ));
    rle_obj.put_element(DataElement::new(
        tags::PIXEL_REPRESENTATION,
        VR::US,
        PrimitiveValue::from(0u16),
    ));
    rle_obj.put_element(DataElement::new_with_len(
        tags::PIXEL_DATA,
        VR::OB,
        Length::UNDEFINED,
        PixelFragmentSequence::new(vec![], vec![encoded_rle]),
    ));
    let rle_file = rle_obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::RLE_LOSSLESS)
                .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(rle_sop),
        )
        .unwrap();
    let mut rle_bytes = Vec::new();
    rle_file.write_all(&mut rle_bytes).unwrap();
    raw_files.push(rle_bytes);

    let refs: Vec<&[u8]> = raw_files.iter().map(Vec::as_slice).collect();
    let statuses = send_c_store_part10_batch(scp_addr, "CT_SCANNER", "TOMO", &refs)
        .await
        .unwrap();
    assert_eq!(statuses.len(), raw_files.len());
    assert!(
        statuses.iter().all(|&s| s == 0),
        "expected all 0x0000 statuses, got {statuses:?}"
    );

    // Verify immediate queryability via HTTP Hybrid Search & pixel-exact WADO-RS
    let app = build_router(store.clone(), None);
    let search_hits = store
        .search_series_with_mode(
            Some("spiculated nodule"),
            None,
            None,
            10,
            SearchMode::Hybrid,
        )
        .await
        .unwrap();
    assert_eq!(search_hits[0].study_instance_uid, CT_STUDY_UID);

    let wado_rle = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{rle_study}/series/{rle_series}/instances/{rle_sop}/frames/1"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wado_rle.status(), StatusCode::OK);
    let rle_body = wado_rle.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        extract_multipart_part(&rle_body, "tomo-boundary"),
        rle_pixels
    );

    scp_task.abort();

    // 2. Strict AE Title rejection + PS3.15 De-identification during DIMSE C-STORE
    let tmp_strict = TempDir::new().unwrap();
    let strict_store = Arc::new(DicomLanceStore::new(tmp_strict.path()));
    let strict_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let strict_addr = strict_listener.local_addr().unwrap();
    let strict_cfg = DimseConfig {
        ae_title: "STRICT_PACS".to_string(),
        strict_ae_title: true,
        deid: DeidConfig {
            enabled: true,
            salt: "dimse-salt-test".to_string(),
            ..DeidConfig::default()
        },
        ..DimseConfig::default()
    };
    let strict_task = tokio::spawn(serve_dimse_scp(
        strict_listener,
        strict_store.clone(),
        strict_cfg,
    ));

    let rejected = send_c_echo(strict_addr, "SCU", "WRONG_AE").await;
    assert!(matches!(
        rejected,
        Err(DimseError::Rejected {
            result: 1,
            reason: 7,
            ..
        })
    ));

    let single_dcm = [raw_files[0].as_slice()];
    let ok_deid = send_c_store_part10_batch(strict_addr, "SCU", "STRICT_PACS", &single_dcm)
        .await
        .unwrap();
    assert_eq!(ok_deid, vec![0]);

    let anon_studies = strict_store
        .search_series(None, None, None, 10)
        .await
        .unwrap();
    assert_eq!(anon_studies.len(), 1);
    assert_ne!(anon_studies[0].study_instance_uid, CT_STUDY_UID);
    assert_ne!(anon_studies[0].patient_name, "Rivera^Elena");

    strict_task.abort();
}

#[tokio::test]
async fn qido_rs_full_hierarchy_filters_pagination_and_tags() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    let cfg = ServerConfig {
        dimse_ae_title: Some("TOMO".to_string()),
        dimse_port: Some(11112),
        ..ServerConfig::default()
    };
    let app = build_router_with_config(store.clone(), None, cfg);

    // /api/stats exposes DIMSE telemetry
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
    assert_eq!(stats_json["dimse_enabled"], true);
    assert_eq!(stats_json["dimse_ae_title"], "TOMO");
    assert_eq!(stats_json["dimse_port"], 11112);

    // 1. /dicomweb/studies with tag + keyword wildcards, ModalitiesInStudy, StudyDate range & limit/offset
    let st_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dicomweb/studies?PatientName=rivera*&StudyDate=20200101-20301231&ModalitiesInStudy=CT")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(st_res.status(), StatusCode::OK);
    let st_items: Vec<serde_json::Value> =
        serde_json::from_slice(&st_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(st_items.len(), 1);
    assert_eq!(st_items[0]["0020000D"]["Value"][0], CT_STUDY_UID);
    assert_eq!(
        st_items[0]["00081190"]["Value"][0],
        format!("/dicomweb/studies/{CT_STUDY_UID}")
    );

    let paged_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dicomweb/studies?limit=1&offset=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let paged: Vec<serde_json::Value> =
        serde_json::from_slice(&paged_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(paged.len(), 1);

    // 2. /dicomweb/series across all studies with Modality=SEG & BodyPartExamined
    let seg_series_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dicomweb/series?Modality=SEG&BodyPartExamined=CHEST&includefield=00100010")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seg_series_res.status(), StatusCode::OK);
    let seg_series: Vec<serde_json::Value> = serde_json::from_slice(
        &seg_series_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(seg_series.len(), 1);
    assert_eq!(seg_series[0]["0020000E"]["Value"][0], CT_SEG_SERIES_UID);
    assert_eq!(
        seg_series[0]["00100010"]["Value"][0]["Alphabetic"],
        "Rivera^Elena"
    );

    // 3. /dicomweb/studies/{study}/series?00080060=SR
    let sr_series_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series?00080060=SR"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sr_series_res.status(), StatusCode::OK);
    let sr_series: Vec<serde_json::Value> = serde_json::from_slice(
        &sr_series_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(sr_series.len(), 1);
    assert_eq!(sr_series[0]["00080060"]["Value"][0], "SR");

    // 4. /dicomweb/instances & study/series instance queries: InstanceNumber, SOPClassUID, multi-frame SEG aggregation
    let slice23_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances?InstanceNumber=23&includefield=all"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(slice23_res.status(), StatusCode::OK);
    let slice23: Vec<serde_json::Value> =
        serde_json::from_slice(&slice23_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(slice23.len(), 1);
    assert_eq!(
        slice23[0]["00080018"]["Value"][0],
        format!("{CT_SERIES_UID}.23")
    );
    assert_eq!(slice23[0]["00280008"]["Value"][0], 1);
    assert_eq!(slice23[0]["00080060"]["Value"][0], "CT");
    assert_eq!(
        slice23[0]["00100010"]["Value"][0]["Alphabetic"],
        "Rivera^Elena"
    );

    let seg_inst_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/instances?SOPClassUID={SEGMENTATION_STORAGE_UID}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seg_inst_res.status(), StatusCode::OK);
    let seg_insts: Vec<serde_json::Value> =
        serde_json::from_slice(&seg_inst_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(seg_insts.len(), 1);
    assert_eq!(seg_insts[0]["00280008"]["Value"][0], CT_SEG_FRAMES);

    let mr_inst_res = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{MR_STUDY_UID}/instances?limit=5&offset=2"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mr_inst_res.status(), StatusCode::OK);
    let mr_insts: Vec<serde_json::Value> =
        serde_json::from_slice(&mr_inst_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(mr_insts.len(), 5);
}

#[tokio::test]
async fn wado_rs_part10_retrieve_study_series_instance_round_trip() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();
    let app = build_router(store.clone(), None);

    let ct_sop23 = format!("{CT_SERIES_UID}.23");
    let inst_uri =
        format!("/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{ct_sop23}");

    // Compare retrieved single Part-10 object pixels against stored Lance blob
    let expected_raw = store
        .read_frame_blobs(CT_STUDY_UID, CT_SERIES_UID, &ct_sop23, &[1], None)
        .await
        .unwrap();

    // 1. Single-part application/dicom retrieval across ExplicitVRLE, ImplicitVRLE, Deflated & RLELossless
    for ts in [
        TS_EXPLICIT_VR_LE,
        TS_IMPLICIT_VR_LE,
        TS_DEFLATED_EXPLICIT_VR_LE,
        TS_RLE_LOSSLESS,
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&inst_uri)
                    .header(
                        header::ACCEPT,
                        format!("application/dicom; transfer-syntax={ts}"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "failed TS {ts}");
        let ct_hdr = res
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(ct_hdr.contains("application/dicom"), "got {ct_hdr}");
        assert!(ct_hdr.contains(ts), "got {ct_hdr}");
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[128..132], b"DICM");
        let obj = from_reader(std::io::Cursor::new(&bytes)).unwrap();
        assert_eq!(obj.meta().transfer_syntax(), ts);
        assert_eq!(
            obj.element(tags::SOP_INSTANCE_UID)
                .unwrap()
                .to_str()
                .unwrap(),
            ct_sop23
        );
        let px = obj.decode_pixel_data().unwrap();
        assert_eq!(px.data(), expected_raw[0].bytes.as_slice());
    }

    // 2. Default multipart/related instance retrieve & multi-frame DICOM SEG reconstruction
    let seg_sop = format!("{CT_SEG_SERIES_UID}.1");
    let seg_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SEG_SERIES_UID}/instances/{seg_sop}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seg_res.status(), StatusCode::OK);
    let seg_ct = seg_res
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(seg_ct.starts_with("multipart/related"), "got {seg_ct}");
    let seg_body = seg_res.into_body().collect().await.unwrap().to_bytes();
    let seg_parts = split_multipart_related(&seg_body, "tomo-boundary");
    assert_eq!(seg_parts.len(), 1);
    let seg_obj = from_reader(std::io::Cursor::new(&seg_parts[0])).unwrap();
    let seg_px = seg_obj.decode_pixel_data().unwrap();
    assert_eq!(seg_px.number_of_frames() as usize, CT_SEG_FRAMES);
    assert_eq!(seg_px.rows() as usize, CT_DIM);

    // 3. Series retrieve streams all 64 CT slices as multipart/related Part-10 objects
    let ser_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}"
                ))
                .header(
                    header::ACCEPT,
                    format!("multipart/related; type=\"application/dicom\"; transfer-syntax={TS_EXPLICIT_VR_LE}"),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ser_res.status(), StatusCode::OK);
    let ser_parts = split_multipart_related(
        &ser_res.into_body().collect().await.unwrap().to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(ser_parts.len(), CT_SLICES);
    for p in &ser_parts[..3] {
        assert_eq!(&p[128..132], b"DICM");
    }

    // 4. Study retrieve streams CT (64) + multi-frame SEG (1) = 65 instances; MR study = 48 instances
    let st_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/dicomweb/studies/{CT_STUDY_UID}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(st_res.status(), StatusCode::OK);
    let st_parts = split_multipart_related(
        &st_res.into_body().collect().await.unwrap().to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(st_parts.len(), CT_SLICES + 1);

    // 5. Upfront 406 & 404 validation
    let bad_accept = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&inst_uri)
                .header(
                    header::ACCEPT,
                    "application/dicom; transfer-syntax=1.2.840.10008.1.2.4.999",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_accept.status(), StatusCode::NOT_ACCEPTABLE);

    let single_part_on_study = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/dicomweb/studies/{CT_STUDY_UID}"))
                .header(header::ACCEPT, "application/dicom")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(single_part_on_study.status(), StatusCode::NOT_ACCEPTABLE);

    let missing = app
        .oneshot(
            Request::builder()
                .uri("/dicomweb/studies/1.2.826.999999.999999")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn dimse_c_find_and_c_get_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scp_addr = listener.local_addr().unwrap();
    let scp_task = tokio::spawn(serve_dimse_scp(
        listener,
        store.clone(),
        DimseConfig::default(),
    ));

    // 1. C-FIND STUDY level (wildcard PatientName + StudyDate range)
    let mut study_q = InMemDicomObject::new_empty();
    study_q.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("STUDY"),
    ));
    study_q.put_element(DataElement::new(
        tags::PATIENT_NAME,
        VR::PN,
        PrimitiveValue::from("rivera*"),
    ));
    study_q.put_element(DataElement::new(
        tags::STUDY_DATE,
        VR::DA,
        PrimitiveValue::from("20200101-20301231"),
    ));
    let study_hits = send_c_find(
        scp_addr,
        "OHIF_SCU",
        "TOMO",
        STUDY_ROOT_QR_FIND_UID,
        &study_q,
    )
    .await
    .unwrap();
    assert_eq!(study_hits.len(), 1);
    assert_eq!(
        study_hits[0]
            .element(tags::STUDY_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap(),
        CT_STUDY_UID
    );
    assert_eq!(
        study_hits[0]
            .element(tags::RETRIEVE_AE_TITLE)
            .unwrap()
            .to_str()
            .unwrap(),
        "TOMO"
    );

    // 2. C-FIND PATIENT level (Patient Root)
    let mut pat_q = InMemDicomObject::new_empty();
    pat_q.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("PATIENT"),
    ));
    let pat_hits = send_c_find(
        scp_addr,
        "OHIF_SCU",
        "TOMO",
        PATIENT_ROOT_QR_FIND_UID,
        &pat_q,
    )
    .await
    .unwrap();
    assert_eq!(pat_hits.len(), 2);

    // 3. C-FIND SERIES level (Modality=SEG and Modality=SR both discoverable)
    let mut seg_q = InMemDicomObject::new_empty();
    seg_q.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("SERIES"),
    ));
    seg_q.put_element(DataElement::new(
        tags::MODALITY,
        VR::CS,
        PrimitiveValue::from("SEG"),
    ));
    let seg_hits = send_c_find(
        scp_addr,
        "SCU",
        "TOMO",
        STUDY_ROOT_QR_FIND_UID,
        &seg_q,
    )
    .await
    .unwrap();
    assert_eq!(seg_hits.len(), 1);
    assert_eq!(
        seg_hits[0]
            .element(tags::SERIES_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap(),
        CT_SEG_SERIES_UID
    );

    let mut sr_q = InMemDicomObject::new_empty();
    sr_q.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("SERIES"),
    ));
    sr_q.put_element(DataElement::new(
        tags::MODALITY,
        VR::CS,
        PrimitiveValue::from("SR"),
    ));
    let sr_hits = send_c_find(scp_addr, "SCU", "TOMO", STUDY_ROOT_QR_FIND_UID, &sr_q)
        .await
        .unwrap();
    assert_eq!(sr_hits.len(), 1);
    assert_eq!(
        sr_hits[0]
            .element(tags::SERIES_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap(),
        CT_SR_SERIES_UID
    );

    // 4. C-FIND IMAGE level (CT slice #23)
    let ct_sop23 = format!("{CT_SERIES_UID}.23");
    let mut img_q = InMemDicomObject::new_empty();
    img_q.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("IMAGE"),
    ));
    img_q.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(CT_STUDY_UID),
    ));
    img_q.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(CT_SERIES_UID),
    ));
    img_q.put_element(DataElement::new(
        tags::INSTANCE_NUMBER,
        VR::IS,
        PrimitiveValue::from("23"),
    ));
    let img_hits = send_c_find(
        scp_addr,
        "SCU",
        "TOMO",
        STUDY_ROOT_QR_FIND_UID,
        &img_q,
    )
    .await
    .unwrap();
    assert_eq!(img_hits.len(), 1);
    assert_eq!(
        img_hits[0]
            .element(tags::SOP_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap(),
        ct_sop23
    );

    // 5. Invalid/missing QueryRetrieveLevel returns DIMSE 0xA900 error
    let bad_q = InMemDicomObject::new_empty();
    assert!(send_c_find(
        scp_addr,
        "SCU",
        "TOMO",
        STUDY_ROOT_QR_FIND_UID,
        &bad_q
    )
    .await
    .is_err());

    // 6. C-GET IMAGE level for single CT slice 23 + verify exact pixel bytes
    let mut get_ct_img = InMemDicomObject::new_empty();
    get_ct_img.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("IMAGE"),
    ));
    get_ct_img.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(CT_STUDY_UID),
    ));
    get_ct_img.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(CT_SERIES_UID),
    ));
    get_ct_img.put_element(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(ct_sop23.as_str()),
    ));
    let ct_res = send_c_get(
        scp_addr,
        "WORKSTATION",
        "TOMO",
        STUDY_ROOT_QR_GET_UID,
        &get_ct_img,
        &[uids::CT_IMAGE_STORAGE],
        TS_EXPLICIT_VR_LE,
    )
    .await
    .unwrap();
    assert_eq!(ct_res.final_status, 0x0000);
    assert_eq!(ct_res.completed, 1);
    assert_eq!(ct_res.failed, 0);
    assert_eq!(ct_res.instances.len(), 1);
    let expected_ct = store
        .read_frame_blobs(CT_STUDY_UID, CT_SERIES_UID, &ct_sop23, &[1], None)
        .await
        .unwrap();
    let rec_ct = from_reader(std::io::Cursor::new(&ct_res.instances[0])).unwrap();
    assert_eq!(
        rec_ct.decode_pixel_data().unwrap().data(),
        expected_ct[0].bytes.as_slice()
    );

    // 7. C-GET SERIES level for MR (48 slices) & compressed RLELossless multi-frame SEG
    let mut get_mr_ser = InMemDicomObject::new_empty();
    get_mr_ser.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("SERIES"),
    ));
    get_mr_ser.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(MR_STUDY_UID),
    ));
    get_mr_ser.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(MR_SERIES_UID),
    ));
    let mr_res = send_c_get(
        scp_addr,
        "WORKSTATION",
        "TOMO",
        STUDY_ROOT_QR_GET_UID,
        &get_mr_ser,
        &[uids::MR_IMAGE_STORAGE],
        TS_EXPLICIT_VR_LE,
    )
    .await
    .unwrap();
    assert_eq!(mr_res.final_status, 0x0000);
    assert_eq!(mr_res.completed as usize, MR_SLICES);
    assert_eq!(mr_res.instances.len(), MR_SLICES);

    let mut get_seg_ser = InMemDicomObject::new_empty();
    get_seg_ser.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("SERIES"),
    ));
    get_seg_ser.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(CT_SEG_SERIES_UID),
    ));
    let seg_get = send_c_get(
        scp_addr,
        "WORKSTATION",
        "TOMO",
        STUDY_ROOT_QR_GET_UID,
        &get_seg_ser,
        &[SEGMENTATION_STORAGE_UID],
        TS_RLE_LOSSLESS,
    )
    .await
    .unwrap();
    assert_eq!(seg_get.final_status, 0x0000);
    assert_eq!(seg_get.completed, 1);
    let rec_seg = from_reader(std::io::Cursor::new(&seg_get.instances[0])).unwrap();
    assert_eq!(rec_seg.meta().transfer_syntax(), TS_RLE_LOSSLESS);
    assert_eq!(
        rec_seg.decode_pixel_data().unwrap().number_of_frames() as usize,
        CT_SEG_FRAMES
    );

    // 8. C-GET STUDY when client only accepts CT (omitting SEG SOP Class) completes cleanly with 0xB000 warning
    let mut get_ct_study = InMemDicomObject::new_empty();
    get_ct_study.put_element(DataElement::new(
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::from("STUDY"),
    ));
    get_ct_study.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(CT_STUDY_UID),
    ));
    let partial = send_c_get(
        scp_addr,
        "WORKSTATION",
        "TOMO",
        STUDY_ROOT_QR_GET_UID,
        &get_ct_study,
        &[uids::CT_IMAGE_STORAGE],
        TS_EXPLICIT_VR_LE,
    )
    .await
    .unwrap();
    assert_eq!(partial.final_status, DIMSE_STATUS_WARNING_SUBOPS_FAILURES);
    assert_eq!(partial.completed as usize, CT_SLICES);
    assert_eq!(partial.failed, 1);
    assert_eq!(partial.instances.len(), CT_SLICES);

    scp_task.abort();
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

struct AltNameEmbedder {
    inner: LocalMultimodalEmbedder,
}

impl Embedder for AltNameEmbedder {
    fn name(&self) -> &'static str {
        "alt-test-embedder-768"
    }

    fn embed_text<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Vec<f32>, EmbedError>> {
        self.inner.embed_text(text)
    }

    fn embed_frame<'a>(
        &'a self,
        frame: &'a FrameRecord,
        series_text: &'a str,
    ) -> BoxFuture<'a, Result<Vec<f32>, EmbedError>> {
        self.inner.embed_frame(frame, series_text)
    }

    fn embed_series<'a>(
        &'a self,
        series: &'a SeriesRecord,
        frames: &'a [FrameRecord],
    ) -> BoxFuture<'a, Result<Vec<f32>, EmbedError>> {
        self.inner.embed_series(series, frames)
    }
}

fn build_multipart_image_body(
    boundary: &str,
    field_name: &str,
    filename: &str,
    content_type: &str,
    payload: &[u8],
    extra_fields: &[(&str, &str)],
) -> Vec<u8> {
    let mut body = Vec::new();
    for (k, v) in extra_fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{field_name}\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(payload);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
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

struct SlowTestEmbedder {
    inner: LocalMultimodalEmbedder,
    delay: std::time::Duration,
}

impl Embedder for SlowTestEmbedder {
    fn name(&self) -> &'static str {
        "slow-test-embedder-768"
    }

    fn embed_text<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Vec<f32>, EmbedError>> {
        self.inner.embed_text(text)
    }

    fn embed_frame<'a>(
        &'a self,
        frame: &'a FrameRecord,
        series_text: &'a str,
    ) -> BoxFuture<'a, Result<Vec<f32>, EmbedError>> {
        Box::pin(async move {
            tokio::time::sleep(self.delay).await;
            self.inner.embed_frame(frame, series_text).await
        })
    }

    fn embed_series<'a>(
        &'a self,
        series: &'a SeriesRecord,
        frames: &'a [FrameRecord],
    ) -> BoxFuture<'a, Result<Vec<f32>, EmbedError>> {
        self.inner.embed_series(series, frames)
    }
}

async fn poll_job_until_terminal(app: &Router, job_id: &str) -> serde_json::Value {
    for _ in 0..200 {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/jobs/{job_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let json: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let st = json["status"].as_str().unwrap();
        if matches!(st, "succeeded" | "failed" | "cancelled") {
            return json;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for job {job_id} to reach terminal status");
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
async fn test_v09_dimse_cmove_durable_audit_and_study_zip_export() {
    let primary_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let audit_path = primary_dir.path().join("shared-audit.ndjson");

    let primary_store = Arc::new(DicomLanceStore::new(primary_dir.path()));
    let dest_store = Arc::new(DicomLanceStore::new(dest_dir.path()));
    seed_phantoms_into_store(&primary_store).await.unwrap();

    // Destination DICOM SCP receiving C-STORE sub-operations triggered by C-MOVE
    let dest_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dest_addr = dest_listener.local_addr().unwrap();
    let (_dest_tx, dest_rx) = tokio::sync::watch::channel(false);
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

    // Shared AuditSink between primary DIMSE SCP and Axum HTTP router
    let audit = Arc::new(tomo::audit::AuditSink::open(&audit_path).unwrap());
    let primary_metrics = Arc::new(AppMetrics::new());
    let mut move_dests = std::collections::BTreeMap::new();
    move_dests.insert("DEST_AE".to_string(), dest_addr.to_string());

    let primary_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_addr = primary_listener.local_addr().unwrap();
    let (primary_tx, primary_rx) = tokio::sync::watch::channel(false);
    let primary_dimse_cfg = DimseConfig {
        ae_title: "PRIMARY_AE".to_string(),
        strict_ae_title: true,
        move_destinations: move_dests,
        ..DimseConfig::default()
    };
    let primary_handle = tokio::spawn(tomo::dimse::serve_dimse_scp_with_audit_and_shutdown(
        primary_listener,
        primary_store.clone(),
        primary_dimse_cfg,
        Arc::clone(&primary_metrics),
        Arc::clone(&audit),
        primary_rx,
    ));

    // 1. Unknown MoveDestination AE returns 0xA801
    let unknown_res = tomo::dimse::send_c_move(
        primary_addr,
        "SCU_AE",
        "PRIMARY_AE",
        "UNKNOWN_AE",
        tomo::dimse::STUDY_ROOT_QR_MOVE_UID,
        &[
            (tags::QUERY_RETRIEVE_LEVEL, "STUDY"),
            (tags::STUDY_INSTANCE_UID, MR_STUDY_UID),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        unknown_res.status,
        tomo::dimse::DIMSE_STATUS_REFUSED_MOVE_DEST_UNKNOWN
    );

    // 2. Valid C-MOVE for Brain MR study forwards all MR slices to DEST_AE via C-STORE
    let ok_res = tomo::dimse::send_c_move(
        primary_addr,
        "SCU_AE",
        "PRIMARY_AE",
        "DEST_AE",
        tomo::dimse::STUDY_ROOT_QR_MOVE_UID,
        &[
            (tags::QUERY_RETRIEVE_LEVEL, "STUDY"),
            (tags::STUDY_INSTANCE_UID, MR_STUDY_UID),
        ],
    )
    .await
    .unwrap();
    assert_eq!(ok_res.status, 0x0000);
    assert_eq!(ok_res.completed as usize, MR_SLICES);
    assert_eq!(ok_res.failed, 0);

    let dest_mr_instances = dest_store
        .query_instances(Some(MR_STUDY_UID), Some(MR_SERIES_UID), None, None, None)
        .await
        .unwrap();
    assert_eq!(dest_mr_instances.len(), MR_SLICES);
    let dest_mr_series = dest_store
        .get_series_summary(MR_STUDY_UID, MR_SERIES_UID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dest_mr_series.frame_count as usize, MR_SLICES);

    // 3. HTTP ZIP study download returns valid PKZIP with manifest.json + DICOM Part-10 files
    let cfg = ServerConfig {
        audit_log_path: Some(audit_path.clone()),
        ..ServerConfig::default()
    };
    let app = tomo::api::build_router_with_metrics_jobs_and_audit(
        primary_store.clone(),
        None,
        cfg,
        Arc::clone(&primary_metrics),
        Arc::new(tomo::jobs::JobManager::new()),
        Arc::clone(&audit),
    );
    let zip_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/studies/{MR_STUDY_UID}/archive.zip"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(zip_res.status(), StatusCode::OK);
    assert_eq!(
        zip_res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/zip"
    );
    let zip_bytes = zip_res.into_body().collect().await.unwrap().to_bytes();
    let entries = tomo::part10::parse_zip_and_verify(&zip_bytes).unwrap();
    assert_eq!(entries.len(), 1 + MR_SLICES);
    assert_eq!(entries[0].0, "manifest.json");
    let manifest: serde_json::Value = serde_json::from_slice(&entries[0].1).unwrap();
    assert_eq!(manifest["study_instance_uid"], MR_STUDY_UID);
    assert_eq!(manifest["instance_count"], MR_SLICES);
    for (name, bytes) in &entries[1..] {
        assert!(name.ends_with(".dcm"));
        let obj = from_reader(bytes.as_slice()).unwrap();
        assert_eq!(
            obj.element(tags::STUDY_INSTANCE_UID)
                .unwrap()
                .to_str()
                .unwrap(),
            MR_STUDY_UID
        );
    }

    // 4. Shared AuditSink contains BOTH DIMSE C-MOVE and HTTP study_archive_export in one intact SHA-256 chain
    let audit_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/audit?limit=100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(audit_res.status(), StatusCode::OK);
    let audit_json: serde_json::Value =
        serde_json::from_slice(&audit_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(audit_json["chain_valid"], true);
    let events = audit_json["entries"].as_array().unwrap();
    assert!(events
        .iter()
        .any(|e| e["event"] == "dimse_command" && e["details"]["command"] == "c_move"));
    assert!(events
        .iter()
        .any(|e| e["event"] == "study_archive_export" && e["outcome"] == "ok"));
    assert_eq!(
        tomo::audit::verify_audit_file(&audit_path).unwrap(),
        audit_json["total_entries"].as_u64().unwrap() as usize
    );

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
    assert!(metrics_text.contains(&format!(
        "tomo_dimse_c_move_instances_sent_total {MR_SLICES}"
    )));

    let _ = primary_tx.send(true);
    let _ = _dest_tx.send(true);
    let _ = primary_handle.await;
    let _ = dest_handle.await;
}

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
async fn test_v011_wado_study_instance_metadata_and_series_delete() {
    let dir = tempfile::tempdir().unwrap();
    let audit_path = dir.path().join("v011-audit.ndjson");
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    let metrics = Arc::new(AppMetrics::new());
    let audit = Arc::new(tomo::audit::AuditSink::open(&audit_path).unwrap());
    let read_tok = "v011-read-token";
    let ann_tok = "v011-annotate-token";
    let admin_tok = "v011-admin-token";
    let cfg = ServerConfig {
        read_tokens: vec![read_tok.to_string()],
        annotate_tokens: vec![ann_tok.to_string()],
        admin_tokens: vec![admin_tok.to_string()],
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

    // 1. Study-level PS3.18 WADO-RS metadata covers all instances across CT + SEG + SR series
    let study_meta_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/dicomweb/studies/{CT_STUDY_UID}/metadata"))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(study_meta_res.status(), StatusCode::OK);
    assert_eq!(
        study_meta_res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/dicom+json")
    );
    let study_meta: Vec<serde_json::Value> = serde_json::from_slice(
        &study_meta_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    // 64 CT slices + 1 multi-frame SEG instance (SR has 0 frame rows)
    assert_eq!(study_meta.len(), CT_SLICES + 1);
    assert!(study_meta
        .iter()
        .any(|d| d["0020000E"]["Value"][0].as_str() == Some(CT_SERIES_UID)));
    assert!(study_meta
        .iter()
        .any(|d| d["0020000E"]["Value"][0].as_str() == Some(CT_SEG_SERIES_UID)));

    // 2. Instance-level PS3.18 WADO-RS metadata returns 1-element array matching that SOP UID
    let manifest = store
        .get_series_frame_descriptors(CT_STUDY_UID, CT_SERIES_UID)
        .await
        .unwrap();
    let target_sop = &manifest[0].sop_instance_uid;
    let inst_meta_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{target_sop}/metadata"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inst_meta_res.status(), StatusCode::OK);
    assert_eq!(
        inst_meta_res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/dicom+json")
    );
    let inst_meta: Vec<serde_json::Value> = serde_json::from_slice(
        &inst_meta_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(inst_meta.len(), 1);
    assert_eq!(
        inst_meta[0]["00080018"]["Value"][0].as_str(),
        Some(target_sop.as_str())
    );

    let missing_inst_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/1.2.3.404/metadata"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_inst_res.status(), StatusCode::NOT_FOUND);

    // 3. Series-level delete requires Admin (403 for Annotate, 200 for Admin)
    let forbidden_del = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SEG_SERIES_UID}"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {ann_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden_del.status(), StatusCode::FORBIDDEN);

    let del_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SEG_SERIES_UID}"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_res.status(), StatusCode::OK);
    let del_json: serde_json::Value =
        serde_json::from_slice(&del_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(del_json["study_instance_uid"], CT_STUDY_UID);
    assert_eq!(del_json["series_instance_uid"], CT_SEG_SERIES_UID);
    assert_eq!(del_json["series_deleted"], 1);
    assert!(del_json["frames_deleted"].as_u64().unwrap() >= 1);

    // Deleted SEG series returns 404, while sibling CT series in the same study remains intact
    let seg_meta_after = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SEG_SERIES_UID}/metadata"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seg_meta_after.status(), StatusCode::NOT_FOUND);

    let ct_meta_after = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/metadata"
                ))
                .header(header::AUTHORIZATION, format!("Bearer {read_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ct_meta_after.status(), StatusCode::OK);

    // 4. Verify durable audit entry + Prometheus series_deleted counter
    let audit_report = audit.read_tail_and_verify(20);
    assert!(audit_report.chain_valid, "{:?}", audit_report.error);
    assert!(audit_report.entries.iter().any(|e| {
        e.event == "series_deleted"
            && e.outcome == "ok"
            && e.details["series_instance_uid"] == CT_SEG_SERIES_UID
    }));

    let metrics_res = app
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
    assert!(metrics_text.contains("tomo_series_deleted_total 1"));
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

const TEST_RSA_PRIVATE_PEM_K1: &str = "\
-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDgg06tXiKJNZdh
3tfSnMpi/JGBsrJOx73+CP/tX+7UZs8r+mBzi4PvAhElXW33b4k3G4jm+XRGP5YH
TYinRU9AWVJJtacAxDZzzQTOeSCs/uW/9+VsNa/4O3MUSadH4bVTbGVmtrG6BaJX
+Y6eUyj/61i7by3xVcSRnzOD4bE8Irx+09FnN1m+C+t1KZMFnxZUMUqyFrF0oAD1
HocECLD6Gfbi+jispamLq7lNnqRTyQ5M2vt9ZH8Z0VNEu2SJOY0snJL8ndwfURxK
80UgxpfFv7VvKuEIsXCSG6KaTiAVpGtFeMPTZOMvMN88baT/FDfLuI/bF/CI2AMG
KUAd5HW1AgMBAAECggEAMW6HvKEsznQHvCtB7qPJ5ciBSwKqwrC00sFtg/iqz4ZB
WAf9A4O0zUNxvf3Xr/KVThZYaq6C3NK0ODBohZe7jsn71bHSrtcEvDNoOwOtX5mR
wVYV4+DgOTHxsQZUd/2onFER9G8GK5SA/Yi7T3202cAaHc6pWWkOaheY0pE3IiuE
Iu5cDL1Bexb76SehR+CU2BeeDPX7OmKChbRwt+LFBaoKDBRNapoUNyAtxf00YwYf
00s7JfJ/w799dw+igoTJeF7OcKzRjmVdXdRhQrXm1W/qSFMLR0Cwh+BwaQjjm5ZK
BH7zb9cLdNgxRREDn+F28Kqw9DtSb2Gc17MQb+HPUwKBgQD2uD1yT2ElXL/4hVEB
puLAYXLAYMCoH8es1ktu5fUhfsBm5M8EcuOwnI0bC+Eg/ofxh792yli7PxN7OHiT
cU3W0ZGmxi+pEfxtO90Rjs0wi2UXglELAwFfOiMqNKyo/W2lMPvgB+SkewG9oWPR
KrMvw7HqrnCLFA+AqAvfnAu3+wKBgQDo9TrMpQtT0hRfuZL+97awpfE74ac3x+ci
rhrlKIa9TyMZ9P2AjQuBSD7dcuSwNLdjaK64VSogMbkqUGLmoPoXilhk31eQ7VOf
oRpsHE0iFWTnLOIBDsNZAAbfCl9Sl44PSzrHDrk76Vo/8p9wBKbh8CuW8DQ1BLo9
vP0cnJiqDwKBgQCYoKuqrr67XWCJPvg5HGPEfcR+jJxCpb5iBwQNbAc0nHQsczo6
V1TSKlcEt1mjjrLM0Zy5wT4ZQFEt9mZpWDu+PFFtqcdMQYs2jEUbmosHkASPAZhf
RpGvtoiQkJuLw5P0EJSRKHDi7BHMnS3h9Rd64gaL1zRaZaOdhNgrkh6RxwKBgGEu
zJTK1WrmXPGCLTyIgoI29+gPPv8aOeZR04591ZfsB6ywc4DJVl9ckD05zQVlOIwU
A6+Kd8RuedyZJGkqBqsDX9TVB2bCWvxg7PDk7ZimbC20n6PpUL00MamiXhnKd80R
iTe5gLTpqGi9Ap5skmH3G3ggROdJTZir2ruw6E8pAoGAVH5JEQW3pT4L6tT8dSM6
zi+LLDqqg+xwxxvatubtmOMlxxiVbA2o/53NuSUgCgwnxEkybN1Q9om8OVRFsWh/
BKK/4SJlKfGuNRrU4uhUrkBXONPDbW79AtyX/B4gh9OFimka4AoUBUtNUBBMPbN5
qUiHabvQ8abWfKoYcbRuEIo=
-----END PRIVATE KEY-----";

const TEST_RSA_N_K1: &str = "\
4INOrV4iiTWXYd7X0pzKYvyRgbKyTse9_gj_7V_u1GbPK_pgc4uD7wIRJV1t92-JNxuI5vl0Rj-WB02Ip0VPQFlSSbWnAMQ2c80EznkgrP7lv_flbDWv-DtzFEmnR-G1U2xlZraxugWiV_mOnlMo_-tYu28t8VXEkZ8zg-GxPCK8ftPRZzdZvgvrdSmTBZ8WVDFKshaxdKAA9R6HBAiw-hn24vo4rKWpi6u5TZ6kU8kOTNr7fWR_GdFTRLtkiTmNLJyS_J3cH1EcSvNFIMaXxb-1byrhCLFwkhuimk4gFaRrRXjD02TjLzDfPG2k_xQ3y7iP2xfwiNgDBilAHeR1tQ";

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
async fn test_v013_wado_uri_dicom_anonymize_and_rendered_frames() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    let app = build_router_with_config(store.clone(), None, ServerConfig::default());
    let sop_uid = format!("{CT_SERIES_UID}.1");

    // 1. Part-10 DICOM retrieve
    let dcm_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/wado?requestType=WADO&studyUID={CT_STUDY_UID}&seriesUID={CT_SERIES_UID}&objectUID={sop_uid}&contentType=application/dicom"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dcm_resp.status(), StatusCode::OK);
    assert_eq!(
        dcm_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "application/dicom"
    );
    let dcm_bytes = dcm_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&dcm_bytes[128..132], b"DICM");
    let parsed_obj = from_reader(&dcm_bytes[..]).unwrap();
    assert_eq!(
        parsed_obj
            .element(tags::SOP_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        sop_uid
    );
    let orig_patient_name = parsed_obj
        .element(tags::PATIENT_NAME)
        .unwrap()
        .to_str()
        .unwrap()
        .trim()
        .to_string();
    let orig_patient_id = parsed_obj
        .element(tags::PATIENT_ID)
        .unwrap()
        .to_str()
        .unwrap()
        .trim()
        .to_string();

    // 2. Part-10 DICOM with anonymize=yes (PS3.15 de-identification)
    let anon_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/wado?requestType=WADO&studyUID={CT_STUDY_UID}&seriesUID={CT_SERIES_UID}&objectUID={sop_uid}&contentType=application/dicom&anonymize=yes"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anon_resp.status(), StatusCode::OK);
    let anon_bytes = anon_resp.into_body().collect().await.unwrap().to_bytes();
    let anon_obj = from_reader(&anon_bytes[..]).unwrap();
    assert_ne!(
        anon_obj
            .element(tags::PATIENT_NAME)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        orig_patient_name
    );
    assert_ne!(
        anon_obj
            .element(tags::PATIENT_ID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        orig_patient_id
    );

    // 3. Rendered PNG with windowing and viewport bounds
    let png_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/wado?requestType=WADO&studyUID={CT_STUDY_UID}&seriesUID={CT_SERIES_UID}&objectUID={sop_uid}&contentType=image/png&windowCenter=-600&windowWidth=1500&rows=128&columns=128"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(png_resp.status(), StatusCode::OK);
    assert_eq!(
        png_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "image/png"
    );
    let png_bytes = png_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let decoder = png::Decoder::new(&png_bytes[..]);
    let reader = decoder.read_info().unwrap();
    assert!(reader.info().width <= 128 && reader.info().height <= 128);

    // 4. Default representation (no contentType, no Accept) -> image/jpeg
    let jpg_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/wado?requestType=WADO&studyUID={CT_STUDY_UID}&seriesUID={CT_SERIES_UID}&objectUID={sop_uid}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(jpg_resp.status(), StatusCode::OK);
    assert_eq!(
        jpg_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "image/jpeg"
    );
    let jpg_bytes = jpg_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(jpg_bytes.starts_with(&[0xFF, 0xD8, 0xFF]));

    // 5. Error handling: 400 missing/invalid requestType, 406 unsupported contentType, 404 missing object
    let missing_rt = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/wado?studyUID={CT_STUDY_UID}&seriesUID={CT_SERIES_UID}&objectUID={sop_uid}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_rt.status(), StatusCode::BAD_REQUEST);

    let wrong_rt = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/wado?requestType=QIDO&studyUID={CT_STUDY_UID}&seriesUID={CT_SERIES_UID}&objectUID={sop_uid}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_rt.status(), StatusCode::BAD_REQUEST);

    let bad_ct = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/wado?requestType=WADO&studyUID={CT_STUDY_UID}&seriesUID={CT_SERIES_UID}&objectUID={sop_uid}&contentType=application/pdf"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_ct.status(), StatusCode::NOT_ACCEPTABLE);

    let not_found = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/wado?requestType=WADO&studyUID={CT_STUDY_UID}&seriesUID={CT_SERIES_UID}&objectUID={CT_SERIES_UID}.9999"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

    // 6. RBAC enforcement (read token)
    let rbac_app = build_router_with_config(
        store,
        None,
        ServerConfig {
            read_tokens: vec!["wado-read-tok".to_string()],
            ..ServerConfig::default()
        },
    );
    let uri = format!(
        "/wado?requestType=WADO&studyUID={CT_STUDY_UID}&seriesUID={CT_SERIES_UID}&objectUID={sop_uid}&contentType=image/png"
    );
    let unauth = rbac_app
        .clone()
        .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let authed = rbac_app
        .oneshot(
            Request::builder()
                .uri(&uri)
                .header(header::AUTHORIZATION, "Bearer wado-read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(authed.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_v013_dimse_tls_c_echo_c_store_and_plaintext_rejection() {
    use tomo::audit::AuditSink;

    fn run_openssl(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("openssl")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("invoke openssl CLI");
        assert!(
            out.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let cert_dir = TempDir::new().unwrap();
    let p = cert_dir.path();
    std::fs::write(
        p.join("ca.ext"),
        "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n",
    )
    .unwrap();
    std::fs::write(
        p.join("srv.ext"),
        "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
    )
    .unwrap();
    std::fs::write(
        p.join("cli.ext"),
        "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=clientAuth\n",
    )
    .unwrap();

    run_openssl(
        p,
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "365",
            "-subj",
            "/CN=TomoTestCA",
            "-extensions",
            "v3_ca",
            "-keyout",
            "ca.key",
            "-out",
            "ca.crt",
        ],
    );
    // Re-sign CA cert cleanly with explicit v3 basicConstraints=CA:TRUE if needed on any OpenSSL profile
    run_openssl(
        p,
        &[
            "x509", "-in", "ca.crt", "-signkey", "ca.key", "-extfile", "ca.ext", "-days", "365",
            "-out", "ca.crt",
        ],
    );
    run_openssl(
        p,
        &[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=localhost",
            "-keyout",
            "srv.key",
            "-out",
            "srv.csr",
        ],
    );
    run_openssl(
        p,
        &[
            "x509",
            "-req",
            "-in",
            "srv.csr",
            "-CA",
            "ca.crt",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-days",
            "365",
            "-extfile",
            "srv.ext",
            "-out",
            "srv.crt",
        ],
    );
    run_openssl(
        p,
        &[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=tomo-scu",
            "-keyout",
            "cli.key",
            "-out",
            "cli.csr",
        ],
    );
    run_openssl(
        p,
        &[
            "x509",
            "-req",
            "-in",
            "cli.csr",
            "-CA",
            "ca.crt",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-days",
            "365",
            "-extfile",
            "cli.ext",
            "-out",
            "cli.crt",
        ],
    );

    let data_dir = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(data_dir.path()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    let scp_cfg = DimseConfig {
        ae_title: "TLS_SCP".to_string(),
        strict_ae_title: true,
        tls: Some(DimseTlsConfig {
            cert_path: p.join("srv.crt"),
            key_path: p.join("srv.key"),
            client_ca_path: None,
        }),
        ..DimseConfig::default()
    };
    let scp_task = tokio::spawn(serve_dimse_scp_with_audit_and_shutdown(
        listener,
        Arc::clone(&store),
        scp_cfg,
        Arc::new(AppMetrics::new()),
        Arc::new(AuditSink::noop()),
        shutdown_rx,
    ));

    let client_tls = DimseTlsClientConfig {
        server_name: "localhost".to_string(),
        ca_cert_path: p.join("ca.crt"),
        client_cert_path: None,
        client_key_path: None,
    };

    // 1. TLS C-ECHO succeeds
    let echo_status = send_c_echo_tls(addr, "TLS_SCU", "TLS_SCP", &client_tls)
        .await
        .unwrap();
    assert_eq!(echo_status, 0);

    // 2. TLS C-STORE persists a phantom CT slice
    let phantom_dir = TempDir::new().unwrap();
    let phantom_paths = generate_phantom_dicom_files(phantom_dir.path()).unwrap();
    let slice_bytes = std::fs::read(&phantom_paths[0]).unwrap();
    let store_statuses = send_c_store_part10_batch_tls(
        addr,
        "TLS_SCU",
        "TLS_SCP",
        &[slice_bytes.as_slice()],
        &client_tls,
    )
    .await
    .unwrap();
    assert_eq!(store_statuses, vec![0]);
    let stats = store.get_stats().await.unwrap();
    assert_eq!(stats.series_dataset.row_count, 1);
    assert_eq!(stats.frames_dataset.row_count, 1);

    // 3. Plaintext C-ECHO is rejected and SCP stays healthy for subsequent TLS associations
    let plain_res = send_c_echo(addr, "PLAIN_SCU", "TLS_SCP").await;
    assert!(
        plain_res.is_err(),
        "plaintext C-ECHO must fail against TLS SCP"
    );
    let echo_after = send_c_echo_tls(addr, "TLS_SCU", "TLS_SCP", &client_tls)
        .await
        .unwrap();
    assert_eq!(echo_after, 0);

    let _ = shutdown_tx.send(true);
    let _ = scp_task.await;

    // 4. mTLS SCP rejects unauthenticated TLS client and accepts valid client certificate
    let mtls_dir = TempDir::new().unwrap();
    let mtls_store = Arc::new(DicomLanceStore::new(mtls_dir.path()));
    let mtls_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mtls_addr = mtls_listener.local_addr().unwrap();
    let (mtls_tx, mtls_rx) = tokio::sync::watch::channel(false);

    let mtls_cfg = DimseConfig {
        ae_title: "MTLS_SCP".to_string(),
        strict_ae_title: true,
        tls: Some(DimseTlsConfig {
            cert_path: p.join("srv.crt"),
            key_path: p.join("srv.key"),
            client_ca_path: Some(p.join("ca.crt")),
        }),
        ..DimseConfig::default()
    };
    let mtls_task = tokio::spawn(serve_dimse_scp_with_audit_and_shutdown(
        mtls_listener,
        mtls_store,
        mtls_cfg,
        Arc::new(AppMetrics::new()),
        Arc::new(AuditSink::noop()),
        mtls_rx,
    ));

    let no_cert_res = send_c_echo_tls(mtls_addr, "SCU", "MTLS_SCP", &client_tls).await;
    assert!(
        no_cert_res.is_err(),
        "mTLS SCP must reject client without certificate"
    );

    let mtls_client = DimseTlsClientConfig {
        server_name: "localhost".to_string(),
        ca_cert_path: p.join("ca.crt"),
        client_cert_path: Some(p.join("cli.crt")),
        client_key_path: Some(p.join("cli.key")),
    };
    let mtls_ok = send_c_echo_tls(mtls_addr, "SCU", "MTLS_SCP", &mtls_client)
        .await
        .unwrap();
    assert_eq!(mtls_ok, 0);

    let _ = mtls_tx.send(true);
    let _ = mtls_task.await;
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
async fn test_v014_bidirectional_dimse_tls_and_wado_bulkdata() {
    use tomo::audit::AuditSink;
    use tomo::dimse::{send_c_move, DimseOutboundTlsConfig};

    fn run_openssl(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("openssl")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("invoke openssl CLI");
        assert!(
            out.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let cert_dir = TempDir::new().unwrap();
    let p = cert_dir.path();
    std::fs::write(
        p.join("ca.ext"),
        "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n",
    )
    .unwrap();
    std::fs::write(
        p.join("srv.ext"),
        "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
    )
    .unwrap();
    std::fs::write(
        p.join("cli.ext"),
        "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=clientAuth\n",
    )
    .unwrap();
    run_openssl(
        p,
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "365",
            "-subj",
            "/CN=TomoBidirectionalCA",
            "-keyout",
            "ca.key",
            "-out",
            "ca.crt",
        ],
    );
    run_openssl(
        p,
        &[
            "x509", "-in", "ca.crt", "-signkey", "ca.key", "-extfile", "ca.ext", "-days", "365",
            "-out", "ca.crt",
        ],
    );
    run_openssl(
        p,
        &[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=localhost",
            "-keyout",
            "srv.key",
            "-out",
            "srv.csr",
        ],
    );
    run_openssl(
        p,
        &[
            "x509",
            "-req",
            "-in",
            "srv.csr",
            "-CA",
            "ca.crt",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-days",
            "365",
            "-extfile",
            "srv.ext",
            "-out",
            "srv.crt",
        ],
    );
    run_openssl(
        p,
        &[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=tomo-outbound",
            "-keyout",
            "cli.key",
            "-out",
            "cli.csr",
        ],
    );
    run_openssl(
        p,
        &[
            "x509",
            "-req",
            "-in",
            "cli.csr",
            "-CA",
            "ca.crt",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-days",
            "365",
            "-extfile",
            "cli.ext",
            "-out",
            "cli.crt",
        ],
    );

    // Destination TLS + mTLS DIMSE SCP
    let dst_dir = TempDir::new().unwrap();
    let dst_store = Arc::new(DicomLanceStore::new(dst_dir.path()));
    let dst_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dst_addr = dst_listener.local_addr().unwrap();
    let (dst_shutdown_tx, dst_shutdown_rx) = tokio::sync::watch::channel(false);
    let dst_scp = tokio::spawn(serve_dimse_scp_with_audit_and_shutdown(
        dst_listener,
        Arc::clone(&dst_store),
        DimseConfig {
            ae_title: "TLS_PEER".to_string(),
            strict_ae_title: true,
            tls: Some(DimseTlsConfig {
                cert_path: p.join("srv.crt"),
                key_path: p.join("srv.key"),
                client_ca_path: Some(p.join("ca.crt")),
            }),
            ..DimseConfig::default()
        },
        Arc::new(AppMetrics::new()),
        Arc::new(AuditSink::noop()),
        dst_shutdown_rx,
    ));

    // Source Lakehouse store seeded with phantoms, configured with tls:// move destination
    let src_dir = TempDir::new().unwrap();
    let src_store = Arc::new(DicomLanceStore::new(src_dir.path()));
    seed_phantoms_into_store(&src_store)
        .await
        .expect("seed phantoms");

    let tls_dest_spec = format!("tls://127.0.0.1:{}?sni=localhost", dst_addr.port());
    let mut move_destinations = std::collections::BTreeMap::new();
    move_destinations.insert("TLS_PEER".to_string(), tls_dest_spec);

    let src_scp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let src_scp_addr = src_scp_listener.local_addr().unwrap();
    let (src_shutdown_tx, src_shutdown_rx) = tokio::sync::watch::channel(false);
    let outbound_tls = DimseOutboundTlsConfig {
        ca_cert_path: p.join("ca.crt"),
        client_cert_path: Some(p.join("cli.crt")),
        client_key_path: Some(p.join("cli.key")),
    };
    let src_scp = tokio::spawn(serve_dimse_scp_with_audit_and_shutdown(
        src_scp_listener,
        Arc::clone(&src_store),
        DimseConfig {
            ae_title: "TOMO_SRC".to_string(),
            move_destinations: move_destinations.clone(),
            outbound_tls: Some(outbound_tls.clone()),
            ..DimseConfig::default()
        },
        Arc::new(AppMetrics::new()),
        Arc::new(AuditSink::noop()),
        src_shutdown_rx,
    ));

    // 1. Router configured WITHOUT outbound TLS fails explicitly on tls:// destination -> 502 Bad Gateway
    let uncfg_router = build_router_with_config(
        Arc::clone(&src_store),
        None,
        ServerConfig {
            dimse_ae_title: Some("TOMO_SRC".to_string()),
            dimse_move_destinations: move_destinations.clone(),
            ..ServerConfig::default()
        },
    );
    let err_route = uncfg_router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/studies/{MR_STUDY_UID}/route"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"destination_ae":"TLS_PEER"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(err_route.status(), StatusCode::BAD_GATEWAY);

    // 2. Router WITH outbound TLS routes MR study via C-STORE over mTLS to TLS_PEER -> 200 OK
    let app = build_router_with_config(
        Arc::clone(&src_store),
        None,
        ServerConfig {
            dimse_ae_title: Some("TOMO_SRC".to_string()),
            dimse_outbound_tls: Some(outbound_tls),
            dimse_move_destinations: move_destinations,
            ..ServerConfig::default()
        },
    );
    let ok_route = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/studies/{MR_STUDY_UID}/route"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"destination_ae":"TLS_PEER"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_route.status(), StatusCode::OK);
    let route_json: serde_json::Value =
        serde_json::from_slice(&ok_route.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(route_json["instances_sent"], MR_SLICES);
    assert_eq!(route_json["instances_failed"], 0);

    // 3. DIMSE C-MOVE also forwards CT SEG series over mTLS to TLS_PEER
    let cmove_res = send_c_move(
        src_scp_addr,
        "CALLER_SCU",
        "TOMO_SRC",
        "TLS_PEER",
        tomo::dimse::STUDY_ROOT_QR_MOVE_UID,
        &[
            (tags::QUERY_RETRIEVE_LEVEL, "SERIES"),
            (tags::SERIES_INSTANCE_UID, CT_SEG_SERIES_UID),
        ],
    )
    .await
    .expect("C-MOVE over tls:// should succeed");
    assert_eq!(cmove_res.status, 0x0000);
    assert_eq!(cmove_res.completed, 1);

    // Confirm destination store received both MR study and CT SEG series over TLS
    let dst_stats = dst_store.get_stats().await.unwrap();
    assert_eq!(dst_stats.series_dataset.row_count, 2);

    // 4. Verify WADO-RS metadata emits absolute BulkDataURI when Host + X-Forwarded-Proto are present
    let host_meta_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{CT_SERIES_UID}.1/metadata"
                ))
                .header(header::HOST, "pacs.example.org")
                .header("x-forwarded-proto", "https")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(host_meta_res.status(), StatusCode::OK);
    let host_meta: Vec<serde_json::Value> = serde_json::from_slice(
        &host_meta_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    let expected_bulk_uri = format!(
        "https://pacs.example.org/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{CT_SERIES_UID}.1/bulkdata/7FE00010"
    );
    assert_eq!(host_meta[0]["7FE00010"]["vr"], "OW");
    assert_eq!(host_meta[0]["7FE00010"]["BulkDataURI"], expected_bulk_uri);

    // Multi-frame DICOM SEG metadata emits BulkDataURI without Origin prefix when Host header is omitted
    let seg_meta_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SEG_SERIES_UID}/metadata"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seg_meta_res.status(), StatusCode::OK);
    let seg_meta: Vec<serde_json::Value> =
        serde_json::from_slice(&seg_meta_res.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(
        seg_meta[0]["7FE00010"]["BulkDataURI"],
        format!(
            "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SEG_SERIES_UID}/instances/{CT_SEG_SERIES_UID}.1/bulkdata/7FE00010"
        )
    );

    // 5. Fetch BulkDataURI bytes (raw octet-stream and multipart/related), plus 404 guards
    let bulk_path = format!(
        "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{CT_SERIES_UID}.1/bulkdata/7FE00010"
    );
    let raw_bulk = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&bulk_path)
                .header(header::ACCEPT, "application/octet-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(raw_bulk.status(), StatusCode::OK);
    assert_eq!(
        raw_bulk.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );
    let raw_bytes = raw_bulk.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(raw_bytes.len(), CT_DIM * CT_DIM * 2);

    let multipart_bulk = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&bulk_path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(multipart_bulk.status(), StatusCode::OK);
    let parts = split_multipart_related(
        &multipart_bulk
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
        "tomo-boundary",
    );
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0], raw_bytes.as_ref());

    let missing_tag = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{CT_SERIES_UID}.1/bulkdata/00100010"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_tag.status(), StatusCode::NOT_FOUND);

    let _ = src_shutdown_tx.send(true);
    let _ = dst_shutdown_tx.send(true);
    let _ = src_scp.await;
    let _ = dst_scp.await;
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
async fn test_nifti_volume_export_and_seg_import() {
    let temp_dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(temp_dir.path().to_path_buf()));
    seed_phantoms_into_store(&store).await.unwrap();

    let metrics = Arc::new(AppMetrics::new());
    let cfg = ServerConfig {
        read_tokens: vec!["tok-read".to_string()],
        annotate_tokens: vec!["tok-annotate".to_string()],
        ..ServerConfig::default()
    };
    let app = build_router_with_metrics(store, None, cfg, metrics);

    // 1. Export seeded Chest CT series as gzipped NIfTI-1 (.nii.gz)
    let export_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/nifti"))
                .header(header::AUTHORIZATION, "Bearer tok-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(export_res.status(), StatusCode::OK);
    let content_type = export_res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(content_type, "application/gzip");
    let nii_gz_bytes = export_res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&nii_gz_bytes[..2], &[0x1f, 0x8b]);

    let decoded = decode_nifti_volume(&nii_gz_bytes).unwrap();
    assert_eq!(decoded.dims, [CT_DIM, CT_DIM, CT_SLICES]);
    assert!((decoded.pixdim[0] - 1.25).abs() < 1e-3);
    assert!((decoded.pixdim[1] - 1.25).abs() < 1e-3);
    assert!((decoded.pixdim[2] - 2.50).abs() < 1e-3);
    // DICOM LPS -> NIfTI RAS negates X and Y orientation components
    assert!(decoded.srow_x[0] < 0.0);
    assert!(decoded.srow_y[1] < 0.0);
    assert!(decoded.srow_z[2] > 0.0);

    // 2. Build a synthetic 2-label NIfTI mask matching Chest CT dimensions and test RBAC
    let mut mask_slices = Vec::with_capacity(CT_SLICES);
    for z in 0..CT_SLICES {
        let mut bytes = vec![0u8; CT_DIM * CT_DIM];
        if z == 20 {
            bytes[10] = 1;
            bytes[20] = 2;
        } else if z == 21 {
            bytes[15] = 2;
        }
        mask_slices.push(NiftiSliceInput {
            sop_instance_uid: format!("mask.{z}"),
            sop_class_uid: uids::CT_IMAGE_STORAGE.to_string(),
            rows: CT_DIM as i32,
            columns: CT_DIM as i32,
            samples_per_pixel: 1,
            bits_allocated: 8,
            pixel_representation: 0,
            rescale_slope: 1.0,
            rescale_intercept: 0.0,
            pixel_spacing_row_mm: 1.25,
            pixel_spacing_col_mm: 1.25,
            slice_thickness: 2.5,
            ipp: [0.0, 0.0, (z as f64) * 2.5],
            iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            bytes,
        });
    }
    let mask_nii_gz = encode_nifti_volume(&mask_slices, true).unwrap();

    // Read-only token must get 403 Forbidden
    let forbidden_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/segmentations/nifti"
                ))
                .header(header::AUTHORIZATION, "Bearer tok-read")
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(Body::from(mask_nii_gz.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden_res.status(), StatusCode::FORBIDDEN);

    // Annotate token succeeds (multipart upload with custom labels)
    let boundary = "nifti-seg-boundary";
    let mut mp_body = Vec::new();
    mp_body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"series_description\"\r\n\r\nTotalSegmentator Mask\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"labels\"\r\n\r\n1:Core, 2:Halo\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"mask.nii.gz\"\r\nContent-Type: application/gzip\r\n\r\n"
        )
        .as_bytes(),
    );
    mp_body.extend_from_slice(&mask_nii_gz);
    mp_body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let import_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/segmentations/nifti"
                ))
                .header(header::AUTHORIZATION, "Bearer tok-annotate")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(mp_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(import_res.status(), StatusCode::CREATED);
    let import_json: serde_json::Value =
        serde_json::from_slice(&import_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(import_json["segments_created"], 2);
    assert_eq!(import_json["seg_frames_written"], 3);
    assert_eq!(import_json["series_description"], "TotalSegmentator Mask");
    let imported_seg_uid = import_json["seg_series_instance_uid"]
        .as_str()
        .unwrap()
        .to_string();

    // 3. Verify newly imported DICOM SEG appears on GET .../segmentations and metrics/OpenAPI exist
    let seg_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/segmentations"
                ))
                .header(header::AUTHORIZATION, "Bearer tok-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seg_res.status(), StatusCode::OK);
    let seg_body: serde_json::Value =
        serde_json::from_slice(&seg_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let seg_list = seg_body["segmentations"].as_array().unwrap();
    let found = seg_list
        .iter()
        .find(|s| s["seg_series_instance_uid"] == imported_seg_uid)
        .expect("imported NIfTI SEG must appear in /segmentations");
    assert_eq!(found["segments"][0]["segment_label"], "Core");
    assert_eq!(found["segments"][1]["segment_label"], "Halo");

    let metrics_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(header::AUTHORIZATION, "Bearer tok-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let metrics_text =
        String::from_utf8(metrics_res.into_body().collect().await.unwrap().to_bytes().to_vec())
            .unwrap();
    assert!(metrics_text.contains("tomo_nifti_exports_total 1"));
    assert!(metrics_text.contains("tomo_nifti_seg_imports_total 1"));

    let spec_res = app
        .oneshot(
            Request::builder()
                .uri("/api/openapi.json")
                .header(header::AUTHORIZATION, "Bearer tok-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let spec: serde_json::Value =
        serde_json::from_slice(&spec_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(spec["paths"]["/api/studies/{study}/series/{series}/nifti"]["get"].is_object());
    assert!(spec["paths"]["/api/studies/{study}/series/{series}/segmentations/nifti"]["post"].is_object());
}

#[tokio::test]
async fn test_fhir_r4_imaging_study_and_diagnostic_report_bridge() {
    let temp_dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(temp_dir.path().to_path_buf()));
    seed_phantoms_into_store(&store).await.unwrap();

    let metrics = Arc::new(AppMetrics::new());
    let cfg = ServerConfig {
        read_tokens: vec!["fhir-reader".to_string()],
        ..ServerConfig::default()
    };
    let app = build_router_with_metrics(store, None, cfg, metrics);

    // Unauthenticated request rejected (401)
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/fhir/metadata")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 1. CapabilityStatement (/fhir/metadata)
    let meta_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/fhir/metadata")
                .header(header::AUTHORIZATION, "Bearer fhir-reader")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(meta_res.status(), StatusCode::OK);
    assert_eq!(
        meta_res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        "application/fhir+json; charset=utf-8"
    );
    let cap: serde_json::Value =
        serde_json::from_slice(&meta_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(cap["resourceType"], "CapabilityStatement");
    assert_eq!(cap["fhirVersion"], "4.0.1");

    // 2. Search ImagingStudy filtered by modality & FHIR date operator
    let search_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/fhir/ImagingStudy?modality=CT&started=ge2026-01-01")
                .header(header::AUTHORIZATION, "Bearer fhir-reader")
                .header(header::HOST, "pacs.hospital.org")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(search_res.status(), StatusCode::OK);
    let bundle: serde_json::Value =
        serde_json::from_slice(&search_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(bundle["resourceType"], "Bundle");
    assert_eq!(bundle["type"], "searchset");
    assert_eq!(bundle["total"], 1);
    let img_study = &bundle["entry"][0]["resource"];
    assert_eq!(img_study["id"], CT_STUDY_UID);
    assert_eq!(
        img_study["contained"][0]["address"],
        format!("http://pacs.hospital.org/dicomweb/studies/{CT_STUDY_UID}")
    );

    // 3. Direct read ImagingStudy/{id} & 404 OperationOutcome for unknown ID
    let get_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/fhir/ImagingStudy/{MR_STUDY_UID}"))
                .header(header::AUTHORIZATION, "Bearer fhir-reader")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_res.status(), StatusCode::OK);
    let mr_study: serde_json::Value =
        serde_json::from_slice(&get_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(mr_study["id"], MR_STUDY_UID);
    assert_eq!(mr_study["series"][0]["bodySite"]["display"], "BRAIN");

    let missing_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/fhir/ImagingStudy/1.2.3.4.does.not.exist")
                .header(header::AUTHORIZATION, "Bearer fhir-reader")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_res.status(), StatusCode::NOT_FOUND);
    let outcome: serde_json::Value =
        serde_json::from_slice(&missing_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(outcome["resourceType"], "OperationOutcome");

    // 4. Search DiagnosticReport for Chest CT Lung-RADS SR
    let dr_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/fhir/DiagnosticReport?imaging_study={CT_STUDY_UID}"))
                .header(header::AUTHORIZATION, "Bearer fhir-reader")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dr_res.status(), StatusCode::OK);
    let dr_bundle: serde_json::Value =
        serde_json::from_slice(&dr_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(dr_bundle["total"].as_u64().unwrap() >= 1);
    let dr = &dr_bundle["entry"][0]["resource"];
    assert_eq!(dr["resourceType"], "DiagnosticReport");
    assert!(dr["conclusion"].as_str().unwrap().contains("Lung-RADS"));

    // Read direct DiagnosticReport by SR SeriesInstanceUID + verify metrics/OpenAPI
    let dr_direct = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/fhir/DiagnosticReport/{CT_SR_SERIES_UID}"))
                .header(header::AUTHORIZATION, "Bearer fhir-reader")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dr_direct.status(), StatusCode::OK);

    let metrics_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(header::AUTHORIZATION, "Bearer fhir-reader")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let metrics_text =
        String::from_utf8(metrics_res.into_body().collect().await.unwrap().to_bytes().to_vec())
            .unwrap();
    assert!(metrics_text.contains("tomo_fhir_requests_total 6"));

    let spec_res = app
        .oneshot(
            Request::builder()
                .uri("/api/openapi.json")
                .header(header::AUTHORIZATION, "Bearer fhir-reader")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let spec: serde_json::Value =
        serde_json::from_slice(&spec_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(spec["paths"]["/fhir/ImagingStudy"]["get"].is_object());
    assert!(spec["paths"]["/fhir/DiagnosticReport"]["get"].is_object());
}

#[tokio::test]
async fn test_ups_rs_worklist_lifecycle_auto_enqueue_and_rbac() {
    let temp_dir = tempfile::tempdir().unwrap();
    let worklist_path = temp_dir.path().join("ups-worklist.json");
    let store = Arc::new(DicomLanceStore::new(temp_dir.path().to_path_buf()));
    let metrics = Arc::new(AppMetrics::new());

    let cfg = ServerConfig {
        read_tokens: vec!["tok-read".to_string()],
        annotate_tokens: vec!["tok-ann".to_string()],
        admin_tokens: vec!["tok-admin".to_string()],
        ups_auto_enqueue: true,
        ups_auto_label: "AI_LUNG_TRIAGE".to_string(),
        ups_worklist_path: Some(worklist_path.clone()),
        ..ServerConfig::default()
    };
    let app = build_router_with_metrics(Arc::clone(&store), None, cfg, Arc::clone(&metrics));

    // 1. Auto-enqueue triggers on seed-phantoms (1 CT + 1 MR open item, ignoring SR & SEG)
    let seed_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ingest/seed-phantoms")
                .header(header::AUTHORIZATION, "Bearer tok-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(seed_res.status(), StatusCode::OK);

    let list_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dicomweb/workitems?ProcedureStepState=SCHEDULED")
                .header(header::AUTHORIZATION, "Bearer tok-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_res.status(), StatusCode::OK);
    let dicom_items: serde_json::Value =
        serde_json::from_slice(&list_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(dicom_items.as_array().unwrap().len(), 2);

    // 2. Read-only token blocked from creating or mutating workitems (403)
    let forbidden_create = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/dicomweb/workitems")
                .header(header::AUTHORIZATION, "Bearer tok-read")
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::json!({
                        "0020000D": { "vr": "UI", "Value": [CT_STUDY_UID] },
                        "00741200": { "vr": "CS", "Value": ["HIGH"] },
                        "00741204": { "vr": "LO", "Value": ["Manual QA"] }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden_create.status(), StatusCode::FORBIDDEN);

    // 3. PS3.18 UPS-RS create with Annotate role -> claim (IN PROGRESS) -> TransactionUID conflict -> COMPLETED
    let uid = "2.25.88881111";
    let create_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/dicomweb/workitems?workitem={uid}"))
                .header(header::AUTHORIZATION, "Bearer tok-ann")
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::json!({
                        "0020000D": { "vr": "UI", "Value": [CT_STUDY_UID] },
                        "00741200": { "vr": "CS", "Value": ["HIGH"] },
                        "00741202": { "vr": "LO", "Value": ["RAD_READ"] },
                        "00741204": { "vr": "LO", "Value": ["Second Reader Signoff"] }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_res.status(), StatusCode::CREATED);

    let txn_uid = "2.25.77770001";
    let claim_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/dicomweb/workitems/{uid}/state"))
                .header(header::AUTHORIZATION, "Bearer tok-ann")
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::json!({
                        "00741000": { "vr": "CS", "Value": ["IN PROGRESS"] },
                        "00081195": { "vr": "UI", "Value": [txn_uid] }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(claim_res.status(), StatusCode::OK);

    // Mismatched TransactionUID returns 409 Conflict
    let bad_txn_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/dicomweb/workitems/{uid}/state"))
                .header(header::AUTHORIZATION, "Bearer tok-ann")
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::json!({
                        "00741000": { "vr": "CS", "Value": ["COMPLETED"] },
                        "00081195": { "vr": "UI", "Value": ["2.25.9999999"] }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_txn_res.status(), StatusCode::CONFLICT);

    // Matching TransactionUID completes cleanly
    let done_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/dicomweb/workitems/{uid}/state"))
                .header(header::AUTHORIZATION, "Bearer tok-ann")
                .header(header::CONTENT_TYPE, "application/dicom+json")
                .body(Body::from(
                    serde_json::json!({
                        "00741000": { "vr": "CS", "Value": ["COMPLETED"] },
                        "00081195": { "vr": "UI", "Value": [txn_uid] }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(done_res.status(), StatusCode::OK);
    assert!(worklist_path.exists());

    // Verify Delete requires Admin (403 for Annotate, 200 for Admin) + Prometheus/OpenAPI present
    let ann_del = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/workitems/{uid}"))
                .header(header::AUTHORIZATION, "Bearer tok-ann")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ann_del.status(), StatusCode::FORBIDDEN);

    let admin_del = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/workitems/{uid}"))
                .header(header::AUTHORIZATION, "Bearer tok-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_del.status(), StatusCode::OK);

    let metrics_res = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(header::AUTHORIZATION, "Bearer tok-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let metrics_text =
        String::from_utf8(metrics_res.into_body().collect().await.unwrap().to_bytes().to_vec())
            .unwrap();
    assert!(metrics_text.contains("tomo_ups_workitems{state=\"SCHEDULED\"} 2"));
    assert!(metrics_text.contains("tomo_ups_transitions_total"));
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
async fn test_v017_ai_inference_runner_seg_sr_and_worklist_completion() {
    let dir = tempfile::tempdir().unwrap();
    let store_arc = Arc::new(DicomLanceStore::new(dir.path().to_path_buf()));
    seed_phantoms_into_store(&store_arc).await.unwrap();

    let cfg = ServerConfig {
        read_tokens: vec!["inf-read".to_string()],
        annotate_tokens: vec!["inf-ann".to_string()],
        admin_tokens: vec!["inf-admin".to_string()],
        ups_auto_enqueue: true,
        ups_auto_label: "AI_TRIAGE".to_string(),
        ..Default::default()
    };
    let app = build_router_with_config(store_arc.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 1. Model discovery (Read role allowed)
    let models_resp = client
        .get(format!("http://{addr}/api/inference/models"))
        .header("Authorization", "Bearer inf-read")
        .send()
        .await
        .unwrap();
    assert_eq!(models_resp.status(), reqwest::StatusCode::OK);
    let models_json: serde_json::Value = models_resp.json().await.unwrap();
    let models_arr = models_json["models"].as_array().unwrap();
    assert!(models_arr.iter().any(|m| m["id"] == "ct-nodule-detector-v1"));
    assert!(models_arr.iter().any(|m| m["id"] == "radiomics-qc-v1"));

    // 2. Read-only token is rejected with 403 Forbidden on inference execution
    let forbid_res = client
        .post(format!(
            "http://{addr}/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/inference"
        ))
        .header("Authorization", "Bearer inf-read")
        .json(&serde_json::json!({ "model_id": "ct-nodule-detector-v1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(forbid_res.status(), reqwest::StatusCode::FORBIDDEN);

    // 3. Create an open UPS workitem for this study/series
    let create_ups = client
        .post(format!("http://{addr}/api/workitems"))
        .header("Authorization", "Bearer inf-ann")
        .json(&serde_json::json!({
            "study_instance_uid": CT_STUDY_UID,
            "series_instance_uid": CT_SERIES_UID,
            "procedure_step_label": "CT Nodule AI",
            "worklist_label": "AI_TRIAGE",
            "priority": "HIGH"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_ups.status(), reqwest::StatusCode::CREATED);
    let created_ups: serde_json::Value = create_ups.json().await.unwrap();
    let workitem_uid = created_ups["workitem_uid"].as_str().unwrap().to_string();

    // 4. Execute CT nodule inference -> creates paired DICOM SEG + TID 1500 SR + completes workitem
    let run_res = client
        .post(format!(
            "http://{addr}/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/inference"
        ))
        .header("Authorization", "Bearer inf-ann")
        .json(&serde_json::json!({
            "model_id": "ct-nodule-detector-v1",
            "workitem_uid": workitem_uid,
            "min_hu": -250.0,
            "max_hu": 300.0,
            "segment_label": "AI Nodule Finding",
            "create_seg": true,
            "create_sr": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(run_res.status(), reqwest::StatusCode::OK);
    let run_json: serde_json::Value = run_res.json().await.unwrap();
    assert_eq!(run_json["model_id"], "ct-nodule-detector-v1");
    assert_eq!(run_json["workitem_state"], "COMPLETED");
    let seg_uid = run_json["seg_series_instance_uid"]
        .as_str()
        .expect("expected created DICOM SEG series UID");
    let sr_uid = run_json["sr_series_instance_uid"]
        .as_str()
        .expect("expected created TID 1500 SR series UID");
    assert!(!seg_uid.is_empty() && !sr_uid.is_empty());

    // 5. Verify new SEG and SR series are queryable on the study + metrics updated
    let segs_res = client
        .get(format!(
            "http://{addr}/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/segmentations"
        ))
        .header("Authorization", "Bearer inf-read")
        .send()
        .await
        .unwrap();
    assert_eq!(segs_res.status(), reqwest::StatusCode::OK);
    let segs_json: serde_json::Value = segs_res.json().await.unwrap();
    assert!(segs_json["segmentations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["seg_series_instance_uid"] == seg_uid));

    let metrics_text = client
        .get(format!("http://{addr}/metrics"))
        .header("Authorization", "Bearer inf-read")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_text.contains(
        "tomo_inference_runs_total{model=\"ct-nodule-detector-v1\",outcome=\"ok\"} 1"
    ));

    // 6. Verify Radiomics QC SR-only execution + OpenAPI registration
    let qc_res = client
        .post(format!(
            "http://{addr}/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/inference"
        ))
        .header("Authorization", "Bearer inf-ann")
        .json(&serde_json::json!({ "model_id": "radiomics-qc-v1", "create_seg": false, "create_sr": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(qc_res.status(), reqwest::StatusCode::OK);
    let qc_json: serde_json::Value = qc_res.json().await.unwrap();
    assert!(qc_json["seg_series_instance_uid"].is_null());
    assert!(qc_json["sr_series_instance_uid"].is_string());

    let openapi: serde_json::Value = client
        .get(format!("http://{addr}/api/openapi.json"))
        .header("Authorization", "Bearer inf-read")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(openapi["paths"]["/api/inference/models"].is_object());
    assert!(openapi["paths"]["/api/studies/{study}/series/{series}/inference"].is_object());

    server_handle.abort();
}

#[tokio::test]
async fn test_v017_gsps_fhir_task_sync_and_wado_jpeg_transcode() {
    let dir = tempfile::tempdir().unwrap();
    let store_arc = Arc::new(DicomLanceStore::new(dir.path().to_path_buf()));
    seed_phantoms_into_store(&store_arc).await.unwrap();

    let cfg = ServerConfig {
        read_tokens: vec!["t2-read".to_string()],
        annotate_tokens: vec!["t2-ann".to_string()],
        admin_tokens: vec!["t2-admin".to_string()],
        ..Default::default()
    };
    let app = build_router_with_config(store_arc.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 1. DICOM GSPS (PR) RBAC + POST create + GET round-trip + frames_ingested == 0
    let gsps_url =
        format!("http://{addr}/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/presentation-states");
    let forbid_gsps = client
        .post(&gsps_url)
        .header("Authorization", "Bearer t2-read")
        .json(&serde_json::json!({ "label": "READ_ONLY" }))
        .send()
        .await
        .unwrap();
    assert_eq!(forbid_gsps.status(), reqwest::StatusCode::FORBIDDEN);

    let create_gsps = client
        .post(&gsps_url)
        .header("Authorization", "Bearer t2-ann")
        .json(&serde_json::json!({
            "label": "nodule_focus",
            "description": "Lung window + inverse + 90 deg",
            "creator_name": "Reader^Bob",
            "window_center": -600.0,
            "window_width": 1500.0,
            "invert": true,
            "rotation_deg": 90,
            "horizontal_flip": true,
            "text_annotations": [{
                "text": "RUL 8mm finding",
                "anchor_x": 0.45,
                "anchor_y": 0.25
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_gsps.status(), reqwest::StatusCode::CREATED);
    let created_gsps: serde_json::Value = create_gsps.json().await.unwrap();
    let pr_sop_uid = created_gsps["pr_sop_instance_uid"].as_str().unwrap();
    assert_eq!(created_gsps["summary"]["label"], "NODULE_FOCUS");
    assert_eq!(created_gsps["summary"]["invert"], true);
    assert_eq!(created_gsps["summary"]["rotation_deg"], 90);
    assert_eq!(created_gsps["summary"]["horizontal_flip"], true);
    assert_eq!(created_gsps["ingested_instances"], 1);

    let list_gsps = client
        .get(&gsps_url)
        .header("Authorization", "Bearer t2-read")
        .send()
        .await
        .unwrap();
    assert_eq!(list_gsps.status(), reqwest::StatusCode::OK);
    let list_gsps_json: serde_json::Value = list_gsps.json().await.unwrap();
    let states = list_gsps_json["presentation_states"].as_array().unwrap();
    assert!(states.iter().any(|s| {
        s["pr_sop_instance_uid"] == pr_sop_uid
            && s["invert"] == true
            && s["rotation_deg"] == 90
            && s["horizontal_flip"] == true
            && s["text_annotations"][0]["text"] == "RUL 8mm finding"
    }));

    // PR series must NOT appear as a FHIR DiagnosticReport
    let dr_bundle: serde_json::Value = client
        .get(format!("http://{addr}/fhir/DiagnosticReport"))
        .header("Authorization", "Bearer t2-read")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for entry in dr_bundle["entry"].as_array().unwrap() {
        assert_ne!(entry["resource"]["id"], created_gsps["pr_series_instance_uid"]);
    }

    // 2. HL7 FHIR R4 CapabilityStatement + Task <-> UPS-RS bidirectional sync
    let cap: serde_json::Value = client
        .get(format!("http://{addr}/fhir/metadata"))
        .header("Authorization", "Bearer t2-read")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cap["rest"][0]["resource"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["type"] == "Task"));

    let create_task = client
        .post(format!("http://{addr}/fhir/Task"))
        .header("Authorization", "Bearer t2-ann")
        .header("Content-Type", "application/fhir+json")
        .json(&serde_json::json!({
            "resourceType": "Task",
            "status": "requested",
            "intent": "order",
            "priority": "stat",
            "code": { "text": "RADIOLOGY_QA" },
            "description": "QA Chest CT Overread",
            "focus": { "reference": format!("ImagingStudy/{CT_STUDY_UID}") },
            "input": [{ "type": { "text": "SeriesInstanceUID" }, "valueString": CT_SERIES_UID }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_task.status(), reqwest::StatusCode::CREATED);
    assert!(create_task.headers().get(header::LOCATION).is_some());
    let task_json: serde_json::Value = create_task.json().await.unwrap();
    let task_id = task_json["id"].as_str().unwrap().to_string();
    assert_eq!(task_json["status"], "requested");
    assert_eq!(task_json["priority"], "stat");

    // Visible in UPS-RS search
    let ups_list: serde_json::Value = client
        .get(format!("http://{addr}/api/workitems?worklist_label=RADIOLOGY_QA"))
        .header("Authorization", "Bearer t2-read")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ups_list["workitems"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["workitem_uid"] == task_id && w["state"] == "SCHEDULED" && w["priority"] == "HIGH"));

    // Invalid direct requested -> completed transition returns 409 OperationOutcome
    let invalid_put = client
        .put(format!("http://{addr}/fhir/Task/{task_id}"))
        .header("Authorization", "Bearer t2-ann")
        .json(&serde_json::json!({ "resourceType": "Task", "status": "completed" }))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_put.status(), reqwest::StatusCode::CONFLICT);
    let outcome: serde_json::Value = invalid_put.json().await.unwrap();
    assert_eq!(outcome["resourceType"], "OperationOutcome");

    // Claim (in-progress) then complete via FHIR PUT -> synchronized to UPS-RS COMPLETED
    let claim_put = client
        .put(format!("http://{addr}/fhir/Task/{task_id}"))
        .header("Authorization", "Bearer t2-ann")
        .json(&serde_json::json!({
            "resourceType": "Task",
            "status": "in-progress",
            "owner": { "display": "radiologist-qa" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(claim_put.status(), reqwest::StatusCode::OK);
    let claimed_json: serde_json::Value = claim_put.json().await.unwrap();
    assert_eq!(claimed_json["status"], "in-progress");

    let complete_put = client
        .put(format!("http://{addr}/fhir/Task/{task_id}"))
        .header("Authorization", "Bearer t2-ann")
        .json(&serde_json::json!({
            "resourceType": "Task",
            "status": "completed",
            "output": [{ "type": { "text": "ResultSummary" }, "valueString": "QA approved" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(complete_put.status(), reqwest::StatusCode::OK);
    let completed_json: serde_json::Value = complete_put.json().await.unwrap();
    assert_eq!(completed_json["status"], "completed");

    let search_done: serde_json::Value = client
        .get(format!(
            "http://{addr}/fhir/Task?status=completed&focus=ImagingStudy/{CT_STUDY_UID}"
        ))
        .header("Authorization", "Bearer t2-read")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(search_done["resourceType"], "Bundle");
    assert!(search_done["entry"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["resource"]["id"] == task_id));

    // 3. WADO-RS JPEG Baseline (1.2.840.10008.1.2.4.50) transcoding + Range 406 guard
    let manifest: serde_json::Value = client
        .get(format!(
            "http://{addr}/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/frames-manifest"
        ))
        .header("Authorization", "Bearer t2-read")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sop_uid = manifest["frames"][0]["sop_instance_uid"].as_str().unwrap();
    let frames_url = format!(
        "http://{addr}/dicomweb/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/instances/{sop_uid}/frames/1"
    );

    let jpg_res = client
        .get(&frames_url)
        .header("Authorization", "Bearer t2-read")
        .header(
            header::ACCEPT,
            "multipart/related; type=\"image/jpeg\"; transfer-syntax=1.2.840.10008.1.2.4.50",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(jpg_res.status(), reqwest::StatusCode::OK);
    let jpg_ct = jpg_res
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(jpg_ct.contains("type=\"image/jpeg\""), "ct={jpg_ct}");
    let jpg_body = jpg_res.bytes().await.unwrap();
    let body_text = String::from_utf8_lossy(&jpg_body);
    assert!(body_text.contains("image/jpeg; transfer-syntax=1.2.840.10008.1.2.4.50"));
    let jpg_payload = extract_multipart_part(&jpg_body, "tomo-boundary");
    assert!(jpg_payload.starts_with(&[0xFF, 0xD8]));
    assert!(jpg_payload.windows(2).any(|w| w == [0xFF, 0xD9]));
    assert_eq!(jpg_payload.len() % 2, 0);

    let bad_range = client
        .get(&frames_url)
        .header("Authorization", "Bearer t2-read")
        .header(header::ACCEPT, "multipart/related; type=\"image/jpeg\"")
        .header(header::RANGE, "bytes=0-15")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_range.status(), reqwest::StatusCode::NOT_ACCEPTABLE);

    // Verify GSPS Prometheus counter + OpenAPI documentation
    let metrics_text = client
        .get(format!("http://{addr}/metrics"))
        .header("Authorization", "Bearer t2-read")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_text.contains("tomo_gsps_created_total 1"));

    let openapi: serde_json::Value = client
        .get(format!("http://{addr}/api/openapi.json"))
        .header("Authorization", "Bearer t2-read")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(openapi["paths"]["/api/studies/{study}/series/{series}/presentation-states"].is_object());
    assert!(openapi["paths"]["/fhir/Task"].is_object());
    assert!(openapi["paths"]["/fhir/Task/{id}"].is_object());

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
async fn m02_dimse_calling_ae_allowlist_rejects_unknown_and_accepts_allowed() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    let metrics = Arc::new(AppMetrics::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let (_shut_tx, shut_rx) = tokio::sync::watch::channel(false);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let allowed = std::collections::BTreeSet::from(["CT_SCANNER".to_string()]);
    let cfg = DimseConfig {
        ae_title: "GATEWAY_SCP".to_string(),
        strict_ae_title: true,
        allowed_calling_aes: Some(allowed),
        ..DimseConfig::default()
    };
    let scp_task = tokio::spawn(serve_dimse_scp_with_audit_and_shutdown(
        listener,
        Arc::clone(&store),
        cfg,
        Arc::clone(&metrics),
        audit,
        shut_rx,
    ));

    let rejected = send_c_echo(addr, "ROGUE_AE", "GATEWAY_SCP").await;
    assert!(
        matches!(
            rejected,
            Err(DimseError::Rejected {
                result: 1,
                diag_source: 1,
                reason: 3
            })
        ),
        "expected calling AE rejection (1, 1, 3), got {rejected:?}"
    );

    let ok_status = send_c_echo(addr, "CT_SCANNER", "GATEWAY_SCP")
        .await
        .expect("allowlisted calling AE should succeed");
    assert_eq!(ok_status, 0);

    let prom = metrics.render_prometheus(None);
    assert!(prom.contains("tomo_dimse_associations_total{outcome=\"rejected\"} 1"));
    assert!(prom.contains("tomo_dimse_associations_total{outcome=\"accepted\"} 1"));

    scp_task.abort();
}

fn build_m02_ct_slice_part10(
    study_uid: &str,
    series_uid: &str,
    sop_uid: &str,
    instance_num: i32,
    ts_uid: &str,
) -> Vec<u8> {
    let mut obj = InMemDicomObject::new_empty();
    obj.put_element(DataElement::new(
        tags::SOP_CLASS_UID,
        VR::UI,
        PrimitiveValue::from(uids::CT_IMAGE_STORAGE),
    ));
    obj.put_element(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(sop_uid),
    ));
    obj.put_element(DataElement::new(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(study_uid),
    ));
    obj.put_element(DataElement::new(
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(series_uid),
    ));
    obj.put_element(DataElement::new(
        tags::PATIENT_ID,
        VR::LO,
        PrimitiveValue::from("PHI-PATIENT-001"),
    ));
    obj.put_element(DataElement::new(
        tags::PATIENT_NAME,
        VR::PN,
        PrimitiveValue::from("Secret^Patient"),
    ));
    obj.put_element(DataElement::new(
        tags::MODALITY,
        VR::CS,
        PrimitiveValue::from("CT"),
    ));
    obj.put_element(DataElement::new(
        tags::SERIES_DESCRIPTION,
        VR::LO,
        PrimitiveValue::from("CHEST PE SECRET"),
    ));
    obj.put_element(DataElement::new(
        tags::MANUFACTURER,
        VR::LO,
        PrimitiveValue::from("Philips"),
    ));
    obj.put_element(DataElement::new(
        tags::DEVICE_SERIAL_NUMBER,
        VR::LO,
        PrimitiveValue::from("DEV-SN-987"),
    ));
    obj.put_element(DataElement::new(
        tags::PROTOCOL_NAME,
        VR::LO,
        PrimitiveValue::from("PE_PROTOCOL"),
    ));
    obj.put_element(DataElement::new(
        tags::SLICE_THICKNESS,
        VR::DS,
        PrimitiveValue::from("1.5"),
    ));
    obj.put_element(DataElement::new(
        tags::CTD_IVOL,
        VR::FD,
        PrimitiveValue::from(28.4_f64),
    ));
    obj.put_element(DataElement::new(
        tags::INSTANCE_NUMBER,
        VR::IS,
        PrimitiveValue::from(instance_num.to_string()),
    ));
    obj.put_element(DataElement::new(
        tags::SERIES_NUMBER,
        VR::IS,
        PrimitiveValue::from("1"),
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
        tags::BITS_ALLOCATED,
        VR::US,
        PrimitiveValue::from(16u16),
    ));
    obj.put_element(DataElement::new(
        tags::BITS_STORED,
        VR::US,
        PrimitiveValue::from(12u16),
    ));
    obj.put_element(DataElement::new(
        tags::HIGH_BIT,
        VR::US,
        PrimitiveValue::from(11u16),
    ));
    obj.put_element(DataElement::new(
        tags::PIXEL_REPRESENTATION,
        VR::US,
        PrimitiveValue::from(0u16),
    ));
    let pixels: Vec<u8> = (0u16..(8 * 8))
        .flat_map(|idx| (idx + (instance_num as u16) * 5).to_le_bytes())
        .collect();
    obj.put_element(DataElement::new(
        tags::PIXEL_DATA,
        VR::OW,
        PrimitiveValue::U8(pixels.into()),
    ));

    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(ts_uid)
                .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(sop_uid),
        )
        .unwrap();
    let mut out = Vec::new();
    file_obj.write_all(&mut out).unwrap();
    out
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
async fn m03_secondary_capture_encode_ingest_and_wado_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path()));
    seed_phantoms_into_store(&store).await.unwrap();

    let metrics = Arc::new(AppMetrics::new());
    let app = build_router_with_metrics(
        Arc::clone(&store),
        None,
        ServerConfig::default(),
        Arc::clone(&metrics),
    );

    let payload = serde_json::json!({
        "series_description": "AI Summary SC",
        "banner_text": "ROI DETECTED",
        "boxes": [
            {
                "x": 8,
                "y": 16,
                "width": 16,
                "height": 16,
                "color_rgb": [255, 48, 48],
                "label": "N1",
                "thickness": 2
            }
        ],
        "seed": "m03-sc-seed"
    });

    let uri = format!("/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/secondary-capture");
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(&uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body: serde_json::Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let sc_series_uid = body["sc_series_instance_uid"].as_str().unwrap().to_string();
    let sc_sop_uid = body["sc_sop_instance_uid"].as_str().unwrap().to_string();
    assert_eq!(body["referenced_series_uid"], CT_SERIES_UID);
    assert_eq!(body["ingested_instances"], 1);

    let sc_summary = store
        .get_series_summary(CT_STUDY_UID, &sc_series_uid)
        .await
        .unwrap()
        .expect("SC series stored in Lance");
    assert_eq!(sc_summary.modality, "SC");
    assert_eq!(sc_summary.series_description, "AI Summary SC");
    assert_eq!(sc_summary.referenced_series_uids, vec![CT_SERIES_UID]);
    assert_eq!(sc_summary.frame_count, 1);

    // Retrieve rendered PNG of the newly ingested Secondary Capture via WADO-RS /rendered
    let rendered_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/dicomweb/studies/{CT_STUDY_UID}/series/{sc_series_uid}/instances/{sc_sop_uid}/frames/1/rendered"
                ))
                .header(header::ACCEPT, "image/png")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rendered_res.status(), StatusCode::OK);
    let png_bytes = rendered_res.into_body().collect().await.unwrap().to_bytes();
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    let prom = metrics.render_prometheus(None);
    assert!(prom.contains("tomo_sc_created_total 1"));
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

#[tokio::test]
async fn test_prior_study_prefetch_cfind_cmove_end_to_end() {
    use bytes::Bytes;
    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_object::{FileMetaTableBuilder, InMemDicomObject};

    fn make_study_part10(
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
        patient_id: &str,
        study_date: &str,
        modality: &str,
        body_part: &str,
    ) -> Vec<u8> {
        let mut obj = InMemDicomObject::new_empty();
        let sop_class = if modality == "MR" {
            "1.2.840.10008.5.1.4.1.1.4"
        } else {
            "1.2.840.10008.5.1.4.1.1.2"
        };
        obj.put_element(DataElement::new(
            tags::SOP_CLASS_UID,
            VR::UI,
            PrimitiveValue::from(sop_class),
        ));
        obj.put_element(DataElement::new(
            tags::SOP_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from(sop_uid),
        ));
        obj.put_element(DataElement::new(
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from(study_uid),
        ));
        obj.put_element(DataElement::new(
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from(series_uid),
        ));
        obj.put_element(DataElement::new(
            tags::MODALITY,
            VR::CS,
            PrimitiveValue::from(modality),
        ));
        obj.put_element(DataElement::new(
            tags::BODY_PART_EXAMINED,
            VR::CS,
            PrimitiveValue::from(body_part),
        ));
        obj.put_element(DataElement::new(
            tags::PATIENT_ID,
            VR::LO,
            PrimitiveValue::from(patient_id),
        ));
        obj.put_element(DataElement::new(
            tags::PATIENT_NAME,
            VR::PN,
            PrimitiveValue::from("PREFETCH^PATIENT"),
        ));
        obj.put_element(DataElement::new(
            tags::STUDY_DATE,
            VR::DA,
            PrimitiveValue::from(study_date),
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
        obj.put_element(DataElement::new(tags::ROWS, VR::US, PrimitiveValue::from(8u16)));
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
            PrimitiveValue::from(12u16),
        ));
        obj.put_element(DataElement::new(
            tags::HIGH_BIT,
            VR::US,
            PrimitiveValue::from(11u16),
        ));
        obj.put_element(DataElement::new(
            tags::PIXEL_REPRESENTATION,
            VR::US,
            PrimitiveValue::from(1u16),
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
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::from(vec![42u8; 8 * 8 * 2]),
        ));
        let file_obj = obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax("1.2.840.10008.1.2.1")
                    .media_storage_sop_class_uid(sop_class)
                    .media_storage_sop_instance_uid(sop_uid),
            )
            .expect("part10 meta");
        let mut out = Vec::new();
        file_obj.write_all(&mut out).expect("write part10");
        out
    }

    let remote_dir = TempDir::new().unwrap();
    let local_dir = TempDir::new().unwrap();
    let remote_store = Arc::new(DicomLanceStore::new(remote_dir.path()));
    let local_store = Arc::new(DicomLanceStore::new(local_dir.path()));

    let current_uid = "1.2.826.0.1.3680043.10.9900.100";
    let prior_new_uid = "1.2.826.0.1.3680043.10.9900.200";
    let prior_mid_uid = "1.2.826.0.1.3680043.10.9900.300";
    let prior_old_uid = "1.2.826.0.1.3680043.10.9900.400";
    let prior_mr_uid = "1.2.826.0.1.3680043.10.9900.500";

    let current_dcm = make_study_part10(
        current_uid,
        "1.2.826.0.1.3680043.10.9900.100.1",
        "1.2.826.0.1.3680043.10.9900.100.1.1",
        "PAT-PREFETCH-1",
        "20260601",
        "CT",
        "CHEST",
    );
    let prior_new_dcm = make_study_part10(
        prior_new_uid,
        "1.2.826.0.1.3680043.10.9900.200.1",
        "1.2.826.0.1.3680043.10.9900.200.1.1",
        "PAT-PREFETCH-1",
        "20260401",
        "CT",
        "CHEST",
    );
    let prior_mid_dcm = make_study_part10(
        prior_mid_uid,
        "1.2.826.0.1.3680043.10.9900.300.1",
        "1.2.826.0.1.3680043.10.9900.300.1.1",
        "PAT-PREFETCH-1",
        "20260115",
        "CT",
        "CHEST",
    );
    let prior_old_dcm = make_study_part10(
        prior_old_uid,
        "1.2.826.0.1.3680043.10.9900.400.1",
        "1.2.826.0.1.3680043.10.9900.400.1.1",
        "PAT-PREFETCH-1",
        "20240101",
        "CT",
        "CHEST",
    );
    let prior_mr_dcm = make_study_part10(
        prior_mr_uid,
        "1.2.826.0.1.3680043.10.9900.500.1",
        "1.2.826.0.1.3680043.10.9900.500.1.1",
        "PAT-PREFETCH-1",
        "20260501",
        "MR",
        "CHEST",
    );

    let remote_parsed = tomo::dicom_ingest::parse_dicom_instances(&[
        Bytes::from(current_dcm.clone()),
        Bytes::from(prior_new_dcm),
        Bytes::from(prior_mid_dcm),
        Bytes::from(prior_old_dcm),
        Bytes::from(prior_mr_dcm),
    ])
    .unwrap();
    remote_store.ingest(&remote_parsed).await.unwrap();

    let local_parsed =
        tomo::dicom_ingest::parse_dicom_instances(&[Bytes::from(current_dcm)]).unwrap();
    local_store.ingest(&local_parsed).await.unwrap();

    // Start local DIMSE SCP receiver (`LOCAL_AE`) to ingest C-STORE sub-ops from C-MOVE
    let local_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local_listener.local_addr().unwrap();
    let (local_tx, local_rx) = tokio::sync::watch::channel(false);
    let local_dimse_cfg = DimseConfig {
        ae_title: "LOCAL_AE".to_string(),
        strict_ae_title: true,
        ..DimseConfig::default()
    };
    let local_handle = tokio::spawn(tomo::dimse::serve_dimse_scp_with_shutdown(
        local_listener,
        Arc::clone(&local_store),
        local_dimse_cfg,
        Arc::new(AppMetrics::new()),
        local_rx,
    ));

    // Start remote PACS DIMSE SCP (`REMOTE_AE`) configured to route C-MOVE to `LOCAL_AE`
    let mut remote_dests = std::collections::BTreeMap::new();
    remote_dests.insert("LOCAL_AE".to_string(), local_addr.to_string());
    let remote_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote_addr = remote_listener.local_addr().unwrap();
    let (remote_tx, remote_rx) = tokio::sync::watch::channel(false);
    let remote_dimse_cfg = DimseConfig {
        ae_title: "REMOTE_AE".to_string(),
        strict_ae_title: true,
        move_destinations: remote_dests,
        ..DimseConfig::default()
    };
    let remote_handle = tokio::spawn(tomo::dimse::serve_dimse_scp_with_shutdown(
        remote_listener,
        Arc::clone(&remote_store),
        remote_dimse_cfg,
        Arc::new(AppMetrics::new()),
        remote_rx,
    ));

    let mut local_move_dests = std::collections::BTreeMap::new();
    local_move_dests.insert("REMOTE_AE".to_string(), remote_addr.to_string());
    let cfg = ServerConfig {
        read_tokens: vec!["read-tok".to_string()],
        annotate_tokens: vec!["ann-tok".to_string()],
        dimse_ae_title: Some("LOCAL_AE".to_string()),
        dimse_port: Some(local_addr.port()),
        dimse_move_destinations: local_move_dests,
        ..ServerConfig::default()
    };
    let app = build_router_with_config(Arc::clone(&local_store), None, cfg);

    // 1. RBAC guard: Read token -> 403 Forbidden; OpenAPI advertises /api/studies/{study}/prefetch
    let denied = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/studies/{current_uid}/prefetch"))
                .header(header::AUTHORIZATION, "Bearer read-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"source_ae":"REMOTE_AE","dry_run":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let oapi_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/openapi.json")
                .header(header::AUTHORIZATION, "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oapi_res.status(), StatusCode::OK);
    let oapi_json: serde_json::Value =
        serde_json::from_slice(&oapi_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(oapi_json["paths"]["/api/studies/{study}/prefetch"]["post"].is_object());

    // 2. Dry-run selects newest 2 matching priors (excludes self, too-old 20240101, and MR) without moving
    let dry_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/studies/{current_uid}/prefetch"))
                .header(header::AUTHORIZATION, "Bearer ann-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"source_ae":"REMOTE_AE","max_priors":2,"dry_run":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dry_res.status(), StatusCode::OK);
    let dry_json: serde_json::Value =
        serde_json::from_slice(&dry_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(dry_json["dry_run"], true);
    assert_eq!(
        dry_json["selected_prior_uids"],
        serde_json::json!([prior_new_uid, prior_mid_uid])
    );
    assert_eq!(dry_json["moved_priors"], serde_json::json!([]));
    assert_eq!(
        local_store
            .query_series_rows(None, None, None)
            .await
            .unwrap()
            .len(),
        1
    );

    // 3. Live execution pulls the 2 missing priors via C-FIND -> C-MOVE -> C-STORE
    let run_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/studies/{current_uid}/prefetch"))
                .header(header::AUTHORIZATION, "Bearer ann-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"source_ae":"REMOTE_AE","max_priors":2}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(run_res.status(), StatusCode::OK);
    let run_json: serde_json::Value =
        serde_json::from_slice(&run_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(run_json["dry_run"], false);
    assert_eq!(run_json["moved_priors"].as_array().unwrap().len(), 2);
    assert_eq!(run_json["total_completed_subops"], 2);
    assert_eq!(run_json["total_failed_subops"], 0);

    let local_studies: std::collections::BTreeSet<String> = local_store
        .query_series_rows(None, None, None)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.study_instance_uid)
        .collect();
    assert_eq!(local_studies.len(), 3);
    assert!(local_studies.contains(current_uid));
    assert!(local_studies.contains(prior_new_uid));
    assert!(local_studies.contains(prior_mid_uid));

    let metrics_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(header::AUTHORIZATION, "Bearer read-tok")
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
    assert!(metrics_text.contains("tomo_prefetch_priors_moved_total 2"));

    // 4. Re-running reports both priors as already local with zero redundant C-MOVEs
    let rerun_res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/studies/{current_uid}/prefetch"))
                .header(header::AUTHORIZATION, "Bearer ann-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"source_ae":"REMOTE_AE","max_priors":2}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rerun_res.status(), StatusCode::OK);
    let rerun_json: serde_json::Value =
        serde_json::from_slice(&rerun_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        rerun_json["already_local_uids"],
        serde_json::json!([prior_new_uid, prior_mid_uid])
    );
    assert_eq!(rerun_json["moved_priors"], serde_json::json!([]));
    assert_eq!(rerun_json["total_completed_subops"], 0);

    let _ = remote_tx.send(true);
    let _ = local_tx.send(true);
    let _ = remote_handle.await;
    let _ = local_handle.await;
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

#[tokio::test]
async fn dimse_storage_commitment_same_association_and_mixed_failures() {
    use axum::extract::State;
    use axum::routing::post;
    use axum::Router;
    use std::sync::Mutex;
    use tokio::net::TcpListener;
    use tomo::dimse::{
        send_storage_commitment, serve_dimse_scp_with_audit_and_shutdown, DimseConfig,
        StorageCommitmentSopRef, STGCMT_EVENT_FAILURES, STGCMT_EVENT_SUCCESS,
        STGCMT_FAILURE_CLASS_INSTANCE_CONFLICT, STGCMT_FAILURE_NO_SUCH_OBJECT,
    };

    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path().join("lake")));
    let metrics = Arc::new(AppMetrics::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());

    // Start local webhook sink to verify zero-PHI storage.committed payloads.
    let events: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let wh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wh_addr = wh_listener.local_addr().unwrap();
    let wh_app = Router::new()
        .route(
            "/hook",
            post(
                |State(ev): State<Arc<Mutex<Vec<serde_json::Value>>>>,
                 axum::Json(body): axum::Json<serde_json::Value>| async move {
                    ev.lock().unwrap().push(body);
                    StatusCode::OK
                },
            ),
        )
        .with_state(Arc::clone(&events));
    let wh_task = tokio::spawn(async move {
        let _ = axum::serve(wh_listener, wh_app).await;
    });

    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::new(
        vec![tomo::webhooks::WebhookTargetConfig {
            id: "stgcmt-wh".to_string(),
            url: format!("http://{wh_addr}/hook"),
            secret: None,
            events: vec!["storage.committed".to_string()],
            max_retries: 1,
            timeout_ms: 2_000,
        }],
        Arc::clone(&metrics),
    ));

    // Ingest 2 real CT slices into Lance.
    let phantom_dir = tmp.path().join("phantoms");
    let files = tomo::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
    let raw_bytes: Vec<bytes::Bytes> = files
        .iter()
        .take(2)
        .map(|p| bytes::Bytes::from(std::fs::read(p).unwrap()))
        .collect();
    let parsed = tomo::dicom_ingest::parse_dicom_instances_with_deid(&raw_bytes, None).unwrap();
    let valid_refs: Vec<StorageCommitmentSopRef> = parsed
        .iter()
        .flat_map(|s| {
            s.frames.iter().map(|f| StorageCommitmentSopRef {
                sop_class_uid: f.sop_class_uid.clone(),
                sop_instance_uid: f.sop_instance_uid.clone(),
            })
        })
        .collect();
    assert_eq!(valid_refs.len(), 2);
    store.ingest(&parsed).await.unwrap();

    let dimse_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dimse_addr = dimse_listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let dimse_cfg = DimseConfig {
        ae_title: "TOMO".to_string(),
        webhooks: Some(Arc::clone(&webhooks)),
        ..DimseConfig::default()
    };
    let scp_store = Arc::clone(&store);
    let scp_metrics = Arc::clone(&metrics);
    let scp_audit = Arc::clone(&audit);
    let scp_task = tokio::spawn(async move {
        let _ = serve_dimse_scp_with_audit_and_shutdown(
            dimse_listener,
            scp_store,
            dimse_cfg,
            scp_metrics,
            scp_audit,
            shutdown_rx,
        )
        .await;
    });

    // 1. Mixed request: 2 valid + 1 missing (0x0112) + 1 class/instance conflict (0x0119).
    let tx_mixed = "2.25.100000000000000001";
    let mut mixed_refs = valid_refs.clone();
    mixed_refs.push(StorageCommitmentSopRef {
        sop_class_uid: valid_refs[0].sop_class_uid.clone(),
        sop_instance_uid: "1.2.3.999.missing".to_string(),
    });
    mixed_refs.push(StorageCommitmentSopRef {
        sop_class_uid: "1.2.840.10008.5.1.4.1.1.4".to_string(), // MR instead of CT
        sop_instance_uid: valid_refs[0].sop_instance_uid.clone(),
    });
    let res_mixed = send_storage_commitment(dimse_addr, "SCU_SAME", "TOMO", tx_mixed, &mixed_refs)
        .await
        .expect("mixed storage commitment");
    assert_eq!(res_mixed.transaction_uid, tx_mixed);
    assert_eq!(res_mixed.event_type_id, STGCMT_EVENT_FAILURES);
    assert_eq!(res_mixed.committed.len(), 2);
    assert_eq!(res_mixed.failed.len(), 2);
    let reasons: std::collections::BTreeSet<u16> =
        res_mixed.failed.iter().map(|f| f.failure_reason).collect();
    assert!(reasons.contains(&STGCMT_FAILURE_NO_SUCH_OBJECT));
    assert!(reasons.contains(&STGCMT_FAILURE_CLASS_INSTANCE_CONFLICT));

    // 2. All-valid request -> EventTypeID 1.
    let tx_ok = "2.25.100000000000000002";
    let res_ok = send_storage_commitment(dimse_addr, "SCU_SAME", "TOMO", tx_ok, &valid_refs)
        .await
        .expect("valid storage commitment");
    assert_eq!(res_ok.transaction_uid, tx_ok);
    assert_eq!(res_ok.event_type_id, STGCMT_EVENT_SUCCESS);
    assert_eq!(res_ok.committed.len(), 2);
    assert!(res_ok.failed.is_empty());

    // Wait briefly for async webhook deliveries.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if events.lock().unwrap().len() >= 2 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "timed out waiting for storage.committed webhooks");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let captured = events.lock().unwrap().clone();
    assert_eq!(captured.len(), 2);
    for ev in &captured {
        assert_eq!(ev["event"], "storage.committed");
        assert_eq!(ev["data"]["delivery_mode"], "same_association");
        let serialized = ev.to_string();
        assert!(!serialized.contains(tx_mixed));
        assert!(!serialized.contains(tx_ok));
        assert!(!serialized.contains(&valid_refs[0].sop_instance_uid));
    }

    let prom = metrics.render_prometheus(None);
    assert!(prom.contains("tomo_dimse_commands_total{command=\"n_action\",outcome=\"success\"} 2"));
    assert!(prom.contains("tomo_dimse_commands_total{command=\"n_event_report\",outcome=\"success\"} 2"));

    let _ = shutdown_tx.send(true);
    let _ = scp_task.await;
    wh_task.abort();
}

#[tokio::test]
async fn dimse_storage_commitment_reverse_association_callback_and_staging_spooler() {
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tomo::dimse::{
        build_storage_commitment_action_dataset, encode_associate_ac, encode_dimse_command,
        parse_associate_rq, parse_dimse_command, parse_storage_commitment_event_dataset,
        read_pdu, send_c_store_part10_batch, serve_dimse_scp_with_audit_and_shutdown, write_pdu,
        AcceptedContext, AssociateAc, DimseCommand, DimseConfig, ProposedContext, RoleSelection,
        StorageCommitmentSopRef, APPLICATION_CONTEXT_UID, CMD_N_ACTION_RQ, CMD_N_ACTION_RSP,
        CMD_N_EVENT_REPORT_RQ, CMD_N_EVENT_REPORT_RSP, DIMSE_DATASET_PRESENT, DIMSE_NO_DATASET,
        DIMSE_STATUS_SUCCESS, IMPL_CLASS_UID, IMPL_VERSION_NAME, PDU_ASSOCIATE_AC,
        PDU_ASSOCIATE_RQ, PDU_P_DATA_TF, PDU_RELEASE_RP, PDU_RELEASE_RQ, STGCMT_ACTION_REQUEST,
        STGCMT_EVENT_SUCCESS, STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
        STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID,
    };
    use tomo::spool::{IngestMode, SpoolConfig, StudySpooler};

    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path().join("empty-lake")));
    let metrics = Arc::new(AppMetrics::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());

    // Start reverse-association callback SCP listener acting as Storage Commitment SCU.
    let cb_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cb_addr = cb_listener.local_addr().unwrap();
    let (cb_tx, cb_rx) = oneshot::channel();
    let cb_task = tokio::spawn(async move {
        let (mut sock, _) = cb_listener.accept().await.expect("accept reverse assoc");
        let pdu = read_pdu(&mut sock, 65_536 + 128).await.expect("read assoc rq");
        assert_eq!(pdu.pdu_type, PDU_ASSOCIATE_RQ);
        let rq = parse_associate_rq(&pdu.payload).expect("parse assoc rq");
        assert_eq!(rq.role_selections.len(), 1);
        assert_eq!(rq.role_selections[0].scu_role, 0);
        assert_eq!(rq.role_selections[0].scp_role, 1);

        let ac = AssociateAc {
            protocol_version: 1,
            called_ae: rq.called_ae,
            calling_ae: rq.calling_ae,
            application_context: APPLICATION_CONTEXT_UID.to_string(),
            presentation_contexts: vec![AcceptedContext {
                id: rq.presentation_contexts[0].id,
                result: 0,
                transfer_syntax: Some("1.2.840.10008.1.2.1".to_string()),
            }],
            max_pdu_length: 65_536,
            impl_class_uid: Some(IMPL_CLASS_UID.to_string()),
            impl_version_name: Some(IMPL_VERSION_NAME.to_string()),
            role_selections: rq.role_selections,
        };
        write_pdu(&mut sock, PDU_ASSOCIATE_AC, &encode_associate_ac(&ac).unwrap())
            .await
            .expect("send assoc ac");

        // Read P-DATA-TF fragments for N-EVENT-REPORT-RQ command + dataset.
        let mut cmd_buf = Vec::new();
        let mut ds_buf = Vec::new();
        let mut cmd_done = false;
        let mut ds_done = false;
        let mut pc_id = 1u8;
        while !(cmd_done && ds_done) {
            let pdu = read_pdu(&mut sock, 65_536 + 128).await.expect("read pdata");
            assert_eq!(pdu.pdu_type, PDU_P_DATA_TF);
            let mut pos = 0usize;
            while pos + 6 <= pdu.payload.len() {
                let item_len = u32::from_be_bytes([
                    pdu.payload[pos],
                    pdu.payload[pos + 1],
                    pdu.payload[pos + 2],
                    pdu.payload[pos + 3],
                ]) as usize;
                pc_id = pdu.payload[pos + 4];
                let hdr = pdu.payload[pos + 5];
                let data = &pdu.payload[pos + 6..pos + 4 + item_len];
                if (hdr & 0x01) != 0 {
                    cmd_buf.extend_from_slice(data);
                    if (hdr & 0x02) != 0 {
                        cmd_done = true;
                    }
                } else {
                    ds_buf.extend_from_slice(data);
                    if (hdr & 0x02) != 0 {
                        ds_done = true;
                    }
                }
                pos += 4 + item_len;
            }
        }
        let ev_cmd = parse_dimse_command(&cmd_buf).expect("parse N-EVENT-REPORT-RQ");
        assert_eq!(ev_cmd.command_field, CMD_N_EVENT_REPORT_RQ);
        assert_eq!(ev_cmd.event_type_id, Some(STGCMT_EVENT_SUCCESS));

        // Parse dataset using Explicit VR Little Endian Part-10 wrapper.
        let meta = dicom_object::FileMetaTableBuilder::new()
            .transfer_syntax("1.2.840.10008.1.2.1")
            .media_storage_sop_class_uid(STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID)
            .media_storage_sop_instance_uid(STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID)
            .build()
            .unwrap();
        let meta_obj = dicom_object::FileDicomObject::new_empty_with_meta(meta);
        let mut part10 = Vec::with_capacity(256 + ds_buf.len());
        meta_obj.write_all(&mut part10).unwrap();
        part10.extend_from_slice(&ds_buf);
        let obj = dicom_object::from_reader(std::io::Cursor::new(part10)).expect("decode ev ds");
        let res = parse_storage_commitment_event_dataset(&obj, STGCMT_EVENT_SUCCESS)
            .expect("parse event dataset");

        // Reply N-EVENT-REPORT-RSP (0x0000).
        let rsp = DimseCommand {
            affected_sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
            command_field: CMD_N_EVENT_REPORT_RSP,
            message_id_being_responded_to: ev_cmd.message_id,
            data_set_type: DIMSE_NO_DATASET,
            status: Some(DIMSE_STATUS_SUCCESS),
            affected_sop_instance_uid: Some(
                STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string(),
            ),
            event_type_id: Some(STGCMT_EVENT_SUCCESS),
            ..DimseCommand::default()
        };
        let rsp_bytes = encode_dimse_command(&rsp);
        let mut pdv = Vec::with_capacity(6 + rsp_bytes.len());
        pdv.extend_from_slice(&((2 + rsp_bytes.len()) as u32).to_be_bytes());
        pdv.push(pc_id);
        pdv.push(0x03);
        pdv.extend_from_slice(&rsp_bytes);
        write_pdu(&mut sock, PDU_P_DATA_TF, &pdv).await.unwrap();

        let rel = read_pdu(&mut sock, 1024).await.unwrap();
        assert_eq!(rel.pdu_type, PDU_RELEASE_RQ);
        write_pdu(&mut sock, PDU_RELEASE_RP, &[0u8; 4]).await.unwrap();
        let _ = cb_tx.send(res);
    });

    // Run Tomo DIMSE SCP in Staging mode (no Lance write!) with CALLBACK_SCU registered.
    let spooler = StudySpooler::open(
        SpoolConfig {
            spool_dir: tmp.path().join("spool"),
            ingest_mode: IngestMode::Staging,
            grace_ms: 60_000,
            idle_debounce_ms: 60_000,
            max_study_wait_ms: 120_000,
            scan_interval_ms: 50,
            ..SpoolConfig::default()
        },
        None,
        None,
        Some(Arc::clone(&metrics)),
    )
    .unwrap();

    let mut move_destinations = std::collections::BTreeMap::new();
    move_destinations.insert("CALLBACK_SCU".to_string(), cb_addr.to_string());

    let dimse_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dimse_addr = dimse_listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let dimse_cfg = DimseConfig {
        ae_title: "TOMO".to_string(),
        ingest_mode: IngestMode::Staging,
        spooler: Some(Arc::clone(&spooler)),
        move_destinations,
        ..DimseConfig::default()
    };
    let scp_store = Arc::clone(&store);
    let scp_metrics = Arc::clone(&metrics);
    let scp_audit = Arc::clone(&audit);
    let scp_task = tokio::spawn(async move {
        let _ = serve_dimse_scp_with_audit_and_shutdown(
            dimse_listener,
            scp_store,
            dimse_cfg,
            scp_metrics,
            scp_audit,
            shutdown_rx,
        )
        .await;
    });

    // Generate 1 CT SOP, C-STORE it into Staging spooler.
    let phantom_dir = tmp.path().join("phantoms");
    let files = tomo::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
    let first_bytes = std::fs::read(&files[0]).unwrap();
    let parsed = tomo::dicom_ingest::parse_dicom_instances_with_deid(
        &[bytes::Bytes::from(first_bytes.clone())],
        None,
    )
    .unwrap();
    let sop_ref = StorageCommitmentSopRef {
        sop_class_uid: parsed[0].frames[0].sop_class_uid.clone(),
        sop_instance_uid: parsed[0].frames[0].sop_instance_uid.clone(),
    };
    send_c_store_part10_batch(dimse_addr, "CALLBACK_SCU", "TOMO", &[first_bytes.as_slice()])
        .await
        .expect("C-STORE into staging spooler");

    // Open association from CALLBACK_SCU, send N-ACTION-RQ, expect immediate N-ACTION-RSP, release.
    let mut sock = tokio::net::TcpStream::connect(dimse_addr).await.unwrap();
    let rq = tomo::dimse::AssociateRq {
        protocol_version: 1,
        called_ae: "TOMO".to_string(),
        calling_ae: "CALLBACK_SCU".to_string(),
        application_context: APPLICATION_CONTEXT_UID.to_string(),
        presentation_contexts: vec![ProposedContext {
            id: 1,
            abstract_syntax: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
            transfer_syntaxes: vec!["1.2.840.10008.1.2.1".to_string()],
        }],
        max_pdu_length: 65_536,
        impl_class_uid: Some(IMPL_CLASS_UID.to_string()),
        impl_version_name: Some(IMPL_VERSION_NAME.to_string()),
        role_selections: vec![RoleSelection {
            sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
            scu_role: 1,
            scp_role: 0,
        }],
    };
    write_pdu(
        &mut sock,
        PDU_ASSOCIATE_RQ,
        &tomo::dimse::encode_associate_rq(&rq).unwrap(),
    )
    .await
    .unwrap();
    let ac_pdu = read_pdu(&mut sock, 65_536 + 128).await.unwrap();
    assert_eq!(ac_pdu.pdu_type, PDU_ASSOCIATE_AC);

    let tx_uid = "2.25.300000000000000003";
    let action_ds = build_storage_commitment_action_dataset(tx_uid, std::slice::from_ref(&sop_ref));
    let mut ds_bytes = Vec::new();
    action_ds
        .with_meta(
            dicom_object::FileMetaTableBuilder::new()
                .transfer_syntax("1.2.840.10008.1.2.1")
                .media_storage_sop_class_uid(STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID)
                .media_storage_sop_instance_uid(STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID),
        )
        .unwrap()
        .write_dataset(&mut ds_bytes)
        .unwrap();
    let action_cmd = DimseCommand {
        affected_sop_class_uid: String::new(),
        requested_sop_class_uid: Some(STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string()),
        command_field: CMD_N_ACTION_RQ,
        message_id: Some(1),
        data_set_type: DIMSE_DATASET_PRESENT,
        requested_sop_instance_uid: Some(
            STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string(),
        ),
        action_type_id: Some(STGCMT_ACTION_REQUEST),
        ..DimseCommand::default()
    };
    let cmd_bytes = encode_dimse_command(&action_cmd);
    let mut cmd_pdv = Vec::with_capacity(6 + cmd_bytes.len());
    cmd_pdv.extend_from_slice(&((2 + cmd_bytes.len()) as u32).to_be_bytes());
    cmd_pdv.push(1);
    cmd_pdv.push(0x03);
    cmd_pdv.extend_from_slice(&cmd_bytes);
    write_pdu(&mut sock, PDU_P_DATA_TF, &cmd_pdv).await.unwrap();

    let mut ds_pdv = Vec::with_capacity(6 + ds_bytes.len());
    ds_pdv.extend_from_slice(&((2 + ds_bytes.len()) as u32).to_be_bytes());
    ds_pdv.push(1);
    ds_pdv.push(0x02);
    ds_pdv.extend_from_slice(&ds_bytes);
    write_pdu(&mut sock, PDU_P_DATA_TF, &ds_pdv).await.unwrap();

    let rsp_pdu = read_pdu(&mut sock, 65_536 + 128).await.unwrap();
    assert_eq!(rsp_pdu.pdu_type, PDU_P_DATA_TF);
    let rsp_cmd = parse_dimse_command(&rsp_pdu.payload[6..]).unwrap();
    assert_eq!(rsp_cmd.command_field, CMD_N_ACTION_RSP);
    assert_eq!(rsp_cmd.status, Some(DIMSE_STATUS_SUCCESS));

    write_pdu(&mut sock, PDU_RELEASE_RQ, &[0u8; 4]).await.unwrap();
    let _ = read_pdu(&mut sock, 1024).await;

    // Reverse association callback must arrive and commit the SOP staged in the WAL spooler.
    let cb_result = tokio::time::timeout(std::time::Duration::from_secs(5), cb_rx)
        .await
        .expect("reverse callback timeout")
        .expect("reverse callback result");
    assert_eq!(cb_result.transaction_uid, tx_uid);
    assert_eq!(cb_result.event_type_id, STGCMT_EVENT_SUCCESS);
    assert_eq!(cb_result.committed, vec![sop_ref]);
    assert!(cb_result.failed.is_empty());

    let _ = cb_task.await;
    let _ = shutdown_tx.send(true);
    let _ = scp_task.await;
    spooler.shutdown().await.unwrap();
}

#[tokio::test]
async fn dimse_ihe_swf_mwl_scp_and_mpps_n_create_n_set_sync_ups_worklist() {
    use axum::extract::State;
    use axum::routing::post;
    use axum::Router;
    use std::sync::Mutex;
    use tokio::net::TcpListener;
    use tomo::dimse::{
        build_mpps_create_dataset, build_mpps_set_dataset, send_mpps_n_create, send_mpps_n_set,
        send_mwl_find_to_destination, serve_dimse_scp_with_audit_and_shutdown, DimseConfig,
    };
    use tomo::mwl::{build_mwl_cfind_dataset, parse_mwl_cfind_response, MwlQueryRequest};
    use tomo::ups::{MppsPerformedSeries, UpsWorklist};

    let tmp = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(tmp.path().join("lake")));
    let metrics = Arc::new(AppMetrics::new());
    let audit = Arc::new(tomo::audit::AuditSink::noop());
    let jobs = Arc::new(tomo::jobs::JobManager::new());

    // Local webhook sink verifying zero-PHI mpps.created and mpps.updated events.
    let events: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let wh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wh_addr = wh_listener.local_addr().unwrap();
    let wh_app = Router::new()
        .route(
            "/hook",
            post(
                |State(ev): State<Arc<Mutex<Vec<serde_json::Value>>>>,
                 axum::Json(body): axum::Json<serde_json::Value>| async move {
                    ev.lock().unwrap().push(body);
                    StatusCode::OK
                },
            ),
        )
        .with_state(Arc::clone(&events));
    let wh_task = tokio::spawn(async move {
        let _ = axum::serve(wh_listener, wh_app).await;
    });
    let webhooks = Arc::new(tomo::webhooks::WebhookDispatcher::new(
        vec![tomo::webhooks::WebhookTargetConfig {
            id: "mpps-wh".to_string(),
            url: format!("http://{wh_addr}/hook"),
            secret: None,
            events: vec!["mpps.created".to_string(), "mpps.updated".to_string()],
            max_retries: 1,
            timeout_ms: 2_000,
        }],
        Arc::clone(&metrics),
    ));

    let shared_worklist = Arc::new(
        UpsWorklist::new(
            Some(tmp.path().join("ups_worklist.json")),
            false,
            "RAD_SWF".to_string(),
            Arc::clone(&metrics),
        )
        .unwrap(),
    );

    let cfg = ServerConfig {
        worklist: Some(Arc::clone(&shared_worklist)),
        ..ServerConfig::default()
    };
    let app = tomo::api::build_router_with_gateway_services(
        Arc::clone(&store),
        None,
        cfg,
        Arc::clone(&metrics),
        jobs,
        Arc::clone(&audit),
        Arc::clone(&webhooks),
        None,
    );

    // 1. Seed two scheduled workitems (CT + MR) over HTTP.
    let ct_study = "1.2.826.0.1.3680043.10.5432.77001";
    let mr_study = "1.2.826.0.1.3680043.10.5432.77002";
    let ct_create = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/workitems")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "workitem_uid": "2.25.77001",
                        "study_instance_uid": ct_study,
                        "patient_id": "PAT-CT-77",
                        "patient_name": "Doe^Jane",
                        "modality": "CT",
                        "accession_number": "ACC-77001",
                        "scheduled_date": "20261231",
                        "assigned_to": "CT_SCANNER_1",
                        "procedure_step_label": "Chest CT Contrast",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ct_create.status(), StatusCode::CREATED);

    let mr_create = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/workitems")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "workitem_uid": "2.25.77002",
                        "study_instance_uid": mr_study,
                        "patient_id": "PAT-MR-77",
                        "patient_name": "Smith^Bob",
                        "modality": "MR",
                        "accession_number": "ACC-77002",
                        "scheduled_date": "20261231",
                        "assigned_to": "MR_SCANNER_1",
                        "procedure_step_label": "Brain MRI",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mr_create.status(), StatusCode::CREATED);

    // 2. Start Tomo DIMSE SCP sharing the same UpsWorklist.
    let dimse_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dimse_addr = dimse_listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let dimse_cfg = DimseConfig {
        ae_title: "TOMO".to_string(),
        worklist: Some(Arc::clone(&shared_worklist)),
        webhooks: Some(Arc::clone(&webhooks)),
        ..DimseConfig::default()
    };
    let scp_task = tokio::spawn(async move {
        let _ = serve_dimse_scp_with_audit_and_shutdown(
            dimse_listener,
            store,
            dimse_cfg,
            metrics,
            audit,
            shutdown_rx,
        )
        .await;
    });

    // 3. Query MWL SCP filtered to CT_SCANNER_1 / CT -> returns only the CT item.
    let mwl_query = build_mwl_cfind_dataset(&MwlQueryRequest {
        source_ae: "TOMO".to_string(),
        scheduled_station_ae: Some("CT_SCANNER_1".to_string()),
        modality: Some("CT".to_string()),
        scheduled_date: Some("20261201-20261231".to_string()),
        ..Default::default()
    })
    .unwrap();
    let raw_matches = send_mwl_find_to_destination(
        &dimse_addr.to_string(),
        "CT_SCANNER_1",
        "TOMO",
        &mwl_query,
        None,
    )
    .await
    .expect("MWL C-FIND");
    assert_eq!(raw_matches.len(), 1);
    let mwl_item = parse_mwl_cfind_response(&raw_matches[0]);
    assert_eq!(mwl_item.patient_id.as_deref(), Some("PAT-CT-77"));
    assert_eq!(mwl_item.patient_name.as_deref(), Some("Doe^Jane"));
    assert_eq!(mwl_item.study_instance_uid.as_deref(), Some(ct_study));
    assert_eq!(mwl_item.accession_number.as_deref(), Some("ACC-77001"));
    assert_eq!(mwl_item.modality.as_deref(), Some("CT"));
    assert_eq!(mwl_item.scheduled_station_ae.as_deref(), Some("CT_SCANNER_1"));
    assert_eq!(mwl_item.scheduled_start_date.as_deref(), Some("20261231"));

    // 4. MPPS N-CREATE (IN PROGRESS) -> auto-transitions CT workitem to IN PROGRESS.
    let mpps_uid = "2.25.77001.100";
    let create_ds = build_mpps_create_dataset(
        "CT_SCANNER_1",
        "CT",
        "PAT-CT-77",
        "Doe^Jane",
        ct_study,
        "ACC-77001",
        "2.25.77001",
        "20261231",
        "081500",
    );
    let created_uid = send_mpps_n_create(
        dimse_addr,
        "CT_SCANNER_1",
        "TOMO",
        Some(mpps_uid),
        &create_ds,
    )
    .await
    .expect("MPPS N-CREATE");
    assert_eq!(created_uid, mpps_uid);
    assert_eq!(
        shared_worklist.get("2.25.77001").unwrap().state,
        tomo::ups::UpsState::InProgress
    );

    // Duplicate N-CREATE must fail with 0x0111.
    let dup_err = send_mpps_n_create(
        dimse_addr,
        "CT_SCANNER_1",
        "TOMO",
        Some(mpps_uid),
        &create_ds,
    )
    .await
    .unwrap_err();
    assert!(dup_err.to_string().contains("0x0111"), "unexpected dup error: {dup_err}");

    // 5. MPPS N-SET (COMPLETED) -> auto-transitions CT workitem to COMPLETED.
    let set_ds = build_mpps_set_dataset(
        "COMPLETED",
        "20261231",
        "082200",
        &[MppsPerformedSeries {
            series_instance_uid: format!("{ct_study}.1"),
            series_description: Some("Axial Lung".to_string()),
            protocol_name: Some("Chest_CT".to_string()),
            performing_physician: Some("House^Gregory".to_string()),
            referenced_instance_count: 3,
        }],
    );
    send_mpps_n_set(dimse_addr, "CT_SCANNER_1", "TOMO", mpps_uid, &set_ds)
        .await
        .expect("MPPS N-SET COMPLETED");
    assert_eq!(
        shared_worklist.get("2.25.77001").unwrap().state,
        tomo::ups::UpsState::Completed
    );

    // Subsequent N-SET on finalized MPPS must fail with 0x0110.
    let final_err = send_mpps_n_set(dimse_addr, "CT_SCANNER_1", "TOMO", mpps_uid, &set_ds)
        .await
        .unwrap_err();
    assert!(
        final_err.to_string().contains("0x0110"),
        "unexpected finalized error: {final_err}"
    );

    // 6. Inspect GET /api/gateway/mpps?status=COMPLETED.
    let mpps_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/gateway/mpps?status=COMPLETED")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mpps_resp.status(), StatusCode::OK);
    let mpps_json: serde_json::Value = serde_json::from_slice(
        &mpps_resp.into_body().collect().await.unwrap().to_bytes(),
    )
    .unwrap();
    assert_eq!(mpps_json["count"], 1);
    assert_eq!(mpps_json["items"][0]["mpps_uid"], mpps_uid);
    assert_eq!(
        mpps_json["items"][0]["performed_series"][0]["referenced_instance_count"],
        3
    );

    // Verify zero-PHI mpps.created & mpps.updated webhooks arrived.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if events.lock().unwrap().len() >= 2 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for mpps webhooks"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let captured = events.lock().unwrap().clone();
    assert_eq!(captured.len(), 2);
    for ev in &captured {
        let s = ev.to_string();
        assert!(!s.contains("PAT-CT-77"));
        assert!(!s.contains("Doe^Jane"));
        assert!(!s.contains("ACC-77001"));
        assert!(!s.contains(ct_study));
        assert!(!s.contains(mpps_uid));
    }

    let _ = shutdown_tx.send(true);
    let _ = scp_task.await;
    wh_task.abort();
}

#[tokio::test]
async fn test_rtstruct_create_list_and_raw_dicomweb_ingest() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path().to_path_buf()));
    seed_phantoms_into_store(&store).await.unwrap();

    let cfg = ServerConfig {
        api_token: Some("rt-token".to_string()),
        ..Default::default()
    };
    let app = build_router_with_config(store.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let rt_url = format!("http://{addr}/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/rtstructs");

    // 1. Create RTSTRUCT via REST API with 2 ROIs
    let create_resp = client
        .post(&rt_url)
        .header("Authorization", "Bearer rt-token")
        .json(&serde_json::json!({
            "label": "CHEST_PLAN",
            "name": "Thoracic OAR & Target",
            "rois": [
                {
                    "roi_name": "PTV_LUNG",
                    "roi_description": "Primary target volume",
                    "roi_interpreted_type": "PTV",
                    "display_color_rgb": [255, 64, 64],
                    "contours": [{
                        "geometric_type": "CLOSED_PLANAR",
                        "points": [[-10.0, -10.0, 0.0], [10.0, -10.0, 0.0], [10.0, 10.0, 0.0], [-10.0, 10.0, 0.0]]
                    }]
                },
                {
                    "roi_name": "SPINAL_CORD",
                    "roi_interpreted_type": "ORGAN",
                    "contours": [{
                        "geometric_type": "POINT",
                        "points": [[0.0, 20.0, 2.5]]
                    }]
                }
            ]
        }))
        .send()
        .await
        .unwrap();
    let status = create_resp.status();
    let create_body = create_resp.text().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::CREATED, "create_body: {create_body}");
    let created: serde_json::Value = serde_json::from_str(&create_body).unwrap();
    let rt_sop_uid = created["rt_sop_instance_uid"].as_str().unwrap().to_string();
    assert_eq!(created["summary"]["structure_set_label"], "CHEST_PLAN");
    assert_eq!(created["summary"]["rois"].as_array().unwrap().len(), 2);

    // 2. GET lists created RTSTRUCT with full contour geometry
    let list_json: serde_json::Value = client
        .get(&rt_url)
        .header("Authorization", "Bearer rt-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items = list_json["rtstructs"].as_array().unwrap();
    assert!(items.iter().any(|it| {
        it["rt_sop_instance_uid"] == rt_sop_uid
            && it["rois"][0]["roi_name"] == "PTV_LUNG"
            && it["rois"][0]["roi_interpreted_type"] == "PTV"
            && it["rois"][0]["display_color_rgb"] == serde_json::json!([255, 64, 64])
            && it["rois"][0]["point_count"] == 4
            && it["rois"][1]["roi_name"] == "SPINAL_CORD"
    }));

    // 3. Verify Prometheus counter incremented
    let metrics_text = client
        .get(format!("http://{addr}/metrics"))
        .header("Authorization", "Bearer rt-token")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_text.contains("tomo_rtstructs_created_total 1"));

    // 4. Re-ingest raw Part-10 RTSTRUCT bytes via STOW-RS and verify it also parses & lists
    let parent = store
        .get_series_summary(CT_STUDY_UID, CT_SERIES_UID)
        .await
        .unwrap()
        .unwrap();
    let frames = store
        .get_series_frame_descriptors(CT_STUDY_UID, CT_SERIES_UID)
        .await
        .unwrap();
    let raw_rt = tomo::rtstruct::build_rtstruct_part10(
        &parent,
        &frames,
        None,
        &tomo::rtstruct::CreateRtStructRequest {
            label: "STOW_RT".to_string(),
            rois: vec![tomo::rtstruct::CreateRtRoiInput {
                roi_number: Some(1),
                roi_name: "HEART".to_string(),
                roi_description: None,
                roi_interpreted_type: Some("ORGAN".to_string()),
                display_color_rgb: Some([0, 200, 100]),
                contours: vec![tomo::rtstruct::CreateRtContourInput {
                    referenced_sop_instance_uid: Some(frames[0].sop_instance_uid.clone()),
                    geometric_type: Some("CLOSED_PLANAR".to_string()),
                    points: vec![[0.0, 0.0, 0.0], [5.0, 0.0, 0.0], [0.0, 5.0, 0.0]],
                }],
            }],
            ..Default::default()
        },
    )
    .unwrap();

    let boundary = "rtstruct-stow-boundary";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(&raw_rt.dcm_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let stow_resp = client
        .post(format!("http://{addr}/dicomweb/studies"))
        .header("Authorization", "Bearer rt-token")
        .header(
            "Content-Type",
            format!("multipart/related; type=\"application/dicom\"; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .unwrap();
    assert!(stow_resp.status().is_success());

    let list_after: serde_json::Value = client
        .get(&rt_url)
        .header("Authorization", "Bearer rt-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items_after = list_after["rtstructs"].as_array().unwrap();
    assert!(items_after.iter().any(|it| {
        it["rt_sop_instance_uid"] == raw_rt.sop_instance_uid
            && it["structure_set_label"] == "STOW_RT"
            && it["rois"][0]["roi_name"] == "HEART"
    }));

    server.abort();
}

#[tokio::test]
async fn test_encapsulated_pdf_upload_stream_wado_part10_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path().to_path_buf()));
    seed_phantoms_into_store(&store).await.unwrap();

    let cfg = ServerConfig {
        api_token: Some("pdf-token".to_string()),
        ..Default::default()
    };
    let app = build_router_with_config(store.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();
    let sample_pdf = b"%PDF-1.4\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n"; // 45 bytes (odd)

    // 1. Upload raw PDF via REST API
    let upload_resp = client
        .post(format!(
            "http://{addr}/api/studies/{CT_STUDY_UID}/series/{CT_SERIES_UID}/documents/pdf?title=Oncology+Summary"
        ))
        .header("Authorization", "Bearer pdf-token")
        .header("Content-Type", "application/pdf")
        .body(sample_pdf.to_vec())
        .send()
        .await
        .unwrap();
    let status = upload_resp.status();
    let upload_body = upload_resp.text().await.unwrap();
    assert_eq!(
        status,
        reqwest::StatusCode::CREATED,
        "upload_body: {upload_body}"
    );
    let uploaded: serde_json::Value = serde_json::from_str(&upload_body).unwrap();
    let doc_series = uploaded["series_instance_uid"].as_str().unwrap();
    let doc_sop = uploaded["sop_instance_uid"].as_str().unwrap();
    assert_eq!(uploaded["summary"]["document_title"], "Oncology Summary");
    assert_eq!(uploaded["summary"]["mime_type"], "application/pdf");
    assert_eq!(uploaded["summary"]["byte_length"], sample_pdf.len());

    // 2. List study documents
    let list_json: serde_json::Value = client
        .get(format!("http://{addr}/api/studies/{CT_STUDY_UID}/documents"))
        .header("Authorization", "Bearer pdf-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_json["documents"].as_array().unwrap().len(), 1);
    assert_eq!(
        list_json["documents"][0]["document_title"],
        "Oncology Summary"
    );

    // 3. Stream raw PDF bytes back with exact headers
    let pdf_resp = client
        .get(format!(
            "http://{addr}/api/studies/{CT_STUDY_UID}/series/{doc_series}/instances/{doc_sop}/pdf"
        ))
        .header("Authorization", "Bearer pdf-token")
        .send()
        .await
        .unwrap();
    assert_eq!(pdf_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        pdf_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/pdf")
    );
    assert_eq!(
        pdf_resp
            .headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok()),
        Some("inline; filename=\"Oncology_Summary.pdf\"")
    );
    let streamed_bytes = pdf_resp.bytes().await.unwrap();
    assert_eq!(streamed_bytes.as_ref(), sample_pdf);

    // 4. Verify Prometheus counter incremented
    let metrics_text = client
        .get(format!("http://{addr}/metrics"))
        .header("Authorization", "Bearer pdf-token")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_text.contains("tomo_documents_created_total 1"));

    // 5. Verify WADO-RS Part-10 reconstruction round-trips exact PDF bytes in (0042,0011)
    let wado_resp = client
        .get(format!(
            "http://{addr}/dicomweb/studies/{CT_STUDY_UID}/series/{doc_series}/instances/{doc_sop}"
        ))
        .header("Authorization", "Bearer pdf-token")
        .header("Accept", "multipart/related; type=\"application/dicom\"")
        .send()
        .await
        .unwrap();
    assert_eq!(wado_resp.status(), reqwest::StatusCode::OK);
    let content_type = wado_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    let boundary = content_type
        .split("boundary=")
        .nth(1)
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .trim()
        .trim_matches('"')
        .to_string();
    let wado_bytes = wado_resp.bytes().await.unwrap();
    let dicm_pos = wado_bytes
        .windows(4)
        .position(|w| w == b"DICM")
        .expect("DICM preamble in WADO-RS response");
    let part10_start = dicm_pos.checked_sub(128).expect("128-byte preamble");
    let end_marker = format!("\r\n--{boundary}");
    let part10_end = wado_bytes[part10_start..]
        .windows(end_marker.len())
        .position(|w| w == end_marker.as_bytes())
        .map(|off| part10_start + off)
        .unwrap_or(wado_bytes.len());
    let obj = dicom_object::from_reader(std::io::Cursor::new(&wado_bytes[part10_start..part10_end]))
        .expect("parse reconstructed Encapsulated PDF Part-10");
    assert_eq!(
        obj.meta().media_storage_sop_class_uid().trim(),
        tomo::encapsulated_pdf::ENCAPSULATED_PDF_SOP_CLASS_UID
    );
    assert!(obj
        .element_opt(dicom_dictionary_std::tags::PIXEL_DATA)
        .unwrap()
        .is_none());
    let roundtrip_pdf =
        tomo::encapsulated_pdf::extract_encapsulated_pdf_bytes(&obj).expect("extract PDF");
    assert_eq!(roundtrip_pdf.as_slice(), sample_pdf);

    server.abort();
}

#[tokio::test]
async fn test_wsi_pyramid_ingest_metadata_and_single_tile_rendering() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path().to_path_buf()));
    let study_uid = "1.2.826.0.1.3680043.77.1";
    let series_uid = "1.2.826.0.1.3680043.77.1.1";

    let wsi_files = tomo::wsi::build_synthetic_wsi_pyramid_part10(
        study_uid,
        series_uid,
        64,
        &[(2, 2), (1, 1)],
    )
    .unwrap();
    let raw_bytes: Vec<bytes::Bytes> = wsi_files.into_iter().map(bytes::Bytes::from).collect();
    let parsed = tomo::dicom_ingest::parse_dicom_instances(&raw_bytes).unwrap();
    assert_eq!(parsed.len(), 1);
    assert!(!parsed[0].series.is_volumetric);
    store.ingest(&parsed).await.unwrap();

    let cfg = ServerConfig {
        api_token: Some("wsi-token".to_string()),
        ..Default::default()
    };
    let app = build_router_with_config(store.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // 1. Fetch pyramid descriptor
    let pyr_resp = client
        .get(format!(
            "http://{addr}/api/studies/{study_uid}/series/{series_uid}/wsi/pyramid"
        ))
        .header("Authorization", "Bearer wsi-token")
        .send()
        .await
        .unwrap();
    assert_eq!(pyr_resp.status(), reqwest::StatusCode::OK);
    let pyr: serde_json::Value = pyr_resp.json().await.unwrap();
    assert_eq!(pyr["base_width"], 128);
    assert_eq!(pyr["base_height"], 128);
    assert_eq!(pyr["levels"].as_array().unwrap().len(), 2);
    assert_eq!(pyr["levels"][0]["downsample"], 1.0);
    assert_eq!(pyr["levels"][1]["downsample"], 2.0);

    // 2. Render single high-res tile as PNG
    let png_resp = client
        .get(format!(
            "http://{addr}/api/studies/{study_uid}/series/{series_uid}/wsi/tiles/0/1/1?format=png"
        ))
        .header("Authorization", "Bearer wsi-token")
        .send()
        .await
        .unwrap();
    assert_eq!(png_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        png_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    let png_bytes = png_resp.bytes().await.unwrap();
    assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");

    // 3. Render overview tile as JPEG
    let jpg_resp = client
        .get(format!(
            "http://{addr}/api/studies/{study_uid}/series/{series_uid}/wsi/tiles/1/0/0?format=jpeg"
        ))
        .header("Authorization", "Bearer wsi-token")
        .send()
        .await
        .unwrap();
    assert_eq!(jpg_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        jpg_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );
    let jpg_bytes = jpg_resp.bytes().await.unwrap();
    assert_eq!(&jpg_bytes[..2], b"\xFF\xD8");

    // 4. Out-of-bounds tile returns 404
    let oob = client
        .get(format!(
            "http://{addr}/api/studies/{study_uid}/series/{series_uid}/wsi/tiles/0/5/5"
        ))
        .header("Authorization", "Bearer wsi-token")
        .send()
        .await
        .unwrap();
    assert_eq!(oob.status(), reqwest::StatusCode::NOT_FOUND);

    // 5. Prometheus counter tracks served tiles
    let metrics_text = client
        .get(format!("http://{addr}/metrics"))
        .header("Authorization", "Bearer wsi-token")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_text.contains("tomo_wsi_tiles_served_total 2"));

    server.abort();
}

#[tokio::test]
async fn test_dicomweb_and_wsi_etag_conditional_304_and_version_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path().to_path_buf()));
    let study_uid = "1.2.826.0.1.3680043.88.1";
    let series_uid = "1.2.826.0.1.3680043.88.1.1";

    let wsi_files = tomo::wsi::build_synthetic_wsi_pyramid_part10(
        study_uid,
        series_uid,
        64,
        &[(2, 2), (1, 1)],
    )
    .unwrap();
    let raw_bytes: Vec<bytes::Bytes> = wsi_files.into_iter().map(bytes::Bytes::from).collect();
    let parsed = tomo::dicom_ingest::parse_dicom_instances(&raw_bytes).unwrap();
    let sop_uid = parsed[0].frames[0].sop_instance_uid.clone();
    store.ingest(&parsed).await.unwrap();

    let cfg = ServerConfig {
        api_token: Some("etag-token".to_string()),
        ..Default::default()
    };
    let app = build_router_with_config(store.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();

    // 1. WADO-RS series metadata: 200 -> 304 (exact & weak)
    let meta_url = format!("http://{addr}/dicomweb/studies/{study_uid}/series/{series_uid}/metadata");
    let meta_res = client
        .get(&meta_url)
        .header("Authorization", "Bearer etag-token")
        .send()
        .await
        .unwrap();
    assert_eq!(meta_res.status(), reqwest::StatusCode::OK);
    assert_eq!(
        meta_res.headers().get("cache-control").and_then(|v| v.to_str().ok()),
        Some("private, no-cache")
    );
    let meta_etag = meta_res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("metadata ETag header")
        .to_string();
    assert!(meta_etag.starts_with('"') && meta_etag.ends_with('"'));

    let meta_304 = client
        .get(&meta_url)
        .header("Authorization", "Bearer etag-token")
        .header("If-None-Match", &meta_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(meta_304.status(), reqwest::StatusCode::NOT_MODIFIED);
    assert!(meta_304.bytes().await.unwrap().is_empty());

    let meta_weak_304 = client
        .get(&meta_url)
        .header("Authorization", "Bearer etag-token")
        .header("If-None-Match", format!("W/{meta_etag}"))
        .send()
        .await
        .unwrap();
    assert_eq!(meta_weak_304.status(), reqwest::StatusCode::NOT_MODIFIED);

    // 2. WADO-RS frames: 200 -> 304 (short-circuits before Blob V2 streaming)
    let frames_url = format!(
        "http://{addr}/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/frames/1"
    );
    let frames_res = client
        .get(&frames_url)
        .header("Authorization", "Bearer etag-token")
        .send()
        .await
        .unwrap();
    assert_eq!(frames_res.status(), reqwest::StatusCode::OK);
    assert_eq!(
        frames_res.headers().get("cache-control").and_then(|v| v.to_str().ok()),
        Some("private, max-age=300")
    );
    let frames_etag = frames_res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("frames ETag header")
        .to_string();
    let frames_304 = client
        .get(&frames_url)
        .header("Authorization", "Bearer etag-token")
        .header("If-None-Match", &frames_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(frames_304.status(), reqwest::StatusCode::NOT_MODIFIED);
    assert!(frames_304.bytes().await.unwrap().is_empty());

    // 3. WADO-RS rendered: PHI-safe private Cache-Control, Accept-varying ETag
    let rendered_url = format!(
        "http://{addr}/dicomweb/studies/{study_uid}/series/{series_uid}/rendered"
    );
    let png_res = client
        .get(&rendered_url)
        .header("Authorization", "Bearer etag-token")
        .header("Accept", "image/png")
        .send()
        .await
        .unwrap();
    assert_eq!(png_res.status(), reqwest::StatusCode::OK);
    assert_eq!(
        png_res.headers().get("cache-control").and_then(|v| v.to_str().ok()),
        Some("private, max-age=300")
    );
    let png_etag = png_res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("rendered PNG ETag")
        .to_string();
    let jpg_res = client
        .get(&rendered_url)
        .header("Authorization", "Bearer etag-token")
        .header("Accept", "image/jpeg")
        .send()
        .await
        .unwrap();
    assert_eq!(jpg_res.status(), reqwest::StatusCode::OK);
    let jpg_etag = jpg_res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("rendered JPEG ETag")
        .to_string();
    assert_ne!(png_etag, jpg_etag);
    let rendered_304 = client
        .get(&rendered_url)
        .header("Authorization", "Bearer etag-token")
        .header("Accept", "image/png")
        .header("If-None-Match", &png_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(rendered_304.status(), reqwest::StatusCode::NOT_MODIFIED);

    // 4. WSI tile: 304 short-circuits BEFORE Blob V2 read & metric increment
    let tile_url = format!(
        "http://{addr}/api/studies/{study_uid}/series/{series_uid}/wsi/tiles/0/0/0?format=png"
    );
    let tile_res = client
        .get(&tile_url)
        .header("Authorization", "Bearer etag-token")
        .send()
        .await
        .unwrap();
    assert_eq!(tile_res.status(), reqwest::StatusCode::OK);
    let tile_etag = tile_res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("WSI tile ETag")
        .to_string();
    let tile_304 = client
        .get(&tile_url)
        .header("Authorization", "Bearer etag-token")
        .header("If-None-Match", &tile_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(tile_304.status(), reqwest::StatusCode::NOT_MODIFIED);

    let metrics_before = client
        .get(format!("http://{addr}/metrics"))
        .header("Authorization", "Bearer etag-token")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_before.contains("tomo_wsi_tiles_served_total 1"));
    assert!(metrics_before.contains("tomo_http_not_modified_total 5"));

    // 5. Missing resource with If-None-Match: * still returns 404 (never 304)
    let missing_res = client
        .get(format!("http://{addr}/dicomweb/studies/1.2.3.404/series/1.2.3.404.1/metadata"))
        .header("Authorization", "Bearer etag-token")
        .header("If-None-Match", "*")
        .send()
        .await
        .unwrap();
    assert_eq!(missing_res.status(), reqwest::StatusCode::NOT_FOUND);

    // 6. New ingest bumps Lance dataset version, invalidating prior ETag
    let wsi_files_2 = tomo::wsi::build_synthetic_wsi_pyramid_part10(
        "1.2.826.0.1.3680043.88.2",
        "1.2.826.0.1.3680043.88.2.1",
        64,
        &[(1, 1)],
    )
    .unwrap();
    let raw_bytes_2: Vec<bytes::Bytes> = wsi_files_2.into_iter().map(bytes::Bytes::from).collect();
    let parsed_2 = tomo::dicom_ingest::parse_dicom_instances(&raw_bytes_2).unwrap();
    store.ingest(&parsed_2).await.unwrap();

    let meta_after = client
        .get(&meta_url)
        .header("Authorization", "Bearer etag-token")
        .header("If-None-Match", &meta_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(meta_after.status(), reqwest::StatusCode::OK);
    let meta_etag_2 = meta_after
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    assert_ne!(meta_etag, meta_etag_2);

    server.abort();
}

#[tokio::test]
async fn test_kos_ingest_create_list_download_and_metrics() {
    use std::io::Cursor;

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path().to_path_buf()));

    let phantom_dir = dir.path().join("raw_phantoms");
    let phantom_paths = generate_phantom_dicom_files(&phantom_dir).unwrap();
    let raw_bytes: Vec<bytes::Bytes> = phantom_paths
        .into_iter()
        .map(|p| bytes::Bytes::from(std::fs::read(p).unwrap()))
        .collect();
    let parsed = tomo::dicom_ingest::parse_dicom_instances(&raw_bytes).unwrap();
    let ct_series = parsed
        .iter()
        .find(|s| s.series.modality == "CT")
        .expect("phantom CT series");
    let study_uid = ct_series.series.study_instance_uid.clone();
    let series_uid = ct_series.series.series_instance_uid.clone();
    let sop_uid = ct_series.frames[0].sop_instance_uid.clone();
    store.ingest(&parsed).await.unwrap();

    let cfg = ServerConfig {
        read_tokens: vec!["kos-read".to_string()],
        annotate_tokens: vec!["kos-annotate".to_string()],
        admin_tokens: vec!["kos-admin".to_string()],
        ..Default::default()
    };
    let app = build_router_with_config(store.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();

    let kos_url = format!("http://{addr}/api/studies/{study_uid}/key-objects");

    // 1. Read token cannot create KOS (403)
    let forbidden = client
        .post(&kos_url)
        .header("Authorization", "Bearer kos-read")
        .json(&serde_json::json!({
            "title_code": "113004",
            "references": [{
                "series_instance_uid": series_uid,
                "sop_instance_uid": sop_uid,
                "frame_numbers": [1]
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), reqwest::StatusCode::FORBIDDEN);

    // 2. Empty references rejected (400)
    let bad_req = client
        .post(&kos_url)
        .header("Authorization", "Bearer kos-annotate")
        .json(&serde_json::json!({
            "title_code": "113004",
            "references": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_req.status(), reqwest::StatusCode::BAD_REQUEST);

    // 3. Annotate token creates KOS (201)
    let created_res = client
        .post(&kos_url)
        .header("Authorization", "Bearer kos-annotate")
        .json(&serde_json::json!({
            "title_code": "113004",
            "description": "Teaching case RUL nodule",
            "references": [{
                "series_instance_uid": series_uid,
                "sop_instance_uid": sop_uid,
                "frame_numbers": [1]
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created_res.status(), reqwest::StatusCode::CREATED);
    let created_json: serde_json::Value = created_res.json().await.unwrap();
    let kos_series_uid = created_json["kos_series_instance_uid"]
        .as_str()
        .unwrap()
        .to_string();
    let kos_sop_uid = created_json["kos_sop_instance_uid"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(created_json["summary"]["title"]["code_value"], "113004");
    assert_eq!(
        created_json["summary"]["title"]["code_meaning"],
        "For Teaching"
    );

    // 4. Read token lists created KOS
    let list_json: serde_json::Value = client
        .get(&kos_url)
        .header("Authorization", "Bearer kos-read")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items = list_json["key_objects"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["kos_sop_instance_uid"], kos_sop_uid);
    assert_eq!(items[0]["referenced_objects"][0]["sop_instance_uid"], sop_uid);
    assert_eq!(items[0]["referenced_objects"][0]["frame_numbers"], serde_json::json!([1]));

    // 5. Download Part-10 .dcm and verify DICOM headers
    let dcm_url = format!(
        "http://{addr}/api/studies/{study_uid}/key-objects/{kos_series_uid}/{kos_sop_uid}/dicom"
    );
    let dcm_res = client
        .get(&dcm_url)
        .header("Authorization", "Bearer kos-read")
        .send()
        .await
        .unwrap();
    assert_eq!(dcm_res.status(), reqwest::StatusCode::OK);
    assert_eq!(
        dcm_res.headers().get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/dicom")
    );
    let dcm_bytes = dcm_res.bytes().await.unwrap();
    let obj = dicom_object::from_reader(Cursor::new(&dcm_bytes)).unwrap();
    assert_eq!(
        obj.element(dicom_dictionary_std::tags::SOP_CLASS_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches('\0'),
        tomo::kos::KOS_SOP_CLASS_UID
    );
    assert_eq!(
        obj.element(dicom_dictionary_std::tags::MODALITY)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        "KO"
    );
    assert!(obj.element_opt(dicom_core::Tag(0x0040, 0xA375)).unwrap().is_some());

    // 6. Direct ingest of an external IHE XDS-I.b Manifest KOS (113030)
    let parent_summary = store
        .get_study_first_series_summary(&study_uid)
        .await
        .unwrap()
        .unwrap();
    let manifest_gen = tomo::kos::build_kos_part10(
        &parent_summary,
        &tomo::kos::CreateKosRequest {
            title_code: Some("113030".to_string()),
            description: Some("XDS-I.b manifest".to_string()),
            retrieve_ae_title: Some("TOMO_PACS".to_string()),
            ..Default::default()
        },
        &[tomo::kos::KosReferencedObject {
            study_instance_uid: study_uid.clone(),
            series_instance_uid: series_uid.clone(),
            sop_instance_uid: sop_uid.clone(),
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
            frame_numbers: Vec::new(),
        }],
    )
    .unwrap();
    let manifest_parsed =
        tomo::dicom_ingest::parse_dicom_instances(&[bytes::Bytes::from(manifest_gen.dcm_bytes)])
            .unwrap();
    store.ingest(&manifest_parsed).await.unwrap();
    store.invalidate_cache().await;

    let list_after: serde_json::Value = client
        .get(&kos_url)
        .header("Authorization", "Bearer kos-read")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items_after = list_after["key_objects"].as_array().unwrap();
    assert_eq!(items_after.len(), 2);
    assert!(items_after.iter().any(|k| {
        k["title"]["code_value"] == "113030" && k["retrieve_ae_title"] == "TOMO_PACS"
    }));

    // 7. Prometheus counter reflects API-created KOS
    let metrics_text = client
        .get(format!("http://{addr}/metrics"))
        .header("Authorization", "Bearer kos-admin")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_text.contains("tomo_kos_created_total 1"));

    server.abort();
}

#[tokio::test]
async fn test_fhir_document_reference_pdf_kos_and_diagnostic_report_filtering() {
    use std::io::Cursor;

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path().to_path_buf()));

    let phantom_dir = dir.path().join("raw_phantoms");
    let phantom_paths = generate_phantom_dicom_files(&phantom_dir).unwrap();
    let raw_bytes: Vec<bytes::Bytes> = phantom_paths
        .into_iter()
        .map(|p| bytes::Bytes::from(std::fs::read(p).unwrap()))
        .collect();
    let parsed = tomo::dicom_ingest::parse_dicom_instances(&raw_bytes).unwrap();
    let ct_series = parsed
        .iter()
        .find(|s| s.series.modality == "CT")
        .expect("phantom CT series");
    let study_uid = ct_series.series.study_instance_uid.clone();
    let series_uid = ct_series.series.series_instance_uid.clone();
    let sop_uid = ct_series.frames[0].sop_instance_uid.clone();
    store.ingest(&parsed).await.unwrap();

    let cfg = ServerConfig {
        api_token: Some("fhir-doc-token".to_string()),
        ..Default::default()
    };
    let app = build_router_with_config(store.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let auth = "Bearer fhir-doc-token";

    // Create 1 RTSTRUCT, 1 Encapsulated PDF (DOC), and 1 KOS Manifest (KO) on the CT study
    let rt_res = client
        .post(format!(
            "http://{addr}/api/studies/{study_uid}/series/{series_uid}/rtstructs"
        ))
        .header("Authorization", auth)
        .json(&serde_json::json!({
            "label": "CHEST_PLAN",
            "rois": [{
                "roi_name": "PTV",
                "roi_interpreted_type": "PTV",
                "contours": [{
                    "referenced_sop_instance_uid": sop_uid,
                    "geometric_type": "CLOSED_PLANAR",
                    "points": [[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [5.0, 10.0, 0.0]]
                }]
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rt_res.status(), reqwest::StatusCode::CREATED);

    let pdf_res = client
        .post(format!(
            "http://{addr}/api/studies/{study_uid}/series/{series_uid}/documents/pdf?title=Pathology+Report"
        ))
        .header("Authorization", auth)
        .header("Content-Type", "application/pdf")
        .body("%PDF-1.4\n%%EOF\n")
        .send()
        .await
        .unwrap();
    assert_eq!(pdf_res.status(), reqwest::StatusCode::CREATED);
    let pdf_json: serde_json::Value = pdf_res.json().await.unwrap();
    let pdf_sop_uid = pdf_json["sop_instance_uid"].as_str().unwrap().to_string();

    let kos_res = client
        .post(format!("http://{addr}/api/studies/{study_uid}/key-objects"))
        .header("Authorization", auth)
        .json(&serde_json::json!({
            "title_code": "113030",
            "description": "XDS-I.b Manifest",
            "retrieve_ae_title": "TOMO_PACS",
            "references": [{
                "series_instance_uid": series_uid,
                "sop_instance_uid": sop_uid,
                "frame_numbers": [1]
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(kos_res.status(), reqwest::StatusCode::CREATED);
    let kos_json: serde_json::Value = kos_res.json().await.unwrap();
    let kos_sop_uid = kos_json["kos_sop_instance_uid"]
        .as_str()
        .unwrap()
        .to_string();

    // 1. CapabilityStatement advertises DocumentReference
    let meta: serde_json::Value = client
        .get(format!("http://{addr}/fhir/metadata"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(meta["rest"][0]["resource"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["type"] == "DocumentReference"));

    // 2. DiagnosticReport excludes RTSTRUCT, DOC, and KO (only SR series remains)
    let dr_bundle: serde_json::Value = client
        .get(format!("http://{addr}/fhir/DiagnosticReport"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dr_bundle["total"], 1);

    // 3. DocumentReference search returns both PDF and KOS
    let all_docs: serde_json::Value = client
        .get(format!("http://{addr}/fhir/DocumentReference"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all_docs["total"], 2);

    // 4. Filter by category=KO&type=113030
    let ko_docs: serde_json::Value = client
        .get(format!(
            "http://{addr}/fhir/DocumentReference?category=KO&type=113030"
        ))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ko_docs["total"], 1);
    assert_eq!(
        ko_docs["entry"][0]["resource"]["content"][0]["format"]["code"],
        "urn:ihe:rad:KOS:2006"
    );

    // 5. Filter by related=ImagingStudy/{study}
    let related_docs: serde_json::Value = client
        .get(format!(
            "http://{addr}/fhir/DocumentReference?related=ImagingStudy/{study_uid}"
        ))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(related_docs["total"], 2);

    // 6. Read PDF DocumentReference and fetch its attachment URL
    let pdf_doc_res = client
        .get(format!("http://{addr}/fhir/DocumentReference/{pdf_sop_uid}"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(pdf_doc_res.status(), reqwest::StatusCode::OK);
    let pdf_doc: serde_json::Value = pdf_doc_res.json().await.unwrap();
    let pdf_att_url = pdf_doc["content"][0]["attachment"]["url"].as_str().unwrap();
    let pdf_fetch_url = if pdf_att_url.starts_with("http") {
        pdf_att_url.to_string()
    } else {
        format!("http://{addr}{pdf_att_url}")
    };
    let pdf_bytes = client
        .get(&pdf_fetch_url)
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(pdf_bytes.starts_with(b"%PDF-"));

    // 7. Read KOS DocumentReference and fetch its Part-10 attachment URL
    let kos_doc_res = client
        .get(format!("http://{addr}/fhir/DocumentReference/{kos_sop_uid}"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(kos_doc_res.status(), reqwest::StatusCode::OK);
    let kos_doc: serde_json::Value = kos_doc_res.json().await.unwrap();
    let kos_att_url = kos_doc["content"][0]["attachment"]["url"].as_str().unwrap();
    let kos_fetch_url = if kos_att_url.starts_with("http") {
        kos_att_url.to_string()
    } else {
        format!("http://{addr}{kos_att_url}")
    };
    let kos_bytes = client
        .get(&kos_fetch_url)
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let obj = dicom_object::from_reader(Cursor::new(&kos_bytes)).unwrap();
    assert_eq!(
        obj.element(dicom_dictionary_std::tags::SOP_CLASS_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches('\0'),
        tomo::kos::KOS_SOP_CLASS_UID
    );

    // 8. Nonexistent DocumentReference returns 404 OperationOutcome
    let missing_res = client
        .get(format!("http://{addr}/fhir/DocumentReference/nonexistent"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_res.status(), reqwest::StatusCode::NOT_FOUND);
    let missing_json: serde_json::Value = missing_res.json().await.unwrap();
    assert_eq!(missing_json["resourceType"], "OperationOutcome");

    server.abort();
}
