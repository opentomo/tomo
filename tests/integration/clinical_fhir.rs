use super::common::*;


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

#[tokio::test]
async fn test_fhir_patient_search_read_and_everything_operation() {
    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_dictionary_std::tags;
    use std::io::Cursor;

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DicomLanceStore::new(dir.path().to_path_buf()));

    let phantom_dir = dir.path().join("raw_phantoms");
    let phantom_paths = generate_phantom_dicom_files(&phantom_dir).unwrap();
    let mut raw_bytes: Vec<bytes::Bytes> = Vec::with_capacity(phantom_paths.len());
    for path in phantom_paths {
        let orig = std::fs::read(&path).unwrap();
        let mut obj = dicom_object::from_reader(Cursor::new(&orig)).unwrap();
        let pid = obj
            .element_opt(tags::PATIENT_ID)
            .ok()
            .flatten()
            .and_then(|e| e.to_str().ok())
            .map(|s| s.trim().trim_end_matches('\0').to_string())
            .unwrap_or_default();
        if pid == "PAT-ONC-001" {
            obj.put_element(DataElement::new(
                tags::PATIENT_BIRTH_DATE,
                VR::DA,
                PrimitiveValue::from("19780415"),
            ));
            obj.put_element(DataElement::new(
                tags::PATIENT_SEX,
                VR::CS,
                PrimitiveValue::from("F"),
            ));
            obj.put_element(DataElement::new(
                tags::PATIENT_NAME,
                VR::PN,
                PrimitiveValue::from("Rivera^Elena^M^Dr."),
            ));
            obj.put_element(DataElement::new(
                tags::STUDY_DATE,
                VR::DA,
                PrimitiveValue::from("20261115"),
            ));
        } else if pid == "PAT-NEURO-002" {
            obj.put_element(DataElement::new(
                tags::PATIENT_BIRTH_DATE,
                VR::DA,
                PrimitiveValue::from("19851120"),
            ));
            obj.put_element(DataElement::new(
                tags::PATIENT_SEX,
                VR::CS,
                PrimitiveValue::from("M"),
            ));
            obj.put_element(DataElement::new(
                tags::STUDY_DATE,
                VR::DA,
                PrimitiveValue::from("20250601"),
            ));
        }
        let mut buf = Vec::new();
        obj.write_all(&mut buf).unwrap();
        raw_bytes.push(bytes::Bytes::from(buf));
    }

    let parsed = tomo::dicom_ingest::parse_dicom_instances(&raw_bytes).unwrap();
    let ct_series = parsed
        .iter()
        .find(|s| s.series.modality == "CT")
        .expect("phantom CT series");
    let ct_study_uid = ct_series.series.study_instance_uid.clone();
    let ct_series_uid = ct_series.series.series_instance_uid.clone();
    let ct_sop_uid = ct_series.frames[0].sop_instance_uid.clone();
    let mr_study_uid = parsed
        .iter()
        .find(|s| s.series.modality == "MR")
        .expect("phantom MR series")
        .series
        .study_instance_uid
        .clone();
    store.ingest(&parsed).await.unwrap();

    let cfg = ServerConfig {
        read_tokens: vec!["fhir-read-tok".to_string()],
        annotate_tokens: vec!["fhir-ann-tok".to_string()],
        admin_tokens: vec!["fhir-admin-tok".to_string()],
        ..Default::default()
    };
    let app = build_router_with_config(store.clone(), None, cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let read_auth = "Bearer fhir-read-tok";
    let ann_auth = "Bearer fhir-ann-tok";

    // Create PDF, KOS, and Task on PAT-ONC-001's CT study
    let pdf_res = client
        .post(format!(
            "http://{addr}/api/studies/{ct_study_uid}/series/{ct_series_uid}/documents/pdf?title=Clinical+Note"
        ))
        .header("Authorization", ann_auth)
        .header("Content-Type", "application/pdf")
        .body("%PDF-1.4\n%%EOF\n")
        .send()
        .await
        .unwrap();
    assert_eq!(pdf_res.status(), reqwest::StatusCode::CREATED);

    let kos_res = client
        .post(format!("http://{addr}/api/studies/{ct_study_uid}/key-objects"))
        .header("Authorization", ann_auth)
        .json(&serde_json::json!({
            "title_code": "113030",
            "description": "Patient Manifest",
            "references": [{
                "series_instance_uid": ct_series_uid,
                "sop_instance_uid": ct_sop_uid,
                "frame_numbers": [1]
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(kos_res.status(), reqwest::StatusCode::CREATED);

    let task_res = client
        .post(format!("http://{addr}/fhir/Task"))
        .header("Authorization", ann_auth)
        .header("Content-Type", "application/fhir+json")
        .json(&serde_json::json!({
            "resourceType": "Task",
            "status": "requested",
            "priority": "urgent",
            "code": { "text": "AI_TRIAGE" },
            "description": "CT Lung Triage",
            "focus": { "reference": format!("ImagingStudy/{ct_study_uid}") },
            "for": { "identifier": { "value": "PAT-ONC-001" }, "display": "Rivera^Elena^M^Dr." }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(task_res.status(), reqwest::StatusCode::CREATED);
    let created_task: serde_json::Value = task_res.json().await.unwrap();
    assert_eq!(created_task["for"]["reference"], "Patient/PAT-ONC-001");

    // 1. Unauthenticated request rejected with 401
    let unauth = client
        .get(format!("http://{addr}/fhir/Patient"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 2. CapabilityStatement advertises Patient + $everything
    let cap: serde_json::Value = client
        .get(format!("http://{addr}/fhir/metadata"))
        .header("Authorization", read_auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pat_cap = cap["rest"][0]["resource"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["type"] == "Patient")
        .expect("Patient capability");
    assert_eq!(pat_cap["operation"][0]["name"], "everything");

    // 3. Search returns both deduplicated patients with demographics & HumanName
    let all_pats: serde_json::Value = client
        .get(format!("http://{addr}/fhir/Patient"))
        .header("Authorization", read_auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all_pats["total"], 2);

    // 4. Filter by name, identifier, gender, birthdate
    let filtered: serde_json::Value = client
        .get(format!(
            "http://{addr}/fhir/Patient?name=Elena&identifier=PAT-ONC-001&gender=female&birthdate=ge1978-01-01"
        ))
        .header("Authorization", read_auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(filtered["total"], 1);
    let elena = &filtered["entry"][0]["resource"];
    assert_eq!(elena["id"], "PAT-ONC-001");
    assert_eq!(elena["gender"], "female");
    assert_eq!(elena["birthDate"], "1978-04-15");
    assert_eq!(elena["name"][0]["family"], "Rivera");
    assert_eq!(elena["name"][0]["given"], serde_json::json!(["Elena", "M"]));
    assert_eq!(elena["name"][0]["text"], "Dr. Elena M Rivera");

    // Invalid birthdate -> 400 OperationOutcome
    let bad_bd = client
        .get(format!("http://{addr}/fhir/Patient?birthdate=not-a-date"))
        .header("Authorization", read_auth)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_bd.status(), reqwest::StatusCode::BAD_REQUEST);
    let bad_bd_json: serde_json::Value = bad_bd.json().await.unwrap();
    assert_eq!(bad_bd_json["resourceType"], "OperationOutcome");

    // 5. Read single Patient and 404 OperationOutcome
    let pat_res = client
        .get(format!("http://{addr}/fhir/Patient/PAT-ONC-001"))
        .header("Authorization", read_auth)
        .send()
        .await
        .unwrap();
    assert_eq!(pat_res.status(), reqwest::StatusCode::OK);
    let missing_pat = client
        .get(format!("http://{addr}/fhir/Patient/NO-SUCH-PATIENT"))
        .header("Authorization", read_auth)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_pat.status(), reqwest::StatusCode::NOT_FOUND);

    // 6. Patient/$everything returns Patient first + ImagingStudy + DiagnosticReport + 2 DocumentReferences + Task
    let everything: serde_json::Value = client
        .get(format!("http://{addr}/fhir/Patient/PAT-ONC-001/$everything"))
        .header("Authorization", read_auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entries = everything["entry"].as_array().unwrap();
    assert_eq!(everything["total"], 6);
    assert_eq!(entries[0]["resource"]["resourceType"], "Patient");
    assert_eq!(entries[0]["resource"]["id"], "PAT-ONC-001");

    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for entry in entries {
        let res = &entry["resource"];
        let rt = res["resourceType"].as_str().unwrap().to_string();
        *counts.entry(rt.clone()).or_default() += 1;
        if rt == "ImagingStudy" {
            assert_ne!(res["id"], mr_study_uid);
            assert_eq!(res["subject"]["reference"], "Patient/PAT-ONC-001");
        } else if rt == "Task" {
            assert_eq!(res["for"]["reference"], "Patient/PAT-ONC-001");
        } else if rt == "DiagnosticReport" || rt == "DocumentReference" {
            assert_eq!(res["subject"]["reference"], "Patient/PAT-ONC-001");
        }
    }
    assert_eq!(counts.get("Patient"), Some(&1));
    assert_eq!(counts.get("ImagingStudy"), Some(&1));
    assert_eq!(counts.get("DiagnosticReport"), Some(&1));
    assert_eq!(counts.get("DocumentReference"), Some(&2));
    assert_eq!(counts.get("Task"), Some(&1));

    // 7. Date window on $everything & invalid start -> 400
    let windowed: serde_json::Value = client
        .get(format!(
            "http://{addr}/fhir/Patient/PAT-ONC-001/$everything?start=2027-01-01"
        ))
        .header("Authorization", read_auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(windowed["total"], 1);
    assert_eq!(windowed["entry"][0]["resource"]["resourceType"], "Patient");

    let bad_start = client
        .get(format!(
            "http://{addr}/fhir/Patient/PAT-ONC-001/$everything?start=bad"
        ))
        .header("Authorization", read_auth)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_start.status(), reqwest::StatusCode::BAD_REQUEST);

    // 8. OpenAPI & metrics route labels
    let spec: serde_json::Value = client
        .get(format!("http://{addr}/api/openapi.json"))
        .header("Authorization", read_auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(spec["paths"]["/fhir/Patient"]["get"].is_object());
    assert!(spec["paths"]["/fhir/Patient/{id}"]["get"].is_object());
    assert!(spec["paths"]["/fhir/Patient/{id}/$everything"]["get"].is_object());

    let metrics_text = client
        .get(format!("http://{addr}/metrics"))
        .header("Authorization", read_auth)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics_text.contains("route=\"/fhir/Patient/{id}/$everything\""));

    server.abort();
}
