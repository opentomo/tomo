use super::common::*;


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
async fn test_stow_rs_study_scoped_referenced_and_failed_sop_sequences() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path()));
    let phantom_dir = dir.path().join("raw_phantoms");
    let phantom_paths = generate_phantom_dicom_files(&phantom_dir).unwrap();

    let mut ct_slice: Option<Vec<u8>> = None;
    let mut ct_sr: Option<Vec<u8>> = None;
    let mut mr_slice: Option<Vec<u8>> = None;
    for path in phantom_paths {
        let bytes = std::fs::read(&path).unwrap();
        let obj = from_reader(std::io::Cursor::new(&bytes)).unwrap();
        let modality = obj
            .element(tags::MODALITY)
            .unwrap()
            .to_str()
            .unwrap()
            .trim()
            .to_string();
        let study = obj
            .element(tags::STUDY_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches('\0')
            .to_string();
        if study == CT_STUDY_UID && modality == "CT" && ct_slice.is_none() {
            ct_slice = Some(bytes);
        } else if study == CT_STUDY_UID && modality == "SR" && ct_sr.is_none() {
            ct_sr = Some(bytes);
        } else if study == MR_STUDY_UID && modality == "MR" && mr_slice.is_none() {
            mr_slice = Some(bytes);
        }
    }
    let ct_slice = ct_slice.expect("phantom CT slice");
    let ct_sr = ct_sr.expect("phantom CT SR");
    let mr_slice = mr_slice.expect("phantom MR slice");

    let build_multipart = |parts: &[&[u8]], boundary: &str| -> Vec<u8> {
        let mut body = Vec::new();
        for p in parts {
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").as_bytes(),
            );
            body.extend_from_slice(p);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        body
    };

    let cfg = ServerConfig {
        read_tokens: vec!["stow-read".to_string()],
        annotate_tokens: vec!["stow-annotate".to_string()],
        ..Default::default()
    };
    let app = build_router_with_config(store.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let ct_stow_url = format!("http://{addr}/dicomweb/studies/{CT_STUDY_UID}");
    let boundary = "stow-ps318";
    let ct_header = format!("multipart/related; type=\"application/dicom\"; boundary=\"{boundary}\"");

    // 1. Read token cannot POST study-scoped STOW-RS (403)
    let forbidden = client
        .post(&ct_stow_url)
        .header("Authorization", "Bearer stow-read")
        .header("Content-Type", &ct_header)
        .body(build_multipart(&[&ct_slice], boundary))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), reqwest::StatusCode::FORBIDDEN);

    // 2. Matching CT pixel slice + non-pixel SR -> 200 OK with 00081199 (2 items), no 00081198
    let ok_res = client
        .post(&ct_stow_url)
        .header("Authorization", "Bearer stow-annotate")
        .header("Content-Type", &ct_header)
        .body(build_multipart(&[&ct_slice, &ct_sr], boundary))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_res.status(), reqwest::StatusCode::OK);
    assert_eq!(
        ok_res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/dicom+json")
    );
    let ok_json: serde_json::Value = ok_res.json().await.unwrap();
    let ok_refs = ok_json["00081199"]["Value"].as_array().unwrap();
    assert_eq!(ok_refs.len(), 2);
    for item in ok_refs {
        assert!(item["00081150"]["Value"][0].as_str().is_some());
        assert!(item["00081155"]["Value"][0].as_str().is_some());
        assert!(item["00081190"]["Value"][0]
            .as_str()
            .unwrap()
            .starts_with(&format!("/dicomweb/studies/{CT_STUDY_UID}/series/")));
    }
    assert!(ok_json.get("00081198").is_none());

    // 3. Partial success (CT slice + mismatched MR slice) -> 202 Accepted, MR NOT stored
    let partial_res = client
        .post(&ct_stow_url)
        .header("Authorization", "Bearer stow-annotate")
        .header("Content-Type", &ct_header)
        .body(build_multipart(&[&ct_slice, &mr_slice], boundary))
        .send()
        .await
        .unwrap();
    assert_eq!(partial_res.status(), reqwest::StatusCode::ACCEPTED);
    let partial_json: serde_json::Value = partial_res.json().await.unwrap();
    assert_eq!(partial_json["00081199"]["Value"].as_array().unwrap().len(), 1);
    let partial_fails = partial_json["00081198"]["Value"].as_array().unwrap();
    assert_eq!(partial_fails.len(), 1);
    assert_eq!(partial_fails[0]["00081197"]["Value"][0], 0x0110);
    assert!(partial_fails[0]["00081155"]["Value"][0].as_str().is_some());

    let mr_meta = client
        .get(format!("http://{addr}/dicomweb/studies/{MR_STUDY_UID}/metadata"))
        .header("Authorization", "Bearer stow-read")
        .send()
        .await
        .unwrap();
    assert_eq!(mr_meta.status(), reqwest::StatusCode::NOT_FOUND);

    // 4. All instances rejected by study-UID mismatch -> 409 Conflict
    let conflict_res = client
        .post(&ct_stow_url)
        .header("Authorization", "Bearer stow-annotate")
        .header("Content-Type", &ct_header)
        .body(build_multipart(&[&mr_slice], boundary))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_res.status(), reqwest::StatusCode::CONFLICT);
    let conflict_json: serde_json::Value = conflict_res.json().await.unwrap();
    assert!(conflict_json.get("00081199").is_none());
    assert_eq!(conflict_json["00081198"]["Value"][0]["00081197"]["Value"][0], 0x0110);
    assert_eq!(conflict_json["series_ingested"], 0);

    // 5. Unscoped STOW-RS with 1 valid MR slice + 1 corrupt part -> 202 Accepted (0xC000)
    let mixed_res = client
        .post(format!("http://{addr}/dicomweb/studies"))
        .header("Authorization", "Bearer stow-annotate")
        .header("Content-Type", &ct_header)
        .body(build_multipart(&[&mr_slice, b"corrupt-non-dicom"], boundary))
        .send()
        .await
        .unwrap();
    assert_eq!(mixed_res.status(), reqwest::StatusCode::ACCEPTED);
    let mixed_json: serde_json::Value = mixed_res.json().await.unwrap();
    assert_eq!(mixed_json["00081199"]["Value"].as_array().unwrap().len(), 1);
    assert_eq!(mixed_json["00081198"]["Value"][0]["00081197"]["Value"][0], 0xC000);

    server.abort();
}

#[tokio::test]
async fn test_wado_rs_study_rendered_frame_thumbnail_pdf_bulkdata_range_and_part10_etag() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path().to_path_buf()));

    let study_uid = "1.2.826.0.1.3680043.99.10";
    let wsi_series_uid = "1.2.826.0.1.3680043.99.10.1";
    let wsi_files = tomo::wsi::build_synthetic_wsi_pyramid_part10(
        study_uid,
        wsi_series_uid,
        64,
        &[(2, 2), (1, 1)],
    )
    .unwrap();
    let raw_bytes: Vec<bytes::Bytes> = wsi_files.into_iter().map(bytes::Bytes::from).collect();
    let parsed = tomo::dicom_ingest::parse_dicom_instances(&raw_bytes).unwrap();
    let wsi_sop_uid = parsed[0].frames[0].sop_instance_uid.clone();
    store.ingest(&parsed).await.unwrap();

    let cfg = ServerConfig {
        api_token: Some("wado-ext-tok".to_string()),
        ..Default::default()
    };
    let app = build_router_with_config(store.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let auth = "Bearer wado-ext-tok";

    // Upload Encapsulated PDF to the study
    let pdf_payload = b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\ntrailer\n<<>>\n%%EOF\n";
    let pdf_upload = client
        .post(format!(
            "http://{addr}/api/studies/{study_uid}/series/{wsi_series_uid}/documents/pdf?title=WADO+PDF"
        ))
        .header("Authorization", auth)
        .header("Content-Type", "application/pdf")
        .body(pdf_payload.as_slice())
        .send()
        .await
        .unwrap();
    assert_eq!(pdf_upload.status(), reqwest::StatusCode::CREATED);
    let pdf_json: serde_json::Value = pdf_upload.json().await.unwrap();
    let pdf_series_uid = pdf_json["series_instance_uid"].as_str().unwrap().to_string();
    let pdf_sop_uid = pdf_json["sop_instance_uid"].as_str().unwrap().to_string();

    // 1. WADO-RS Study Rendered: 200 -> 304
    let study_rendered_url = format!("http://{addr}/dicomweb/studies/{study_uid}/rendered");
    let sr_res = client
        .get(&study_rendered_url)
        .header("Authorization", auth)
        .header("Accept", "image/png")
        .send()
        .await
        .unwrap();
    assert_eq!(sr_res.status(), reqwest::StatusCode::OK);
    assert_eq!(
        sr_res.headers().get("content-type").and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    let sr_etag = sr_res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("study rendered ETag")
        .to_string();
    let sr_body = sr_res.bytes().await.unwrap();
    assert!(sr_body.starts_with(b"\x89PNG"));

    let sr_304 = client
        .get(&study_rendered_url)
        .header("Authorization", auth)
        .header("Accept", "image/png")
        .header("If-None-Match", &sr_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(sr_304.status(), reqwest::StatusCode::NOT_MODIFIED);

    // 2. WADO-RS Frame Thumbnail: single PNG (200 -> 304) and multi-frame JPEG multipart
    let single_thumb_url = format!(
        "http://{addr}/dicomweb/studies/{study_uid}/series/{wsi_series_uid}/instances/{wsi_sop_uid}/frames/1/thumbnail"
    );
    let st_res = client
        .get(&single_thumb_url)
        .header("Authorization", auth)
        .header("Accept", "image/png")
        .send()
        .await
        .unwrap();
    assert_eq!(st_res.status(), reqwest::StatusCode::OK);
    let st_etag = st_res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("frame thumb ETag")
        .to_string();
    assert!(st_res.bytes().await.unwrap().starts_with(b"\x89PNG"));

    let st_304 = client
        .get(&single_thumb_url)
        .header("Authorization", auth)
        .header("Accept", "image/png")
        .header("If-None-Match", &st_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(st_304.status(), reqwest::StatusCode::NOT_MODIFIED);

    let multi_thumb_url = format!(
        "http://{addr}/dicomweb/studies/{study_uid}/series/{wsi_series_uid}/instances/{wsi_sop_uid}/frames/1,2/thumbnail"
    );
    let mt_res = client
        .get(&multi_thumb_url)
        .header("Authorization", auth)
        .header("Accept", "multipart/related; type=\"image/jpeg\"")
        .send()
        .await
        .unwrap();
    assert_eq!(mt_res.status(), reqwest::StatusCode::OK);
    let mt_ct = mt_res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    let mt_boundary = tomo::api::extract_boundary(&mt_ct).expect("multipart boundary");
    let mt_parts = split_multipart_related(&mt_res.bytes().await.unwrap(), &mt_boundary);
    assert_eq!(mt_parts.len(), 2);
    assert!(mt_parts[0].starts_with(&[0xFF, 0xD8, 0xFF]));
    assert!(mt_parts[1].starts_with(&[0xFF, 0xD8, 0xFF]));

    // 3. EncapsulatedDocument (00420011) BulkDataURI in metadata + raw/multipart/Range/304
    let pdf_meta: serde_json::Value = client
        .get(format!(
            "http://{addr}/dicomweb/studies/{study_uid}/series/{pdf_series_uid}/instances/{pdf_sop_uid}/metadata"
        ))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pdf_meta[0]["00420011"]["vr"], "OB");
    let pdf_bulk_uri = pdf_meta[0]["00420011"]["BulkDataURI"]
        .as_str()
        .expect("00420011 BulkDataURI");
    assert!(pdf_bulk_uri.starts_with(&format!("http://{addr}")));
    assert!(pdf_bulk_uri.ends_with("/bulkdata/00420011"));

    let pdf_raw_res = client
        .get(pdf_bulk_uri)
        .header("Authorization", auth)
        .header("Accept", "application/pdf")
        .send()
        .await
        .unwrap();
    assert_eq!(pdf_raw_res.status(), reqwest::StatusCode::OK);
    assert_eq!(
        pdf_raw_res.headers().get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/pdf")
    );
    assert_eq!(
        pdf_raw_res.headers().get("accept-ranges").and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    let pdf_bulk_etag = pdf_raw_res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("PDF bulkdata ETag")
        .to_string();
    let pdf_bulk_bytes = pdf_raw_res.bytes().await.unwrap();
    assert!(pdf_bulk_bytes.starts_with(b"%PDF-"));

    let pdf_bulk_304 = client
        .get(pdf_bulk_uri)
        .header("Authorization", auth)
        .header("Accept", "application/pdf")
        .header("If-None-Match", &pdf_bulk_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(pdf_bulk_304.status(), reqwest::StatusCode::NOT_MODIFIED);

    let pdf_mp_res = client
        .get(pdf_bulk_uri)
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(pdf_mp_res.status(), reqwest::StatusCode::OK);
    let pdf_mp_ct = pdf_mp_res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    assert!(pdf_mp_ct.contains("application/pdf"));
    let pdf_mp_boundary = tomo::api::extract_boundary(&pdf_mp_ct).unwrap();
    let pdf_mp_parts = split_multipart_related(&pdf_mp_res.bytes().await.unwrap(), &pdf_mp_boundary);
    assert_eq!(pdf_mp_parts.len(), 1);
    assert!(pdf_mp_parts[0].starts_with(b"%PDF-"));

    let pdf_range_res = client
        .get(pdf_bulk_uri)
        .header("Authorization", auth)
        .header("Accept", "application/pdf")
        .header("Range", "bytes=0-4")
        .send()
        .await
        .unwrap();
    assert_eq!(pdf_range_res.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        pdf_range_res.headers().get("content-range").and_then(|v| v.to_str().ok()),
        Some(format!("bytes 0-4/{}", pdf_bulk_bytes.len()).as_str())
    );
    assert_eq!(pdf_range_res.bytes().await.unwrap().as_ref(), b"%PDF-");

    let pdf_416 = client
        .get(pdf_bulk_uri)
        .header("Authorization", auth)
        .header("Accept", "application/pdf")
        .header("Range", "bytes=999999-")
        .send()
        .await
        .unwrap();
    assert_eq!(pdf_416.status(), reqwest::StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        pdf_416.headers().get("content-range").and_then(|v| v.to_str().ok()),
        Some(format!("bytes */{}", pdf_bulk_bytes.len()).as_str())
    );

    // 4. Pixel BulkData (7FE00010) ETag/304 & Range 206
    let pix_bulk_url = format!(
        "http://{addr}/dicomweb/studies/{study_uid}/series/{wsi_series_uid}/instances/{wsi_sop_uid}/bulkdata/7FE00010"
    );
    let pix_res = client
        .get(&pix_bulk_url)
        .header("Authorization", auth)
        .header("Accept", "application/octet-stream")
        .send()
        .await
        .unwrap();
    assert_eq!(pix_res.status(), reqwest::StatusCode::OK);
    let pix_etag = pix_res
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("pixel bulkdata ETag")
        .to_string();
    let pix_len = pix_res.bytes().await.unwrap().len();
    assert!(pix_len >= 16);

    let pix_304 = client
        .get(&pix_bulk_url)
        .header("Authorization", auth)
        .header("Accept", "application/octet-stream")
        .header("If-None-Match", &pix_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(pix_304.status(), reqwest::StatusCode::NOT_MODIFIED);

    let pix_range = client
        .get(&pix_bulk_url)
        .header("Authorization", auth)
        .header("Accept", "application/octet-stream")
        .header("Range", "bytes=0-15")
        .send()
        .await
        .unwrap();
    assert_eq!(pix_range.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        pix_range.headers().get("content-range").and_then(|v| v.to_str().ok()),
        Some(format!("bytes 0-15/{pix_len}").as_str())
    );
    assert_eq!(pix_range.bytes().await.unwrap().len(), 16);

    // 5. Part-10 retrieve ETag/304 (study multipart & single instance)
    let study_p10_url = format!("http://{addr}/dicomweb/studies/{study_uid}");
    let sp10 = client
        .get(&study_p10_url)
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(sp10.status(), reqwest::StatusCode::OK);
    assert_eq!(
        sp10.headers().get("cache-control").and_then(|v| v.to_str().ok()),
        Some("private, max-age=300")
    );
    let sp10_etag = sp10
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("study Part-10 ETag")
        .to_string();
    let _ = sp10.bytes().await.unwrap();

    let sp10_304 = client
        .get(&study_p10_url)
        .header("Authorization", auth)
        .header("If-None-Match", &sp10_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(sp10_304.status(), reqwest::StatusCode::NOT_MODIFIED);
    assert!(sp10_304.bytes().await.unwrap().is_empty());

    let inst_p10_url = format!(
        "http://{addr}/dicomweb/studies/{study_uid}/series/{wsi_series_uid}/instances/{wsi_sop_uid}"
    );
    let ip10 = client
        .get(&inst_p10_url)
        .header("Authorization", auth)
        .header("Accept", "application/dicom")
        .send()
        .await
        .unwrap();
    assert_eq!(ip10.status(), reqwest::StatusCode::OK);
    let ip10_etag = ip10
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("instance Part-10 ETag")
        .to_string();
    let _ = ip10.bytes().await.unwrap();

    let ip10_304 = client
        .get(&inst_p10_url)
        .header("Authorization", auth)
        .header("Accept", "application/dicom")
        .header("If-None-Match", &ip10_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(ip10_304.status(), reqwest::StatusCode::NOT_MODIFIED);

    // 6. OpenAPI & metrics route labels
    let spec: serde_json::Value = client
        .get(format!("http://{addr}/api/openapi.json"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(spec["paths"]["/dicomweb/studies/{study}/rendered"]["get"].is_object());
    assert!(
        spec["paths"]["/dicomweb/studies/{study}/series/{series}/instances/{sop}/frames/{frames}/thumbnail"]["get"]
            .is_object()
    );

    let metrics_text = client
        .get(format!("http://{addr}/metrics"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_text.contains("route=\"/dicomweb/studies/{study}/rendered\""));
    assert!(metrics_text.contains("route=\"/dicomweb/.../frames/{frames}/thumbnail\""));
    assert!(metrics_text.contains("tomo_http_not_modified_total 6"));

    server.abort();
}
