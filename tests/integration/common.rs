#[allow(unused_imports)]
pub(super) use std::io::Read;
#[allow(unused_imports)]
pub(super) use std::sync::Arc;

#[allow(unused_imports)]
pub(super) use axum::body::Body;
#[allow(unused_imports)]
pub(super) use axum::http::{header, Request, StatusCode};
#[allow(unused_imports)]
pub(super) use axum::routing::post;
#[allow(unused_imports)]
pub(super) use axum::{Json, Router};
#[allow(unused_imports)]
pub(super) use dicom_core::value::{DataSetSequence, PixelFragmentSequence};
#[allow(unused_imports)]
pub(super) use dicom_core::{DataElement, Length, PrimitiveValue, Tag, VR};
#[allow(unused_imports)]
pub(super) use dicom_dictionary_std::{tags, uids};
#[allow(unused_imports)]
pub(super) use tomo::api::{
    build_router, build_router_with_config, build_router_with_metrics,
    build_router_with_metrics_jobs_and_audit, build_router_with_metrics_jobs_audit_and_webhooks,
    encode_multipart_related, seed_phantoms_into_store, seed_phantoms_into_store_with_deid,
    split_multipart_related, ServerConfig,
};
#[allow(unused_imports)]
pub(super) use tomo::auth::OidcConfig;
#[allow(unused_imports)]
pub(super) use tomo::codecs::{
    encode_deflated_image_frame, encode_rle_lossless_frame, TS_DEFLATED_EXPLICIT_VR_LE,
    TS_DEFLATED_IMAGE_FRAME, TS_EXPLICIT_VR_LE, TS_IMPLICIT_VR_LE, TS_RLE_LOSSLESS,
};
#[allow(unused_imports)]
pub(super) use tomo::deid::DeidConfig;
#[allow(unused_imports)]
pub(super) use tomo::dicom_ingest::IngestedSeries;
#[allow(unused_imports)]
pub(super) use tomo::dimse::{
    send_c_echo, send_c_echo_tls, send_c_find, send_c_get, send_c_store_part10_batch,
    send_c_store_part10_batch_tls, serve_dimse_scp, serve_dimse_scp_with_audit_and_shutdown,
    serve_dimse_scp_with_metrics, serve_dimse_scp_with_shutdown, DimseConfig, DimseError,
    DimseTlsClientConfig, DimseTlsConfig, DIMSE_STATUS_WARNING_SUBOPS_FAILURES,
    PATIENT_ROOT_QR_FIND_UID, STUDY_ROOT_QR_FIND_UID, STUDY_ROOT_QR_GET_UID,
};
#[allow(unused_imports)]
pub(super) use tomo::embedding::{
    BoxFuture, EmbedError, Embedder, HttpEmbedder, LocalMultimodalEmbedder,
};
#[allow(unused_imports)]
pub(super) use tomo::export::parse_csv_records_rfc4180;
#[allow(unused_imports)]
pub(super) use tomo::metrics::{AppMetrics, PROMETHEUS_CONTENT_TYPE};
#[allow(unused_imports)]
pub(super) use tomo::nifti::{decode_nifti_volume, encode_nifti_volume, NiftiSliceInput};
#[allow(unused_imports)]
pub(super) use tomo::phantom::{
    generate_phantom_dicom_files, CT_DIM, CT_SEG_FRAMES, CT_SEG_SERIES_UID, CT_SERIES_UID,
    CT_SLICES, CT_SR_SERIES_UID, CT_STUDY_UID, MR_SERIES_UID, MR_SLICES, MR_STUDY_UID,
};
#[allow(unused_imports)]
pub(super) use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
#[allow(unused_imports)]
pub(super) use tomo::schema::{FrameRecord, SeriesRecord, EMBEDDING_DIM};
#[allow(unused_imports)]
pub(super) use tomo::seg::{rgb_to_dicom_cielab, SEGMENTATION_STORAGE_UID};
#[allow(unused_imports)]
pub(super) use tomo::store::{
    compute_ivf_nprobes, compute_ivf_partitions, parse_storage_root, should_use_ivf_pq,
    DicomLanceStore, SearchMode, StoreStats,
};
#[allow(unused_imports)]
pub(super) use dicom_object::{from_reader, FileMetaTableBuilder, InMemDicomObject};
#[allow(unused_imports)]
pub(super) use dicom_pixeldata::{PixelDecoder, Transcode};
#[allow(unused_imports)]
pub(super) use dicom_transfer_syntax_registry::entries::{
    DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN, DEFLATED_IMAGE_FRAME_COMPRESSION, JPEG_BASELINE,
    JPEG_XL_LOSSLESS,
};
#[allow(unused_imports)]
pub(super) use flate2::read::DeflateDecoder;
#[allow(unused_imports)]
pub(super) use http_body_util::BodyExt;
#[allow(unused_imports)]
pub(super) use tempfile::TempDir;
#[allow(unused_imports)]
pub(super) use tower::ServiceExt;


pub(super) fn extract_multipart_part(body: &[u8], boundary: &str) -> Vec<u8> {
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


pub(super) fn test_put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: &str) {
    obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
}


pub(super) fn test_put_u16(obj: &mut InMemDicomObject, tag: Tag, val: u16) {
    obj.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(val)));
}


pub(super) fn build_uncompressed_test_obj(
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
pub(super) const J2K_LOSSLESS_8X8_RAMP: &[u8] = &[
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


pub(super) struct AltNameEmbedder {
    pub(super) inner: LocalMultimodalEmbedder,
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


pub(super) fn build_multipart_image_body(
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


pub(super) struct SlowTestEmbedder {
    pub(super) inner: LocalMultimodalEmbedder,
    pub(super) delay: std::time::Duration,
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


pub(super) async fn poll_job_until_terminal(app: &Router, job_id: &str) -> serde_json::Value {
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


pub(super) const TEST_RSA_PRIVATE_PEM_K1: &str = "\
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


pub(super) const TEST_RSA_N_K1: &str = "\
4INOrV4iiTWXYd7X0pzKYvyRgbKyTse9_gj_7V_u1GbPK_pgc4uD7wIRJV1t92-JNxuI5vl0Rj-WB02Ip0VPQFlSSbWnAMQ2c80EznkgrP7lv_flbDWv-DtzFEmnR-G1U2xlZraxugWiV_mOnlMo_-tYu28t8VXEkZ8zg-GxPCK8ftPRZzdZvgvrdSmTBZ8WVDFKshaxdKAA9R6HBAiw-hn24vo4rKWpi6u5TZ6kU8kOTNr7fWR_GdFTRLtkiTmNLJyS_J3cH1EcSvNFIMaXxb-1byrhCLFwkhuimk4gFaRrRXjD02TjLzDfPG2k_xQ3y7iP2xfwiNgDBilAHeR1tQ";


pub(super) fn build_m02_ct_slice_part10(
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
