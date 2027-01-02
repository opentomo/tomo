use super::common::*;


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
