use lance_namespace::LanceNamespace;
use lance_namespace_impls::DirectoryNamespaceBuilder;

use crate::dicom_ingest::IngestedSeries;
use crate::schema::SeriesRecord;
use super::*;

#[test]
fn inject_wado_bulkdata_uri_skips_non_pixel_and_chooses_vr() {
    let mut non_pixel = serde_json::json!({ "00080060": { "vr": "CS", "Value": ["SR"] } });
    DicomLanceStore::inject_wado_bulkdata_uri(&mut non_pixel, "1.2", "1.2.3", "1.2.3.4", 0, 16);
    assert!(non_pixel.get("7FE00010").is_none());

    let mut ct16 = serde_json::json!({ "00080060": { "vr": "CS", "Value": ["CT"] } });
    DicomLanceStore::inject_wado_bulkdata_uri(&mut ct16, "1.2", "1.2.3", "1.2.3.4", 512, 16);
    assert_eq!(ct16["7FE00010"]["vr"], "OW");
    assert_eq!(
        ct16["7FE00010"]["BulkDataURI"],
        "/dicomweb/studies/1.2/series/1.2.3/instances/1.2.3.4/bulkdata/7FE00010"
    );

    let mut seg8 = serde_json::json!({ "00080060": { "vr": "CS", "Value": ["SEG"] } });
    DicomLanceStore::inject_wado_bulkdata_uri(&mut seg8, "1.2", "1.2.3", "1.2.3.5", 64, 8);
    assert_eq!(seg8["7FE00010"]["vr"], "OB");
}

#[test]
fn storage_options_and_warehouse_uri_resolution_match_cloud_and_minio_envs() {
    let (scheme, opts) = build_storage_options(
        Some("http://minio.local:9000"),
        Some("us-east-1"),
        Some("ak"),
        Some("sk"),
        None,
    );
    assert_eq!(scheme, "s3");
    assert_eq!(
        opts.get("aws_endpoint").map(String::as_str),
        Some("http://minio.local:9000")
    );
    assert_eq!(opts.get("aws_allow_http").map(String::as_str), Some("true"));
    assert_eq!(
        opts.get("aws_virtual_hosted_style_request")
            .map(String::as_str),
        Some("false")
    );
    assert_eq!(
        opts.get("aws_region").map(String::as_str),
        Some("us-east-1")
    );
    assert_eq!(
        opts.get("aws_access_key_id").map(String::as_str),
        Some("ak")
    );
    assert_eq!(
        opts.get("aws_secret_access_key").map(String::as_str),
        Some("sk")
    );

    let (https_scheme, https_opts) =
        build_storage_options(Some("https://s3.example.org"), None, None, None, None);
    assert_eq!(https_scheme, "s3");
    assert!(!https_opts.contains_key("aws_allow_http"));

    let (gcs_scheme, gcs_opts) = build_storage_options(None, None, None, None, None);
    assert_eq!(gcs_scheme, "gs");
    assert!(gcs_opts.is_empty());

    let (az_scheme, _) = build_storage_options(None, None, None, None, Some("az"));
    assert_eq!(az_scheme, "az");

    assert_eq!(
        translate_storage_uri("storage://lakehouse-dev/wh/", "s3"),
        "s3://lakehouse-dev/wh"
    );
    assert_eq!(
        translate_storage_uri("storage://lakehouse-dev/wh/", ""),
        "gs://lakehouse-dev/wh"
    );
    assert_eq!(
        resolve_warehouse_root("storage://lakehouse-dev/wh/lance/", "gs"),
        "gs://lakehouse-dev/wh/lance"
    );
    assert_eq!(
        resolve_warehouse_store_uri("storage://lakehouse-dev/wh", "s3", Some("east-clinic-01"))
            .unwrap(),
        (
            "s3://lakehouse-dev/wh/lance/tenant_east_clinic_01".to_string(),
            Some("tenant_east_clinic_01".to_string())
        )
    );
}

#[test]
fn tenant_slug_validation_enforces_strict_lowercase_alnum_hyphens() {
    assert_eq!(normalize_tenant_database("a").unwrap(), "tenant_a");
    assert_eq!(normalize_tenant_database("demo").unwrap(), "tenant_demo");
    assert_eq!(
        normalize_tenant_database("east-clinic-01").unwrap(),
        "tenant_east_clinic_01"
    );

    for bad in ["", "-bad", "bad-", "Upper", "bad_under", "../escape"] {
        assert!(
            normalize_tenant_database(bad).is_err(),
            "expected rejection for slug {bad:?}"
        );
    }
    let too_long = "a".repeat(64);
    assert!(normalize_tenant_database(&too_long).is_err());
}

#[tokio::test]
async fn opt_in_directory_namespace_registration_is_idempotent_and_disabled_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let wh_default = dir.path().join("wh_default");
    let wh_reg = dir.path().join("wh_reg");

    let make_batch = || {
        let rec = SeriesRecord {
            study_instance_uid: "1.2.3.400".to_string(),
            series_instance_uid: "1.2.3.400.1".to_string(),
            modality: "CT".to_string(),
            ..Default::default()
        };
        vec![IngestedSeries {
            series: rec,
            frames: Vec::new(),
        }]
    };

    let store_default = DicomLanceStore::from_warehouse_uri(
        &wh_default.to_string_lossy(),
        "gs",
        Some("clinic-a"),
        HashMap::new(),
        false,
    )
    .unwrap();
    store_default.ingest(&make_batch()).await.unwrap();
    assert!(wh_default
        .join("lance/tenant_clinic_a/dicom_series.lance")
        .exists());
    assert!(!wh_default.join("lance/__manifest").exists());

    let store_reg = DicomLanceStore::from_warehouse_uri(
        &wh_reg.to_string_lossy(),
        "gs",
        Some("clinic-a"),
        HashMap::new(),
        true,
    )
    .unwrap();
    store_reg.ingest(&make_batch()).await.unwrap();
    assert!(wh_reg.join("lance/__manifest").exists());

    // Second ingest remains idempotent when namespace & table already exist.
    let store_reg2 = DicomLanceStore::from_warehouse_uri(
        &wh_reg.to_string_lossy(),
        "gs",
        Some("clinic-a"),
        HashMap::new(),
        true,
    )
    .unwrap();
    store_reg2.ingest(&make_batch()).await.unwrap();

    let ns = DirectoryNamespaceBuilder::new(wh_reg.join("lance").to_string_lossy().to_string())
        .manifest_enabled(true)
        .build()
        .await
        .unwrap();
    let mut list_req = lance_namespace::models::ListTablesRequest::new();
    list_req.id = Some(vec!["tenant_clinic_a".to_string()]);
    let tables = ns.list_tables(list_req).await.unwrap();
    assert!(tables.tables.contains(&"dicom_series".to_string()));
}

#[tokio::test]
async fn cache_ttl_refreshes_dataset_handles_across_separate_store_instances() {
    let dir = tempfile::TempDir::new().unwrap();
    let writer = DicomLanceStore::new(dir.path());
    let reader = DicomLanceStore::new(dir.path()).with_cache_ttl(Some(Duration::from_millis(25)));

    let batch1 = IngestedSeries {
        series: SeriesRecord {
            study_instance_uid: "1.2.3.100".to_string(),
            series_instance_uid: "1.2.3.100.1".to_string(),
            modality: "CT".to_string(),
            ..Default::default()
        },
        frames: Vec::new(),
    };

    writer.ingest(std::slice::from_ref(&batch1)).await.unwrap();
    let s1 = reader.get_stats().await.unwrap();
    assert_eq!(s1.series_dataset.row_count, 1);

    // Writer commits a second series on a separate store handle.
    let mut batch2 = batch1;
    batch2.series.study_instance_uid = "1.2.3.200".to_string();
    batch2.series.series_instance_uid = "1.2.3.200.1".to_string();
    writer.ingest(&[batch2]).await.unwrap();

    // Wait past cache TTL — reader must see row_count == 2 WITHOUT invalidate_cache().
    tokio::time::sleep(Duration::from_millis(40)).await;
    let s2 = reader.get_stats().await.unwrap();
    assert_eq!(s2.series_dataset.row_count, 2);
}

#[tokio::test]
async fn find_committed_sops_returns_matching_sop_class_map() {
    let dir = tempfile::tempdir().unwrap();
    let store = DicomLanceStore::new(dir.path().join("lake"));

    // Empty input and missing dataset both return empty maps cleanly.
    assert!(store.find_committed_sops(&[]).await.unwrap().is_empty());
    assert!(store
        .find_committed_sops(&["1.2.3.999".to_string()])
        .await
        .unwrap()
        .is_empty());

    let phantom_dir = dir.path().join("phantoms");
    let files = crate::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
    let raw_bytes: Vec<bytes::Bytes> = files
        .iter()
        .take(2)
        .map(|p| bytes::Bytes::from(std::fs::read(p).unwrap()))
        .collect();
    let parsed = crate::dicom_ingest::parse_dicom_instances_with_deid(&raw_bytes, None).unwrap();
    let expected_sops: Vec<String> = parsed
        .iter()
        .flat_map(|s| s.frames.iter().map(|f| f.sop_instance_uid.clone()))
        .collect();
    let expected_class = parsed[0].frames[0].sop_class_uid.clone();
    assert!(!expected_sops.is_empty());

    store.ingest(&parsed).await.unwrap();

    let mut query = expected_sops.clone();
    query.push("1.2.3.999.does.not.exist".to_string());
    let found = store.find_committed_sops(&query).await.unwrap();
    assert_eq!(found.len(), expected_sops.len());
    for sop in &expected_sops {
        assert_eq!(found.get(sop), Some(&expected_class));
    }
    assert!(!found.contains_key("1.2.3.999.does.not.exist"));
}
