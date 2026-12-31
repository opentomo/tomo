use std::io::Cursor;
use std::sync::OnceLock;

use axum::http::header::RANGE;
use axum::http::{HeaderMap, HeaderValue};
use bytes::Bytes;
use dicom_core::value::{DataSetSequence, PixelFragmentSequence};
use dicom_core::{DataElement, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use tomo::api::{
    constant_time_token_eq, encode_multipart_related, extract_boundary, parse_cors_origins,
    parse_frame_numbers, parse_range_header, seed_phantoms_into_store, split_multipart_related,
};
use tomo::auth::{extract_oidc_role, oidc_actor_fingerprint, Role as AuthRole};
use tomo::codecs::{
    encode_rle_lossless_frame, negotiate_wado_accept, NegotiatedTransferSyntax,
    TS_DEFLATED_IMAGE_FRAME, TS_EXPLICIT_VR_LE, TS_IMPLICIT_VR_LE, TS_RLE_LOSSLESS,
};
use tomo::deid::{
    parse_dicom_tag_hex, shift_dicom_date, DeidConfig, DeidDateStrategy, DeidPolicyFile,
    DeidProfile,
};
use tomo::dicom_ingest::{
    decode_query_image_to_frame, extract_sr_text, parse_dicom_instances, render_thumbnail_png,
    slice_normal_projection,
};
use tomo::dimse::{
    build_part10_from_dimse_dataset, decode_p_data_pdvs, encode_associate_ac, encode_associate_rq,
    encode_dimse_command, encode_p_data_pdv, extract_dimse_dataset_from_part10, parse_associate_ac,
    parse_associate_rq, parse_dimse_command, parse_move_destination_uri, AcceptedContext,
    AssociateAc, AssociateRq, DimseCommand, ProposedContext, RoleSelection,
    APPLICATION_CONTEXT_UID, CMD_C_GET_RSP, CMD_C_STORE_RQ, DIMSE_DATASET_PRESENT,
    DIMSE_NO_DATASET, DIMSE_STATUS_PENDING,
};
use tomo::embedding::{rrf_fuse, Embedder, LocalMultimodalEmbedder};
use tomo::export::{
    escape_csv_field, format_cohort_ndjson, format_series_cohort_csv, format_series_cohort_parquet,
    negotiate_cohort_format, parse_csv_records_rfc4180, parse_csv_row_rfc4180, CohortFormat,
};
use tomo::fhir::{dicom_date_to_fhir, match_fhir_date_param};
use tomo::jobs::{JobCancelError, JobKind, JobManager, JobStatus};
use tomo::metrics::{
    classify_http_route, escape_prom_label_value, AppMetrics, LATENCY_BUCKETS_SECS,
};
use tomo::nifti::{
    build_dicom_seg_from_nifti_mask, decode_nifti_volume, encode_nifti_volume,
    NiftiSegImportOptions, NiftiSliceInput,
};
use tomo::onnx_embed::{
    adapt_embedding_to_768, parse_image_norm_preset, pool_sequence_output,
    preprocess_frame_to_nchw_rgb, ImageNormPreset,
};
use tomo::part10::{
    encode_reconstructed_dimse_dataset, encode_reconstructed_part10,
    negotiate_wado_instance_accept, InstanceReconstructionInput, Part10TransferSyntax,
};
use tomo::phantom::{CT_SERIES_UID, CT_STUDY_UID};
use tomo::qido::{match_dicom_date_range, match_dicom_wildcard, match_uid_list};
use tomo::render::{
    negotiate_rendered_accept, parse_viewport_param, parse_window_param, render_frame_image,
    RenderFrameInput, RenderOptions, RenderedImageFormat, VoiLutFunction,
};
use tomo::schema::{
    decode_cohort_tags, encode_cohort_tags, FrameRecord, SeriesRecord, EMBEDDING_DIM,
};
use tomo::seg::{dicom_cielab_to_rgb, rgb_to_dicom_cielab, unpack_bitpacked_frames};
use tomo::sql::{
    format_sql_result_csv, validate_readonly_sql, QueryFormat, SqlQueryColumn, SqlQueryResult,
};
use tomo::sr::{
    build_tid1500_measurement_sr, MeasurementInput, MeasurementSrRequest, MeasurementToolKind,
};
use tomo::store::{
    normalize_cohort_tags, parse_storage_root, validate_cohort_tag, validate_sql_literal,
    validate_study_date_yyyymmdd, DicomLanceStore, SeriesSummary, MAX_COHORT_TAGS_PER_SERIES,
};
use tomo::ups::{
    parse_create_ups_payload, workitem_to_dicom_json, ChangeUpsStateRequest,
    CreateUpsWorkitemRequest, UpsError, UpsState, UpsWorklist,
};
use tomo::wado_uri::{parse_wado_uri_request, WadoUriError, WadoUriQuery, WadoUriTarget};
use tomo::webhooks::{
    hmac_sha256_hex, validate_webhook_events, validate_webhook_url, SUPPORTED_WEBHOOK_EVENTS,
};
use dicom_object::{from_reader, FileMetaTableBuilder, InMemDicomObject};
use dicom_pixeldata::PixelDecoder;
use hegel::generators as gs;
use hegel::{Settings, TestCase};
use tempfile::TempDir;

fn put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, val: &str) {
    obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
}

fn put_u16(obj: &mut InMemDicomObject, tag: Tag, val: u16) {
    obj.put_element(DataElement::new(tag, VR::US, PrimitiveValue::from(val)));
}

struct SyntheticCtSlice<'a> {
    study_uid: &'a str,
    series_uid: &'a str,
    sop_uid: &'a str,
    instance_number: i32,
    dim: usize,
    ipp: [f64; 3],
    iop: [f64; 6],
    fill_val: u16,
}

fn build_test_ct_dcm(spec: SyntheticCtSlice<'_>) -> Bytes {
    let SyntheticCtSlice {
        study_uid,
        series_uid,
        sop_uid,
        instance_number,
        dim,
        ipp,
        iop,
        fill_val,
    } = spec;
    let mut obj = InMemDicomObject::new_empty();
    put_str(&mut obj, tags::PATIENT_ID, VR::LO, "PBT-001");
    put_str(&mut obj, tags::PATIENT_NAME, VR::PN, "Hegel^Property");
    put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
    put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
    put_str(&mut obj, tags::MODALITY, VR::CS, "CT");
    put_str(
        &mut obj,
        tags::STUDY_DESCRIPTION,
        VR::LO,
        "Hegel Thoracic Phantom",
    );
    put_str(
        &mut obj,
        tags::SERIES_DESCRIPTION,
        VR::LO,
        "Oblique Helical CT",
    );
    put_str(
        &mut obj,
        tags::SOP_CLASS_UID,
        VR::UI,
        uids::CT_IMAGE_STORAGE,
    );
    put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop_uid);
    put_str(
        &mut obj,
        tags::INSTANCE_NUMBER,
        VR::IS,
        &instance_number.to_string(),
    );
    put_str(&mut obj, tags::SERIES_NUMBER, VR::IS, "1");
    put_u16(&mut obj, tags::ROWS, dim as u16);
    put_u16(&mut obj, tags::COLUMNS, dim as u16);
    put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
    put_str(
        &mut obj,
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        "MONOCHROME2",
    );
    put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
    put_u16(&mut obj, tags::BITS_STORED, 16);
    put_u16(&mut obj, tags::HIGH_BIT, 15);
    put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
    put_str(&mut obj, tags::PIXEL_SPACING, VR::DS, "0.75\\0.75");
    put_str(&mut obj, tags::SLICE_THICKNESS, VR::DS, "2.5");
    put_str(
        &mut obj,
        tags::IMAGE_POSITION_PATIENT,
        VR::DS,
        &format!("{:.6}\\{:.6}\\{:.6}", ipp[0], ipp[1], ipp[2]),
    );
    put_str(
        &mut obj,
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        &format!(
            "{:.6}\\{:.6}\\{:.6}\\{:.6}\\{:.6}\\{:.6}",
            iop[0], iop[1], iop[2], iop[3], iop[4], iop[5]
        ),
    );
    put_str(&mut obj, tags::RESCALE_INTERCEPT, VR::DS, "-1024");
    put_str(&mut obj, tags::RESCALE_SLOPE, VR::DS, "1");
    put_str(&mut obj, tags::WINDOW_CENTER, VR::DS, "-600\\40");
    put_str(&mut obj, tags::WINDOW_WIDTH, VR::DS, "1500\\400");

    let mut raw_pixels = Vec::with_capacity(dim * dim * 2);
    for px in 0..(dim * dim) {
        let v = fill_val.wrapping_add((px % 37) as u16);
        raw_pixels.extend_from_slice(&v.to_le_bytes());
    }
    obj.put_element(DataElement::new(
        tags::PIXEL_DATA,
        VR::OW,
        PrimitiveValue::from(raw_pixels),
    ));

    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(sop_uid),
        )
        .unwrap();
    let mut out = Vec::new();
    file_obj.write_all(&mut out).unwrap();
    Bytes::from(out)
}

fn make_sr_item(
    concept_name: &str,
    text_val: &str,
    children: Vec<InMemDicomObject>,
) -> InMemDicomObject {
    let mut item = InMemDicomObject::new_empty();
    let mut name_item = InMemDicomObject::new_empty();
    put_str(&mut name_item, tags::CODE_MEANING, VR::LO, concept_name);
    item.put_element(DataElement::new(
        tags::CONCEPT_NAME_CODE_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![name_item], Length::UNDEFINED),
    ));
    put_str(&mut item, tags::TEXT_VALUE, VR::UT, text_val);
    if !children.is_empty() {
        item.put_element(DataElement::new(
            tags::CONTENT_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(children, Length::UNDEFINED),
        ));
    }
    item
}

#[hegel::test]
fn pbt_extract_boundary_round_trip_and_rejection(tc: TestCase) {
    let token = tc.draw(gs::from_regex(r"[A-Za-z0-9._+-]{1,32}"));
    let key = tc.draw(gs::sampled_from(&[
        "boundary", "BOUNDARY", "Boundary", "bOuNdArY",
    ]));
    let quoted = tc.draw(gs::booleans());
    let param = if quoted {
        format!("{key}=\"{token}\"")
    } else {
        format!("{key}={token}")
    };
    let header = if tc.draw(gs::booleans()) {
        format!("multipart/related; type=\"application/dicom\"; {param}; charset=utf-8")
    } else {
        format!("multipart/related; {param}")
    };
    assert_eq!(extract_boundary(&header), Some(token));

    // Reject empty or CR/LF-containing boundaries, or headers without boundary=
    assert_eq!(extract_boundary("multipart/related; boundary=\"\""), None);
    assert_eq!(extract_boundary("multipart/related; boundary="), None);
    assert_eq!(
        extract_boundary("multipart/related; boundary=\"bad\nline\""),
        None
    );
    assert_eq!(extract_boundary("application/dicom+json"), None);

    let arbitrary = tc.draw(gs::text().max_size(128));
    let _ = extract_boundary(&arbitrary);
}

#[hegel::test]
fn pbt_multipart_related_round_trip_and_fuzz(tc: TestCase) {
    let boundary = tc.draw(gs::from_regex(r"bnd-[A-Za-z0-9]{4,16}"));
    let delim = format!("--{boundary}").into_bytes();

    let parts = tc.draw(gs::vecs(gs::binary().max_size(256)).min_size(1).max_size(6));
    tc.assume(
        !parts
            .iter()
            .any(|p| p.windows(delim.len()).any(|w| w == delim.as_slice())),
    );

    let part_specs: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|p| ("application/octet-stream", p.as_slice()))
        .collect();
    let encoded = encode_multipart_related(&boundary, &part_specs);
    let decoded = split_multipart_related(&encoded, &boundary);

    assert_eq!(decoded.len(), parts.len());
    for (got, expected) in decoded.iter().zip(parts.iter()) {
        assert_eq!(got.as_ref(), expected.as_slice());
    }

    // Empty/invalid boundaries must return empty cleanly without panicking
    assert!(split_multipart_related(&encoded, "").is_empty());
    assert!(split_multipart_related(&encoded, "bad\r\n").is_empty());

    // Arbitrary byte streams and boundary strings must never panic or hang
    let fuzz_body = tc.draw(gs::binary().max_size(512));
    let fuzz_boundary = tc.draw(gs::text().max_size(32));
    let _ = split_multipart_related(&fuzz_body, &fuzz_boundary);
}

#[hegel::test]
fn pbt_parse_range_header_bounds_and_no_overflow(tc: TestCase) {
    let start = tc.draw(gs::integers::<u64>());
    let end = tc.draw(gs::integers::<u64>());

    let mut headers = HeaderMap::new();
    headers.insert(
        RANGE,
        HeaderValue::from_str(&format!("bytes={start}-{end}")).unwrap(),
    );
    let parsed = parse_range_header(&headers);
    if end >= start && end < u64::MAX {
        assert_eq!(parsed, Some(start..(end + 1)));
    } else {
        assert_eq!(parsed, None);
    }

    // Explicit u64::MAX must never overflow or panic
    let mut max_headers = HeaderMap::new();
    max_headers.insert(
        RANGE,
        HeaderValue::from_str(&format!("bytes=0-{}", u64::MAX)).unwrap(),
    );
    assert_eq!(parse_range_header(&max_headers), None);

    // Open-ended byte range with case-insensitive prefix
    let mut open_headers = HeaderMap::new();
    let prefix = tc.draw(gs::sampled_from(&["bytes=", "BYTES=", "Bytes="]));
    open_headers.insert(
        RANGE,
        HeaderValue::from_str(&format!("{prefix}{start}-")).unwrap(),
    );
    assert_eq!(parse_range_header(&open_headers), Some(start..u64::MAX));

    // Arbitrary header values must never panic
    let raw = tc.draw(gs::text().max_size(96));
    if let Ok(val) = HeaderValue::from_str(&raw) {
        let mut h = HeaderMap::new();
        h.insert(RANGE, val);
        let _ = parse_range_header(&h);
    }
}

#[hegel::test]
fn pbt_parse_frame_numbers_valid_and_invalid(tc: TestCase) {
    let nums = tc.draw(
        gs::vecs(gs::integers::<i32>().min_value(1).max_value(100_000))
            .min_size(1)
            .max_size(16),
    );
    let joined = nums
        .iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(parse_frame_numbers(&joined).unwrap(), nums);

    let bad_token = tc.draw(gs::sampled_from(&[
        "0",
        "-1",
        "bogus",
        "",
        "999999999999999",
    ]));
    let bad_joined = format!("{joined},{bad_token}");
    assert!(parse_frame_numbers(&bad_joined).is_err());
    assert!(parse_frame_numbers(bad_token).is_err());
}

#[hegel::test]
fn pbt_validate_sql_literal_accepts_uids_and_blocks_sqli(tc: TestCase) {
    let uid = tc.draw(gs::from_regex(r"1\.2\.[0-9]{1,8}(\.[0-9]{1,8}){1,6}"));
    let ok = validate_sql_literal(&uid, "uid").expect("valid UID must be accepted");
    assert_eq!(ok, uid);

    let prefix = tc.draw(gs::from_regex(r"[A-Za-z0-9.]{0,12}"));
    let bad_tok = tc.draw(gs::sampled_from(&[
        "'", "\"", ";", "--", "/*", "\0", "\n", "é", "=", "(", ")",
    ]));
    let suffix = tc.draw(gs::from_regex(r"[A-Za-z0-9.]{0,12}"));
    let injected = format!("{prefix}{bad_tok}{suffix}");
    assert!(
        validate_sql_literal(&injected, "uid").is_err(),
        "SQL/disallowed token {injected:?} must be rejected"
    );

    assert!(validate_sql_literal("", "uid").is_err());
    assert!(validate_sql_literal("   ", "uid").is_err());
    assert!(validate_sql_literal(&"a".repeat(129), "uid").is_err());

    let arb = tc.draw(gs::text().max_size(160));
    if let Ok(validated) = validate_sql_literal(&arb, "uid") {
        assert!(!validated.is_empty() && validated.len() <= 128);
        assert!(!validated.contains("--"));
        assert!(validated
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'^' | b' ')));
    }
}

#[hegel::test(test_cases = 25)]
fn pbt_slice_normal_projection_and_series_permutation_invariance(tc: TestCase) {
    let alpha = tc.draw(
        gs::floats::<f64>()
            .min_value(-std::f64::consts::PI)
            .max_value(std::f64::consts::PI),
    );
    let beta = tc.draw(
        gs::floats::<f64>()
            .min_value(-std::f64::consts::PI)
            .max_value(std::f64::consts::PI),
    );
    let gamma = tc.draw(
        gs::floats::<f64>()
            .min_value(-std::f64::consts::PI)
            .max_value(std::f64::consts::PI),
    );

    // Build orthonormal 3D rotation matrix columns (row_cosines, col_cosines)
    let (sa, ca) = alpha.sin_cos();
    let (sb, cb) = beta.sin_cos();
    let (sg, cg) = gamma.sin_cos();
    let rx = cg * cb;
    let ry = sg * cb;
    let rz = -sb;
    let cx = cg * sb * sa - sg * ca;
    let cy = sg * sb * sa + cg * ca;
    let cz = cb * sa;
    let iop = [rx, ry, rz, cx, cy, cz];

    let row_norm = (rx * rx + ry * ry + rz * rz).sqrt();
    let col_norm = (cx * cx + cy * cy + cz * cz).sqrt();
    let dot_rc = rx * cx + ry * cy + rz * cz;
    assert!((row_norm - 1.0).abs() < 1e-9);
    assert!((col_norm - 1.0).abs() < 1e-9);
    assert!(dot_rc.abs() < 1e-9);

    let nx = ry * cz - rz * cy;
    let ny = rz * cx - rx * cz;
    let nz = rx * cy - ry * cx;

    let ox = tc.draw(gs::floats::<f64>().min_value(-150.0).max_value(150.0));
    let oy = tc.draw(gs::floats::<f64>().min_value(-150.0).max_value(150.0));
    let oz = tc.draw(gs::floats::<f64>().min_value(-150.0).max_value(150.0));
    let dt = tc.draw(gs::floats::<f64>().min_value(0.5).max_value(8.0));
    let n_slices = tc.draw(gs::integers::<usize>().min_value(3).max_value(7));

    let study_uid = "1.2.826.0.1.3680043.10.5432.9001";
    let series_uid = "1.2.826.0.1.3680043.10.5432.9001.1";
    let ordered: Vec<Bytes> = (0..n_slices)
        .map(|k| {
            let t = k as f64 * dt;
            let ipp = [ox + t * nx, oy + t * ny, oz + t * nz];
            build_test_ct_dcm(SyntheticCtSlice {
                study_uid,
                series_uid,
                sop_uid: &format!("{series_uid}.{}", k + 1),
                instance_number: (k + 1) as i32,
                dim: 8,
                ipp,
                iop,
                fill_val: 1000 + (k as u16) * 10,
            })
        })
        .collect();

    let indices: Vec<usize> = (0..n_slices).collect();
    let perm = tc.draw(gs::permutations(indices));
    let permuted: Vec<Bytes> = perm.iter().map(|&idx| ordered[idx].clone()).collect();

    let canonical = parse_dicom_instances(&ordered).unwrap();
    let shuffled = parse_dicom_instances(&permuted).unwrap();
    assert_eq!(canonical.len(), 1);
    assert_eq!(shuffled.len(), 1);

    let c_ser = &canonical[0];
    let s_ser = &shuffled[0];

    // Series metadata and slice ordering must be strictly permutation-invariant
    assert!(c_ser.series.is_volumetric);
    assert_eq!(s_ser.series.is_volumetric, c_ser.series.is_volumetric);
    assert_eq!(s_ser.series.frame_count, n_slices as i32);
    assert!((s_ser.series.spacing_z_mm - dt).abs() < 1e-2);
    assert_eq!(s_ser.series.thumbnail_png, c_ser.series.thumbnail_png);
    assert_eq!(s_ser.series.sr_text, c_ser.series.sr_text);
    assert_eq!(s_ser.series.searchable_text, c_ser.series.searchable_text);

    for idx in 0..n_slices {
        assert_eq!(s_ser.frames[idx].slice_sort_index, idx as i32);
        assert_eq!(
            s_ser.frames[idx].sop_instance_uid,
            c_ser.frames[idx].sop_instance_uid
        );
        assert_eq!(s_ser.frames[idx].pixel_bytes, c_ser.frames[idx].pixel_bytes);
        if idx + 1 < n_slices {
            let p0 = slice_normal_projection(
                [
                    s_ser.frames[idx].ipp_x,
                    s_ser.frames[idx].ipp_y,
                    s_ser.frames[idx].ipp_z,
                ],
                s_ser.frames[idx].iop,
            );
            let p1 = slice_normal_projection(
                [
                    s_ser.frames[idx + 1].ipp_x,
                    s_ser.frames[idx + 1].ipp_y,
                    s_ser.frames[idx + 1].ipp_z,
                ],
                s_ser.frames[idx + 1].iop,
            );
            assert!(p1 > p0, "expected strictly increasing normal projection");
        }
    }
}

#[hegel::test]
fn pbt_render_thumbnail_png_never_panics_and_emits_valid_png(tc: TestCase) {
    let valid_mode = tc.draw(gs::booleans());
    let (rows, cols, spp, bits, pixel_bytes) = if valid_mode {
        let r = tc.draw(gs::integers::<i32>().min_value(1).max_value(16));
        let c = tc.draw(gs::integers::<i32>().min_value(1).max_value(16));
        let s = tc.draw(gs::integers::<i32>().min_value(1).max_value(3));
        let b = tc.draw(gs::sampled_from(&[8i32, 16, 32]));
        let need = (r as usize) * (c as usize) * (s as usize) * (b as usize).div_ceil(8);
        let seed_bytes = tc.draw(gs::binary().min_size(1).max_size(32));
        let mut buf = Vec::with_capacity(need);
        for i in 0..need {
            buf.push(seed_bytes[i % seed_bytes.len()]);
        }
        (r, c, s, b, buf)
    } else {
        let r = tc.draw(gs::integers::<i32>().min_value(-2).max_value(20));
        let c = tc.draw(gs::integers::<i32>().min_value(-2).max_value(20));
        let s = tc.draw(gs::integers::<i32>().min_value(0).max_value(3));
        let b = tc.draw(gs::sampled_from(&[-8i32, 0, 8, 16, 24, 32, 64]));
        let buf = tc.draw(gs::binary().max_size(512));
        (r, c, s, b, buf)
    };

    let pixel_rep = tc.draw(gs::integers::<i32>().min_value(0).max_value(1));
    let rescale_slope = tc.draw(gs::floats::<f64>());
    let rescale_intercept = tc.draw(gs::floats::<f64>());
    let window_center = tc.draw(gs::floats::<f64>());
    let window_width = tc.draw(gs::floats::<f64>());

    let frame = FrameRecord {
        study_instance_uid: "1.2.3".to_string(),
        series_instance_uid: "1.2.3.1".to_string(),
        sop_instance_uid: "1.2.3.1.1".to_string(),
        sop_class_uid: uids::CT_IMAGE_STORAGE.to_string(),
        instance_number: 1,
        frame_number: 1,
        slice_sort_index: 0,
        rows,
        columns: cols,
        samples_per_pixel: spp,
        bits_allocated: bits,
        bits_stored: bits.max(1),
        high_bit: (bits - 1).max(0),
        pixel_representation: pixel_rep,
        photometric_interpretation: "MONOCHROME2".to_string(),
        transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
        rescale_slope,
        rescale_intercept,
        window_center,
        window_width,
        slice_location: 0.0,
        slice_thickness: 1.0,
        pixel_spacing_row_mm: 1.0,
        pixel_spacing_col_mm: 1.0,
        ipp_x: 0.0,
        ipp_y: 0.0,
        ipp_z: 0.0,
        iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
        dicom_json_header: "{}".to_string(),
        frame_embedding: None,
        pixel_bytes,
        embedding_model: None,
    };

    let res = render_thumbnail_png(&frame).expect("thumbnail encoding must not error");
    if valid_mode {
        assert!(res.is_some(), "valid frame dimensions must emit PNG");
    }
    if let Some(png_bytes) = res {
        let decoder = png::Decoder::new(Cursor::new(&png_bytes));
        let reader = decoder.read_info().expect("valid PNG header");
        let info = reader.info();
        assert_eq!(info.width, 128);
        assert_eq!(info.height, 128);
        assert_eq!(info.color_type, png::ColorType::Grayscale);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
    }
}

#[hegel::test_helper]
fn gen_sr_node(
    tc: &TestCase,
    depth: usize,
    leaves: &mut Vec<(String, String)>,
) -> InMemDicomObject {
    let concept = tc.draw(gs::from_regex(r"Concept_[A-Za-z0-9]{2,10}"));
    let value = tc.draw(gs::from_regex(r"Val_[A-Za-z0-9]{2,12}"));
    leaves.push((concept.clone(), value.clone()));

    let mut children = Vec::new();
    if depth > 0 {
        let count = tc.draw(gs::integers::<usize>().min_value(0).max_value(3));
        for _ in 0..count {
            children.push(gen_sr_node(tc, depth - 1, leaves));
        }
    }
    make_sr_item(&concept, &value, children)
}

#[hegel::test]
fn pbt_sr_recursive_extraction_preserves_all_leaves(tc: TestCase) {
    let depth = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));
    let top_count = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));
    let mut expected_leaves = Vec::new();
    let mut top_items = Vec::new();
    for _ in 0..top_count {
        top_items.push(gen_sr_node(&tc, depth, &mut expected_leaves));
    }

    let mut root = InMemDicomObject::new_empty();
    root.put_element(DataElement::new(
        tags::CONTENT_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(top_items, Length::UNDEFINED),
    ));

    let text = extract_sr_text(&root);
    for (concept, value) in &expected_leaves {
        let line = format!("{concept}: {value}");
        assert!(
            text.contains(&line),
            "expected extracted SR text to contain {line:?}, got:\n{text}"
        );
    }
}

#[test]
fn pbt_lance_blob_range_oracle_and_merge_idempotency() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let tmp = TempDir::new().unwrap();
    let store = DicomLanceStore::new(tmp.path());

    let study_uid = "1.2.826.0.1.3680043.10.5432.8801";
    let series_uid = "1.2.826.0.1.3680043.10.5432.8801.1";
    // 64x64x2 = 8192 bytes (> 4096 inline threshold -> Packed Blob V2)
    let raw_slices: Vec<Bytes> = (0..3)
        .map(|k| {
            build_test_ct_dcm(SyntheticCtSlice {
                study_uid,
                series_uid,
                sop_uid: &format!("{series_uid}.{}", k + 1),
                instance_number: k + 1,
                dim: 64,
                ipp: [0.0, 0.0, k as f64 * 2.5],
                iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                fill_val: 1200 + (k as u16) * 100,
            })
        })
        .collect();

    let canonical = parse_dicom_instances(&raw_slices).unwrap();
    let expected_pixels: Vec<Vec<u8>> = canonical[0]
        .frames
        .iter()
        .map(|f| f.pixel_bytes.clone())
        .collect();
    assert_eq!(expected_pixels[0].len(), 8192);

    rt.block_on(store.ingest(&canonical)).unwrap();

    hegel::Hegel::new(|tc: TestCase| {
        let slice_idx = tc.draw(gs::integers::<usize>().min_value(0).max_value(2));
        let sop_uid = format!("{series_uid}.{}", slice_idx + 1);
        let full = &expected_pixels[slice_idx];
        let total = full.len() as u64;

        let start = tc.draw(hegel::one_of!(
            gs::integers::<u64>().min_value(0).max_value(total + 64),
            gs::sampled_from(vec![0u64, total.saturating_sub(1), total]),
        ));
        let end = tc.draw(hegel::one_of!(
            gs::integers::<u64>().min_value(0).max_value(total + 64),
            gs::sampled_from(vec![0u64, total.saturating_sub(1), total, u64::MAX]),
        ));

        let mut headers = HeaderMap::new();
        headers.insert(
            RANGE,
            HeaderValue::from_str(&format!("bytes={start}-{end}")).unwrap(),
        );
        let byte_range = parse_range_header(&headers);

        let payloads = rt
            .block_on(store.read_frame_blobs(
                study_uid,
                series_uid,
                &sop_uid,
                &[1],
                byte_range.clone(),
            ))
            .unwrap();
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0].blob_kind, "Packed");
        assert_eq!(payloads[0].total_blob_size, total);

        match byte_range {
            None => assert_eq!(payloads[0].bytes, *full),
            Some(r) => {
                let s = r.start.min(total) as usize;
                let e = r.end.min(total) as usize;
                let expected_slice = if s >= e { &[][..] } else { &full[s..e] };
                assert_eq!(payloads[0].bytes.as_slice(), expected_slice);
            }
        }

        // Re-ingest a random non-empty permutation subset and check MergeInsert idempotency
        let subset = tc.draw(gs::subsequences(&[0usize, 1, 2]).min_size(1));
        let perm = tc.draw(gs::permutations(subset));
        let subset_bytes: Vec<Bytes> = perm.iter().map(|&i| raw_slices[i].clone()).collect();
        let re_parsed = parse_dicom_instances(&subset_bytes).unwrap();
        rt.block_on(store.ingest(&re_parsed)).unwrap();

        let stats = rt.block_on(store.get_stats()).unwrap();
        assert_eq!(stats.series_dataset.row_count, 1);
        assert_eq!(stats.frames_dataset.row_count, 3);
        assert_eq!(stats.blob_v2_kind_sample.as_deref(), Some("Packed"));

        let hits = rt
            .block_on(store.search_series(Some("Helical"), Some("CT"), None, 10))
            .unwrap();
        assert_eq!(hits.len(), 1);

        // All 3 original frame pixel blobs remain byte-exact after subset upsert
        for (idx, expected_full) in expected_pixels.iter().enumerate() {
            let check_sop = format!("{series_uid}.{}", idx + 1);
            let check_payload = rt
                .block_on(store.read_frame_blobs(study_uid, series_uid, &check_sop, &[1], None))
                .unwrap();
            assert_eq!(check_payload[0].bytes, *expected_full);
        }
    })
    .settings(Settings::new().test_cases(15))
    .run();
}

fn l2_norm(vec: &[f32]) -> f32 {
    vec.iter()
        .map(|&v| f64::from(v) * f64::from(v))
        .sum::<f64>()
        .sqrt() as f32
}

#[test]
fn pbt_local_embedder_unit_norm_and_determinism() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let embedder = LocalMultimodalEmbedder;

    hegel::Hegel::new(|tc: TestCase| {
        let query = tc.draw(gs::text().max_size(128));
        let v1 = rt.block_on(embedder.embed_text(&query)).unwrap();
        let v2 = rt.block_on(embedder.embed_text(&query)).unwrap();
        assert_eq!(v1.len(), EMBEDDING_DIM as usize);
        assert_eq!(v1, v2);
        assert!(v1.iter().all(|v| v.is_finite()));
        assert!(
            (l2_norm(&v1) - 1.0).abs() < 1e-4,
            "embed_text norm was {}",
            l2_norm(&v1)
        );

        let valid_mode = tc.draw(gs::booleans());
        let (rows, cols, bits, pixel_bytes) = if valid_mode {
            let r = tc.draw(gs::integers::<i32>().min_value(1).max_value(16));
            let c = tc.draw(gs::integers::<i32>().min_value(1).max_value(16));
            let b = tc.draw(gs::sampled_from(&[8i32, 16, 32]));
            let need = (r as usize) * (c as usize) * (b as usize).div_ceil(8);
            let seed = tc.draw(gs::binary().min_size(1).max_size(32));
            let mut buf = Vec::with_capacity(need);
            for i in 0..need {
                buf.push(seed[i % seed.len()]);
            }
            (r, c, b, buf)
        } else {
            let r = tc.draw(gs::integers::<i32>().min_value(-2).max_value(16));
            let c = tc.draw(gs::integers::<i32>().min_value(-2).max_value(16));
            let b = tc.draw(gs::sampled_from(&[0i32, 8, 16, 24, 32]));
            let buf = tc.draw(gs::binary().max_size(128));
            (r, c, b, buf)
        };

        let frame = FrameRecord {
            study_instance_uid: "1.2.3".to_string(),
            series_instance_uid: "1.2.3.1".to_string(),
            sop_instance_uid: "1.2.3.1.1".to_string(),
            sop_class_uid: uids::CT_IMAGE_STORAGE.to_string(),
            instance_number: 1,
            frame_number: 1,
            slice_sort_index: 0,
            rows,
            columns: cols,
            samples_per_pixel: 1,
            bits_allocated: bits,
            bits_stored: bits.max(1),
            high_bit: (bits - 1).max(0),
            pixel_representation: tc.draw(gs::integers::<i32>().min_value(0).max_value(1)),
            photometric_interpretation: "MONOCHROME2".to_string(),
            transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
            rescale_slope: tc.draw(gs::floats::<f64>()),
            rescale_intercept: tc.draw(gs::floats::<f64>()),
            window_center: tc.draw(gs::floats::<f64>()),
            window_width: tc.draw(gs::floats::<f64>()),
            slice_location: 0.0,
            slice_thickness: 1.5,
            pixel_spacing_row_mm: 0.75,
            pixel_spacing_col_mm: 0.75,
            ipp_x: 0.0,
            ipp_y: 0.0,
            ipp_z: 0.0,
            iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            dicom_json_header: "{}".to_string(),
            frame_embedding: None,
            pixel_bytes,
            embedding_model: None,
        };

        let f1 = rt.block_on(embedder.embed_frame(&frame, &query)).unwrap();
        let f2 = rt.block_on(embedder.embed_frame(&frame, &query)).unwrap();
        assert_eq!(f1.len(), EMBEDDING_DIM as usize);
        assert_eq!(f1, f2);
        assert!(f1.iter().all(|v| v.is_finite()));
        assert!((l2_norm(&f1) - 1.0).abs() < 1e-4);

        let series = SeriesRecord {
            study_instance_uid: "1.2.3".to_string(),
            series_instance_uid: "1.2.3.1".to_string(),
            patient_id: "PBT".to_string(),
            patient_name: "Hegel".to_string(),
            accession_number: String::new(),
            study_date: String::new(),
            study_description: "Test".to_string(),
            modality: "CT".to_string(),
            body_part_examined: "CHEST".to_string(),
            series_number: 1,
            series_description: query.clone(),
            instance_count: 1,
            frame_count: if valid_mode { 1 } else { 0 },
            rows: rows.max(0),
            columns: cols.max(0),
            spacing_x_mm: 1.0,
            spacing_y_mm: 1.0,
            spacing_z_mm: 1.0,
            window_center_default: 40.0,
            window_width_default: 400.0,
            is_volumetric: false,
            sr_text: query.clone(),
            searchable_text: query,
            series_embedding: None,
            thumbnail_png: None,
            updated_at_micros: 0,
            embedding_model: None,
            cohort_tags: Vec::new(),
            ..Default::default()
        };
        let empty_s = rt.block_on(embedder.embed_series(&series, &[])).unwrap();
        assert_eq!(empty_s.len(), EMBEDDING_DIM as usize);
        assert!(empty_s.iter().all(|v| v.is_finite()));
        assert!((l2_norm(&empty_s) - 1.0).abs() < 1e-4);

        let frame_slice = [frame];
        let s1 = rt
            .block_on(embedder.embed_series(&series, &frame_slice))
            .unwrap();
        assert_eq!(s1.len(), EMBEDDING_DIM as usize);
        assert!(s1.iter().all(|v| v.is_finite()));
        assert!((l2_norm(&s1) - 1.0).abs() < 1e-4);
    })
    .settings(Settings::new().test_cases(35))
    .run();
}

#[hegel::test]
fn pbt_rrf_fusion_monotonicity_and_symmetry(tc: TestCase) {
    let bm25_ids = tc.draw(gs::vecs(gs::from_regex(r"doc_[a-h]")).max_size(12));
    let vec_ids = tc.draw(gs::vecs(gs::from_regex(r"doc_[a-h]")).max_size(12));
    let k = tc.draw(hegel::one_of!(
        gs::floats::<f32>().min_value(1.0).max_value(200.0),
        gs::sampled_from(vec![0.0f32, -10.0, f32::NAN, f32::INFINITY]),
    ));

    let fused_ab = rrf_fuse(&bm25_ids, &vec_ids, k);
    let fused_ba = rrf_fuse(&vec_ids, &bm25_ids, k);

    // Exact symmetry and deterministic tie-breaking
    assert_eq!(fused_ab, fused_ba);

    for win in fused_ab.windows(2) {
        let (id_a, sc_a) = &win[0];
        let (id_b, sc_b) = &win[1];
        assert!(sc_a.is_finite() && *sc_a > 0.0);
        assert!(sc_b.is_finite() && *sc_b > 0.0);
        assert!(
            *sc_a > *sc_b || ((*sc_a - *sc_b).abs() == 0.0 && id_a < id_b),
            "expected descending score / ascending ID ordering: {:?} vs {:?}",
            win[0],
            win[1]
        );
    }

    // Document appearing at rank 1 in both lists strictly outranks document at rank 1 in one list
    let list_a = vec!["shared".to_string(), "only_a".to_string()];
    let list_b = vec!["only_b".to_string(), "shared".to_string()];
    let mono = rrf_fuse(&list_a, &list_b, 60.0);
    assert_eq!(mono[0].0, "shared");
    assert!(mono[0].1 > mono[1].1);
}

#[hegel::test]
fn pbt_storage_root_uri_normalization(tc: TestCase) {
    let scheme = tc.draw(gs::sampled_from(&["shared-memory", "memory", "file"]));
    let authority = tc.draw(gs::from_regex(r"[a-z0-9-]{2,14}"));
    let prefix = tc.draw(gs::from_regex(r"[a-z0-9_-]{1,12}"));
    let slashes = tc.draw(gs::integers::<usize>().min_value(0).max_value(5));
    let tail = "/".repeat(slashes);

    if scheme == "file" {
        let uri = format!("file:///tmp/{authority}/{prefix}{tail}");
        let root = parse_storage_root(&uri).unwrap();
        assert!(!root.is_remote());
        assert!(root.local_path().is_some());
        assert!(root.series_uri().ends_with("/lance/dicom_series.lance"));
    } else {
        let uri = format!("{scheme}://{authority}/{prefix}{tail}");
        let root = parse_storage_root(&uri).unwrap();
        assert!(root.is_remote());
        assert!(root.local_path().is_none());
        let s_uri = root.series_uri();
        let f_uri = root.frames_uri();
        assert!(
            !s_uri.contains("//lance/"),
            "unexpected //lance/ in {s_uri}"
        );
        assert!(
            !f_uri.contains("//lance/"),
            "unexpected //lance/ in {f_uri}"
        );
        assert!(s_uri.ends_with("/lance/dicom_series.lance"));
        assert!(f_uri.ends_with("/lance/dicom_frames.lance"));
    }

    let local_raw = format!("/tmp/{authority}/{prefix}{tail}");
    let local_root = parse_storage_root(&local_raw).unwrap();
    assert!(!local_root.is_remote());
    assert!(local_root.local_path().is_some());

    assert!(parse_storage_root("").is_err());
    assert!(parse_storage_root("   ").is_err());
    assert!(parse_storage_root("shared-memory:///leading-slash").is_err());
}

#[hegel::test]
fn pbt_wado_accept_negotiation_never_panics_and_honors_q_values(tc: TestCase) {
    // Cornerstone3D exact Accept header resolves to Explicit VR Little Endian
    let cs = negotiate_wado_accept(Some(
        "multipart/related; type=application/octet-stream; transfer-syntax=*",
    ))
    .unwrap();
    assert_eq!(cs.syntax, NegotiatedTransferSyntax::ExplicitVrLittleEndian);

    // Higher quality weight selects RLE over Explicit VR LE regardless of order
    let prefer_rle = format!(
        "multipart/related; type=\"application/octet-stream\"; transfer-syntax={TS_EXPLICIT_VR_LE}; q=0.4, \
         multipart/related; type=\"image/dicom-rle\"; transfer-syntax={TS_RLE_LOSSLESS}; q=0.9"
    );
    assert_eq!(
        negotiate_wado_accept(Some(&prefer_rle)).unwrap().syntax,
        NegotiatedTransferSyntax::RleLossless
    );

    let prefer_deflate = format!(
        "multipart/related; type=\"application/octet-stream\"; transfer-syntax={TS_DEFLATED_IMAGE_FRAME}; q=0.95, \
         multipart/related; type=\"application/octet-stream\"; transfer-syntax={TS_IMPLICIT_VR_LE}; q=0.5"
    );
    assert_eq!(
        negotiate_wado_accept(Some(&prefer_deflate)).unwrap().syntax,
        NegotiatedTransferSyntax::DeflatedImageFrame
    );

    // Unsupported transfer syntax with no fallback yields Err -> 406
    let unsupported_uid = tc.draw(gs::from_regex(
        r"1\.2\.840\.10008\.1\.2\.4\.(90|91|100|201)",
    ));
    let strict_unsupported = format!(
        "multipart/related; type=\"application/octet-stream\"; transfer-syntax={unsupported_uid}"
    );
    assert!(negotiate_wado_accept(Some(&strict_unsupported)).is_err());

    // Arbitrary strings must never panic
    let arb = tc.draw(gs::text().max_size(160));
    let _ = negotiate_wado_accept(Some(&arb));
}

#[hegel::test(test_cases = 25)]
fn pbt_rle_lossless_encode_decode_round_trip(tc: TestCase) {
    let rows = tc.draw(gs::integers::<usize>().min_value(2).max_value(24));
    let cols = tc.draw(gs::integers::<usize>().min_value(2).max_value(24));
    let spp = tc.draw(gs::sampled_from(&[1usize, 3]));
    let bits = tc.draw(gs::sampled_from(&[8usize, 16]));
    let bytes_per_sample = bits / 8;
    let total_bytes = rows * cols * spp * bytes_per_sample;
    let seed = tc.draw(gs::binary().min_size(1).max_size(48));

    let mut raw_pixels = Vec::with_capacity(total_bytes);
    for i in 0..total_bytes {
        // Mix repeated runs and gradients to exercise both PackBits replicate and literal runs
        let v = if i % 7 < 3 {
            seed[0]
        } else {
            seed[i % seed.len()]
        };
        raw_pixels.push(v);
    }

    let encoded_fragment = encode_rle_lossless_frame(&raw_pixels, rows, cols, spp, bits).unwrap();
    assert_eq!(encoded_fragment.len() % 2, 0);

    let mut obj = InMemDicomObject::new_empty();
    let study_uid = "1.2.826.0.1.3680043.10.5432.9100";
    let series_uid = "1.2.826.0.1.3680043.10.5432.9100.1";
    let sop_uid = "1.2.826.0.1.3680043.10.5432.9100.1.1";
    put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
    put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
    put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop_uid);
    put_str(
        &mut obj,
        tags::SOP_CLASS_UID,
        VR::UI,
        uids::CT_IMAGE_STORAGE,
    );
    put_str(&mut obj, tags::MODALITY, VR::CS, "OT");
    put_u16(&mut obj, tags::ROWS, rows as u16);
    put_u16(&mut obj, tags::COLUMNS, cols as u16);
    put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, spp as u16);
    put_u16(&mut obj, tags::PLANAR_CONFIGURATION, 0);
    put_str(
        &mut obj,
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        if spp == 3 { "RGB" } else { "MONOCHROME2" },
    );
    put_u16(&mut obj, tags::BITS_ALLOCATED, bits as u16);
    put_u16(&mut obj, tags::BITS_STORED, bits as u16);
    put_u16(&mut obj, tags::HIGH_BIT, (bits - 1) as u16);
    put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
    obj.put_element(DataElement::new_with_len(
        tags::PIXEL_DATA,
        VR::OB,
        Length::UNDEFINED,
        PixelFragmentSequence::new(vec![], vec![encoded_fragment]),
    ));

    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::RLE_LOSSLESS)
                .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(sop_uid),
        )
        .unwrap();
    let mut dcm_bytes = Vec::new();
    file_obj.write_all(&mut dcm_bytes).unwrap();

    let parsed = parse_dicom_instances(&[Bytes::from(dcm_bytes)]).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].frames.len(), 1);
    assert_eq!(parsed[0].frames[0].pixel_bytes, raw_pixels);
}

#[hegel::test(test_cases = 20)]
fn pbt_enhanced_multiframe_functional_groups_oblique_sorting(tc: TestCase) {
    let n_frames = tc.draw(gs::integers::<usize>().min_value(3).max_value(7));
    let dt = tc.draw(gs::floats::<f64>().min_value(0.5).max_value(6.0));
    let alpha = tc.draw(gs::floats::<f64>().min_value(-1.0).max_value(1.0));
    let (sa, ca) = alpha.sin_cos();
    // Orthonormal oblique orientation
    let iop = [1.0, 0.0, 0.0, 0.0, ca, sa];
    let nx = 0.0;
    let ny = -sa;
    let nz = ca;

    let perm = tc.draw(gs::permutations((0..n_frames).collect::<Vec<_>>()));

    let study_uid = "1.2.826.0.1.3680043.10.5432.9200";
    let series_uid = "1.2.826.0.1.3680043.10.5432.9200.1";
    let sop_uid = "1.2.826.0.1.3680043.10.5432.9200.1.1";

    let mut obj = InMemDicomObject::new_empty();
    put_str(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, study_uid);
    put_str(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, series_uid);
    put_str(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, sop_uid);
    put_str(
        &mut obj,
        tags::SOP_CLASS_UID,
        VR::UI,
        uids::ENHANCED_CT_IMAGE_STORAGE,
    );
    put_str(&mut obj, tags::MODALITY, VR::CS, "CT");
    put_u16(&mut obj, tags::ROWS, 8);
    put_u16(&mut obj, tags::COLUMNS, 8);
    put_u16(&mut obj, tags::SAMPLES_PER_PIXEL, 1);
    put_str(
        &mut obj,
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        "MONOCHROME2",
    );
    put_u16(&mut obj, tags::BITS_ALLOCATED, 16);
    put_u16(&mut obj, tags::BITS_STORED, 12);
    put_u16(&mut obj, tags::HIGH_BIT, 11);
    put_u16(&mut obj, tags::PIXEL_REPRESENTATION, 0);
    put_str(
        &mut obj,
        tags::NUMBER_OF_FRAMES,
        VR::IS,
        &n_frames.to_string(),
    );

    let mut shared = InMemDicomObject::new_empty();
    let mut orient = InMemDicomObject::new_empty();
    put_str(
        &mut orient,
        tags::IMAGE_ORIENTATION_PATIENT,
        VR::DS,
        &format!(
            "{:.6}\\{:.6}\\{:.6}\\{:.6}\\{:.6}\\{:.6}",
            iop[0], iop[1], iop[2], iop[3], iop[4], iop[5]
        ),
    );
    shared.put_element(DataElement::new(
        tags::PLANE_ORIENTATION_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![orient], Length::UNDEFINED),
    ));
    let mut measures = InMemDicomObject::new_empty();
    put_str(&mut measures, tags::PIXEL_SPACING, VR::DS, "0.8\\0.8");
    put_str(
        &mut measures,
        tags::SLICE_THICKNESS,
        VR::DS,
        &format!("{dt:.4}"),
    );
    shared.put_element(DataElement::new(
        tags::PIXEL_MEASURES_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![measures], Length::UNDEFINED),
    ));
    let mut xform = InMemDicomObject::new_empty();
    put_str(&mut xform, tags::RESCALE_INTERCEPT, VR::DS, "-1024");
    put_str(&mut xform, tags::RESCALE_SLOPE, VR::DS, "1");
    shared.put_element(DataElement::new(
        tags::PIXEL_VALUE_TRANSFORMATION_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![xform], Length::UNDEFINED),
    ));
    obj.put_element(DataElement::new(
        tags::SHARED_FUNCTIONAL_GROUPS_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![shared], Length::UNDEFINED),
    ));

    let mut pf_items = Vec::with_capacity(n_frames);
    let mut raw_pixels = Vec::with_capacity(n_frames * 8 * 8 * 2);
    for &k in &perm {
        let t = k as f64 * dt;
        let ipp = [10.0 + t * nx, 20.0 + t * ny, 30.0 + t * nz];
        let mut fg = InMemDicomObject::new_empty();
        let mut ppos = InMemDicomObject::new_empty();
        put_str(
            &mut ppos,
            tags::IMAGE_POSITION_PATIENT,
            VR::DS,
            &format!("{:.6}\\{:.6}\\{:.6}", ipp[0], ipp[1], ipp[2]),
        );
        fg.put_element(DataElement::new(
            tags::PLANE_POSITION_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![ppos], Length::UNDEFINED),
        ));
        let mut voi = InMemDicomObject::new_empty();
        put_str(
            &mut voi,
            tags::WINDOW_CENTER,
            VR::DS,
            &(-500 + (k as i32) * 10).to_string(),
        );
        put_str(&mut voi, tags::WINDOW_WIDTH, VR::DS, "1400");
        fg.put_element(DataElement::new(
            tags::FRAME_VOILUT_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![voi], Length::UNDEFINED),
        ));
        pf_items.push(fg);

        let val = 500u16 + (k as u16) * 17;
        for _ in 0..64 {
            raw_pixels.extend_from_slice(&val.to_le_bytes());
        }
    }

    obj.put_element(DataElement::new(
        tags::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(pf_items, Length::UNDEFINED),
    ));
    obj.put_element(DataElement::new(
        tags::PIXEL_DATA,
        VR::OW,
        PrimitiveValue::from(raw_pixels),
    ));

    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(uids::ENHANCED_CT_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(sop_uid),
        )
        .unwrap();
    let mut dcm_bytes = Vec::new();
    file_obj.write_all(&mut dcm_bytes).unwrap();

    let parsed = parse_dicom_instances(&[Bytes::from(dcm_bytes)]).unwrap();
    assert_eq!(parsed.len(), 1);
    let ser = &parsed[0];
    assert!(ser.series.is_volumetric);
    assert!((ser.series.spacing_z_mm - dt).abs() < 1e-2);
    assert!((ser.series.spacing_x_mm - 0.8).abs() < 1e-6);
    assert_eq!(ser.frames.len(), n_frames);

    for (sorted_idx, frame) in ser.frames.iter().enumerate() {
        assert_eq!(frame.slice_sort_index, sorted_idx as i32);
        assert_eq!(frame.rescale_intercept, -1024.0);
        assert!((frame.window_center - (-500.0 + (sorted_idx as f64) * 10.0)).abs() < 1e-6);
        let expected_v = (500u16 + (sorted_idx as u16) * 17).to_le_bytes();
        assert_eq!(&frame.pixel_bytes[..2], &expected_v);
    }
}

#[hegel::test]
fn pbt_seg_bitpack_and_cielab_round_trip(tc: TestCase) {
    let rows = tc.draw(gs::integers::<usize>().min_value(1).max_value(19));
    let cols = tc.draw(gs::integers::<usize>().min_value(1).max_value(19));
    let n_frames = tc.draw(gs::integers::<usize>().min_value(1).max_value(6));

    let total_bits = rows * cols * n_frames;
    let bools = tc.draw(
        gs::vecs(gs::booleans())
            .min_size(total_bits)
            .max_size(total_bits),
    );
    let mut packed = vec![0u8; total_bits.div_ceil(8)];
    for (idx, &bit) in bools.iter().enumerate() {
        if bit {
            packed[idx / 8] |= 1u8 << (idx % 8);
        }
    }

    let unpacked = unpack_bitpacked_frames(&packed, rows, cols, n_frames).unwrap();
    assert_eq!(unpacked.len(), n_frames);
    let frame_pixels = rows * cols;
    for (f_idx, frame) in unpacked.iter().enumerate() {
        assert_eq!(frame.len(), frame_pixels);
        for (px_idx, &px) in frame.iter().enumerate() {
            let expected = if bools[f_idx * frame_pixels + px_idx] {
                255
            } else {
                0
            };
            assert_eq!(px, expected);
        }
    }

    // Truncated buffer rejected cleanly
    if !packed.is_empty() {
        assert!(
            unpack_bitpacked_frames(&packed[..packed.len() - 1], rows, cols, n_frames).is_err()
        );
    }

    let r = tc.draw(gs::integers::<u8>());
    let g = tc.draw(gs::integers::<u8>());
    let b = tc.draw(gs::integers::<u8>());
    let lab = rgb_to_dicom_cielab(r, g, b);
    let [r2, g2, b2] = dicom_cielab_to_rgb(lab[0], lab[1], lab[2]);
    assert!((i16::from(r) - i16::from(r2)).abs() <= 3);
    assert!((i16::from(g) - i16::from(g2)).abs() <= 3);
    assert!((i16::from(b) - i16::from(b2)).abs() <= 3);
}

#[hegel::test]
fn pbt_deid_uid_determinism_validity_and_salt_isolation(tc: TestCase) {
    let uid1 = tc.draw(gs::from_regex(
        r"1\.2\.[1-9][0-9]{0,7}(\.[1-9][0-9]{0,7}){2,4}",
    ));
    let uid2 = tc.draw(gs::from_regex(
        r"1\.2\.[1-9][0-9]{0,7}(\.[1-9][0-9]{0,7}){2,4}",
    ));
    tc.assume(uid1 != uid2);

    let salt1 = tc.draw(gs::from_regex(r"[A-Za-z0-9_-]{4,24}"));
    let salt2 = tc.draw(gs::from_regex(r"[A-Za-z0-9_-]{4,24}"));
    tc.assume(salt1 != salt2);

    let cfg1 = DeidConfig::enabled_with_salt(&salt1);
    let cfg2 = DeidConfig::enabled_with_salt(&salt2);

    let m1 = cfg1.remap_uid(&uid1);
    let m1_repeat = cfg1.remap_uid(&uid1);
    let m2 = cfg1.remap_uid(&uid2);
    let m1_other_salt = cfg2.remap_uid(&uid1);

    assert_eq!(m1, m1_repeat);
    assert_ne!(m1, uid1);
    assert_ne!(m1, m2);
    assert_ne!(m1, m1_other_salt);
    assert!(m1.starts_with("2.25."));
    assert!(m1.len() <= 64);
    assert!(m1.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
    assert!(m1
        .split('.')
        .all(|part| !part.is_empty() && (part == "0" || !part.starts_with('0'))));

    let year = tc.draw(gs::integers::<u16>().min_value(1950).max_value(2035));
    let month = tc.draw(gs::integers::<u8>().min_value(1).max_value(12));
    let day = tc.draw(gs::integers::<u8>().min_value(1).max_value(28));
    let raw_date = format!("{year:04}{month:02}{day:02}");
    assert_eq!(cfg1.generalize_date(&raw_date), format!("{year:04}0101"));

    let mut no_year = cfg1.clone();
    no_year.keep_study_date_year = false;
    assert_eq!(no_year.generalize_date(&raw_date), "");

    assert_eq!(cfg1.pseudonymize_accession("   "), "");
    assert!(cfg1.pseudonymize_accession("ACC-999").starts_with("ACC-"));
}

#[hegel::test]
fn pbt_deid_preserves_ct_seg_cross_references_and_strips_phi(tc: TestCase) {
    let patient_id = tc.draw(gs::from_regex(r"PID-[A-Z0-9]{4,10}"));
    let patient_name = tc.draw(gs::from_regex(r"[A-Z][a-z]{2,8}\^[A-Z][a-z]{2,8}"));
    let institution = tc.draw(gs::from_regex(r"Clinic [A-Z]{2,6}"));
    let physician = tc.draw(gs::from_regex(r"Dr [A-Z][a-z]{3,10}"));
    let salt = tc.draw(gs::from_regex(r"[A-Za-z0-9]{6,16}"));

    let study_uid = tc.draw(gs::from_regex(
        r"1\.2\.826\.[1-9][0-9]{2,6}\.[1-9][0-9]{1,4}",
    ));
    let ct_series_uid = format!("{study_uid}.1");
    let ct_sop_uid = format!("{ct_series_uid}.1");
    let seg_series_uid = format!("{study_uid}.3");
    let seg_sop_uid = format!("{seg_series_uid}.1");

    let mut ct = InMemDicomObject::new_empty();
    put_str(&mut ct, tags::PATIENT_ID, VR::LO, &patient_id);
    put_str(&mut ct, tags::PATIENT_NAME, VR::PN, &patient_name);
    put_str(&mut ct, tags::INSTITUTION_NAME, VR::LO, &institution);
    put_str(&mut ct, tags::REFERRING_PHYSICIAN_NAME, VR::PN, &physician);
    put_str(&mut ct, tags::PATIENT_BIRTH_DATE, VR::DA, "19740519");
    put_str(&mut ct, tags::STUDY_INSTANCE_UID, VR::UI, &study_uid);
    put_str(&mut ct, tags::SERIES_INSTANCE_UID, VR::UI, &ct_series_uid);
    put_str(&mut ct, tags::SOP_CLASS_UID, VR::UI, uids::CT_IMAGE_STORAGE);
    put_str(&mut ct, tags::SOP_INSTANCE_UID, VR::UI, &ct_sop_uid);
    ct.put_element(DataElement::new(
        Tag(0x0019, 0x1001),
        VR::LO,
        PrimitiveValue::from("PRIVATE-PHI-TOKEN"),
    ));
    let mut ct_file = ct
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
                .media_storage_sop_instance_uid(&ct_sop_uid),
        )
        .unwrap();

    let mut seg = InMemDicomObject::new_empty();
    put_str(&mut seg, tags::PATIENT_ID, VR::LO, &patient_id);
    put_str(&mut seg, tags::PATIENT_NAME, VR::PN, &patient_name);
    put_str(&mut seg, tags::STUDY_INSTANCE_UID, VR::UI, &study_uid);
    put_str(&mut seg, tags::SERIES_INSTANCE_UID, VR::UI, &seg_series_uid);
    put_str(
        &mut seg,
        tags::SOP_CLASS_UID,
        VR::UI,
        uids::SEGMENTATION_STORAGE,
    );
    put_str(&mut seg, tags::SOP_INSTANCE_UID, VR::UI, &seg_sop_uid);
    seg.put_element(DataElement::new(
        Tag(0x0029, 0x0010),
        VR::LO,
        PrimitiveValue::from("PRIVATE-VENDOR-ID"),
    ));
    let mut ref_inst = InMemDicomObject::new_empty();
    put_str(
        &mut ref_inst,
        tags::REFERENCED_SOP_CLASS_UID,
        VR::UI,
        uids::CT_IMAGE_STORAGE,
    );
    put_str(
        &mut ref_inst,
        tags::REFERENCED_SOP_INSTANCE_UID,
        VR::UI,
        &ct_sop_uid,
    );
    let mut ref_series = InMemDicomObject::new_empty();
    put_str(
        &mut ref_series,
        tags::SERIES_INSTANCE_UID,
        VR::UI,
        &ct_series_uid,
    );
    ref_series.put_element(DataElement::new(
        tags::REFERENCED_INSTANCE_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![ref_inst], Length::UNDEFINED),
    ));
    seg.put_element(DataElement::new(
        tags::REFERENCED_SERIES_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(vec![ref_series], Length::UNDEFINED),
    ));
    let mut seg_file = seg
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .media_storage_sop_class_uid(uids::SEGMENTATION_STORAGE)
                .media_storage_sop_instance_uid(&seg_sop_uid),
        )
        .unwrap();

    let cfg = DeidConfig::enabled_with_salt(&salt);
    cfg.deidentify_file_object(&mut ct_file);
    cfg.deidentify_file_object(&mut seg_file);

    let new_ct_pid = ct_file.element(tags::PATIENT_ID).unwrap().to_str().unwrap();
    let new_seg_pid = seg_file
        .element(tags::PATIENT_ID)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(new_ct_pid, new_seg_pid);
    assert_ne!(new_ct_pid.as_ref(), patient_id.as_str());
    assert!(ct_file
        .element_opt(tags::INSTITUTION_NAME)
        .unwrap()
        .is_none());
    assert_eq!(
        ct_file
            .element(tags::REFERRING_PHYSICIAN_NAME)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        ""
    );
    assert_eq!(
        ct_file
            .element(tags::PATIENT_BIRTH_DATE)
            .unwrap()
            .to_str()
            .unwrap()
            .trim(),
        ""
    );
    assert!(ct_file.element_opt(Tag(0x0019, 0x1001)).unwrap().is_none());
    assert!(seg_file.element_opt(Tag(0x0029, 0x0010)).unwrap().is_none());
    assert_eq!(
        ct_file
            .element(tags::PATIENT_IDENTITY_REMOVED)
            .unwrap()
            .to_str()
            .unwrap()
            .as_ref(),
        "YES"
    );
    assert_eq!(
        ct_file
            .element(tags::SOP_CLASS_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches('\0'),
        uids::CT_IMAGE_STORAGE
    );

    // Cross-references remain aligned between CT and SEG
    let ct_new_study = ct_file
        .element(tags::STUDY_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap();
    let seg_new_study = seg_file
        .element(tags::STUDY_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(ct_new_study, seg_new_study);
    assert_ne!(ct_new_study.as_ref(), study_uid.as_str());

    let ct_new_series = ct_file
        .element(tags::SERIES_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap();
    let ct_new_sop = ct_file
        .element(tags::SOP_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(
        seg_file.meta().media_storage_sop_instance_uid,
        seg_file
            .element(tags::SOP_INSTANCE_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .as_ref()
    );

    let rs_items = seg_file
        .element(tags::REFERENCED_SERIES_SEQUENCE)
        .unwrap()
        .items()
        .unwrap();
    let seg_ref_series = rs_items[0]
        .element(tags::SERIES_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(seg_ref_series, ct_new_series);
    let ri_items = rs_items[0]
        .element(tags::REFERENCED_INSTANCE_SEQUENCE)
        .unwrap()
        .items()
        .unwrap();
    let seg_ref_sop = ri_items[0]
        .element(tags::REFERENCED_SOP_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(seg_ref_sop, ct_new_sop);
}

#[hegel::test]
fn pbt_constant_time_token_eq_and_cors_origin_validation(tc: TestCase) {
    let tok1 = tc.draw(gs::text().min_size(1).max_size(64));
    let tok2 = tc.draw(gs::text().min_size(1).max_size(64));

    assert!(constant_time_token_eq(&tok1, &tok1));
    assert_eq!(constant_time_token_eq(&tok1, &tok2), tok1 == tok2);

    let port = tc.draw(gs::integers::<u16>().min_value(1).max_value(65535));
    let scheme = tc.draw(gs::sampled_from(&["http", "https"]));
    let host = tc.draw(gs::from_regex(r"[a-z]{3,10}\.example\.org"));
    let valid_origin = format!("{scheme}://{host}:{port}");
    assert_eq!(parse_cors_origins(&[valid_origin]).unwrap().len(), 1);

    let bad_origin = tc.draw(gs::sampled_from(&[
        "",
        "*",
        "ftp://viewer.example.org",
        "https://viewer.example.org/app",
        "https://user@viewer.example.org",
        "http://:8080",
        "https://bad host.org",
    ]));
    assert!(parse_cors_origins(&[bad_origin.to_string()]).is_err());
}

fn sample_ct_series_summary() -> &'static SeriesSummary {
    static SUMMARY: OnceLock<SeriesSummary> = OnceLock::new();
    SUMMARY.get_or_init(|| {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let tmp = TempDir::new().unwrap();
            let store = DicomLanceStore::new(tmp.path());
            seed_phantoms_into_store(&store).await.unwrap();
            store
                .get_series_summary(CT_STUDY_UID, CT_SERIES_UID)
                .await
                .unwrap()
                .unwrap()
        })
    })
}

#[hegel::test]
fn pbt_tid1500_measurement_sr_round_trip_and_extraction(tc: TestCase) {
    let base = sample_ct_series_summary();
    let suffix = tc.draw(gs::from_regex(r"[A-Za-z0-9]{4,12}"));
    let finding = tc.draw(gs::from_regex(r"[A-Za-z0-9][A-Za-z0-9 ]{4,24}[A-Za-z0-9]"));
    let length_mm = tc.draw(gs::floats::<f64>().min_value(1.5).max_value(180.0));
    let long_axis_mm = tc.draw(gs::floats::<f64>().min_value(2.0).max_value(120.0));
    let short_axis_mm = tc.draw(gs::floats::<f64>().min_value(1.0).max_value(80.0));
    let area_mm2 = tc.draw(gs::floats::<f64>().min_value(4.0).max_value(900.0));
    let mean_hu = tc.draw(gs::floats::<f64>().min_value(-900.0).max_value(1200.0));
    let std_dev_hu = tc.draw(gs::floats::<f64>().min_value(0.5).max_value(200.0));
    let slice_z = tc.draw(gs::floats::<f64>().min_value(-250.0).max_value(250.0));

    let mut parent = base.clone();
    let study_uid = format!(
        "1.2.826.0.1.3680043.10.5432.{}",
        tc.draw(gs::integers::<u32>().min_value(1000).max_value(999999))
    );
    let series_uid = format!(
        "1.2.826.0.1.3680043.10.5432.{}",
        tc.draw(gs::integers::<u32>().min_value(1000000).max_value(9999999))
    );
    let ref_sop = format!(
        "1.2.826.0.1.3680043.10.5432.{}",
        tc.draw(
            gs::integers::<u32>()
                .min_value(10000000)
                .max_value(99999999)
        )
    );
    parent.study_instance_uid = study_uid.clone();
    parent.series_instance_uid = series_uid.clone();
    parent.patient_id = format!("PAT-{suffix}");

    // Validation rejects empty measurements and non-finite metrics
    assert!(build_tid1500_measurement_sr(
        &parent,
        &MeasurementSrRequest {
            series_description: None,
            findings_note: None,
            measurements: vec![],
            deidentify: None,
        },
    )
    .is_err());
    assert!(build_tid1500_measurement_sr(
        &parent,
        &MeasurementSrRequest {
            series_description: None,
            findings_note: None,
            measurements: vec![MeasurementInput {
                tool: MeasurementToolKind::Length,
                label: "Invalid".to_string(),
                sop_instance_uid: Some(ref_sop.clone()),
                frame_number: Some(1),
                slice_z_mm: Some(slice_z),
                length_mm: Some(f64::NAN),
                width_mm: None,
                area_mm2: None,
                mean_hu: None,
                std_dev_hu: None,
                unit: None,
                points_world: vec![],
            }],
            deidentify: None,
        },
    )
    .is_err());

    let l_label = format!("LesionLen-{suffix}");
    let b_label = format!("Recist-{suffix}");
    let r_label = format!("NoduleRoi-{suffix}");
    let sr_desc = format!("TID1500-{suffix}");

    let generated = build_tid1500_measurement_sr(
        &parent,
        &MeasurementSrRequest {
            series_description: Some(sr_desc.clone()),
            findings_note: Some(finding.clone()),
            measurements: vec![
                MeasurementInput {
                    tool: MeasurementToolKind::Length,
                    label: l_label.clone(),
                    sop_instance_uid: Some(ref_sop.clone()),
                    frame_number: Some(1),
                    slice_z_mm: Some(slice_z),
                    length_mm: Some(length_mm),
                    width_mm: None,
                    area_mm2: None,
                    mean_hu: None,
                    std_dev_hu: None,
                    unit: Some("mm".to_string()),
                    points_world: vec![[-10.0, 0.0, slice_z], [10.0, 0.0, slice_z]],
                },
                MeasurementInput {
                    tool: MeasurementToolKind::Bidirectional,
                    label: b_label.clone(),
                    sop_instance_uid: Some(ref_sop.clone()),
                    frame_number: Some(1),
                    slice_z_mm: Some(slice_z),
                    length_mm: Some(long_axis_mm),
                    width_mm: Some(short_axis_mm),
                    area_mm2: None,
                    mean_hu: None,
                    std_dev_hu: None,
                    unit: Some("mm".to_string()),
                    points_world: vec![],
                },
                MeasurementInput {
                    tool: MeasurementToolKind::EllipticalROI,
                    label: r_label.clone(),
                    sop_instance_uid: Some(ref_sop.clone()),
                    frame_number: Some(1),
                    slice_z_mm: Some(slice_z),
                    length_mm: None,
                    width_mm: None,
                    area_mm2: Some(area_mm2),
                    mean_hu: Some(mean_hu),
                    std_dev_hu: Some(std_dev_hu),
                    unit: Some("mm2".to_string()),
                    points_world: vec![],
                },
            ],
            deidentify: None,
        },
    )
    .unwrap();

    assert_eq!(generated.study_instance_uid, study_uid);
    assert_ne!(generated.series_instance_uid, series_uid);
    assert!(generated.series_instance_uid.starts_with("2.25."));
    assert!(generated.sop_instance_uid.starts_with("2.25."));
    assert!(generated.series_instance_uid.len() <= 64);
    assert!(generated.sop_instance_uid.len() <= 64);

    let sr_obj = dicom_object::from_reader(Cursor::new(&generated.dcm_bytes)).unwrap();
    assert_eq!(
        sr_obj
            .element(tags::SOP_CLASS_UID)
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches('\0'),
        uids::COMPREHENSIVE_SR_STORAGE
    );
    assert_eq!(
        sr_obj
            .element(tags::SERIES_DESCRIPTION)
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches('\0'),
        sr_desc
    );

    let root_concept = sr_obj
        .element(tags::CONCEPT_NAME_CODE_SEQUENCE)
        .unwrap()
        .items()
        .unwrap()[0]
        .element(tags::CODE_MEANING)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(
        root_concept.trim_end_matches('\0'),
        "Imaging Measurement Report"
    );

    let parsed = parse_dicom_instances(&[Bytes::from(generated.dcm_bytes)]).unwrap();
    assert_eq!(parsed.len(), 1);
    let rec = &parsed[0].series;
    assert_eq!(rec.modality, "SR");
    assert_eq!(rec.study_instance_uid, study_uid);
    assert_eq!(rec.series_instance_uid, generated.series_instance_uid);
    assert!(rec.searchable_text.contains(&sr_desc));
    assert!(rec.sr_text.contains(finding.trim()));
    assert!(rec.sr_text.contains(&l_label));
    assert!(rec.sr_text.contains(&b_label));
    assert!(rec.sr_text.contains(&r_label));
    assert!(rec.sr_text.contains("Length"));
    assert!(rec.sr_text.contains("Long Axis"));
    assert!(rec.sr_text.contains("Short Axis"));
    assert!(rec.sr_text.contains("Area"));
    assert!(rec.sr_text.contains("Mean"));
    assert!(rec.sr_text.contains("Standard Deviation"));
}

#[hegel::test]
fn pbt_rendered_accept_window_viewport_and_encoding_invariants(tc: TestCase) {
    // 1. Accept header negotiation respects q-weights and never panics on fuzz inputs
    let q_png = tc.draw(gs::floats::<f32>().min_value(0.05).max_value(1.0));
    let q_jpeg = tc.draw(gs::floats::<f32>().min_value(0.05).max_value(1.0));
    let hdr = format!("image/png;q={q_png:.2}, image/jpeg;q={q_jpeg:.2}");
    let negotiated = negotiate_rendered_accept(Some(&hdr), false).unwrap();
    if q_jpeg > q_png + 0.02 {
        assert_eq!(negotiated.format, RenderedImageFormat::Jpeg);
    } else if q_png > q_jpeg + 0.02 {
        assert_eq!(negotiated.format, RenderedImageFormat::Png);
    }
    assert!(negotiate_rendered_accept(Some("image/png;q=0, image/jpeg;q=0"), false).is_err());
    let fuzz_accept = tc.draw(gs::text().max_size(64));
    let _ = negotiate_rendered_accept(Some(&fuzz_accept), tc.draw(gs::booleans()));

    // 2. Window & Viewport parsers accept valid ranges and reject malformed inputs
    let wc = tc.draw(gs::floats::<f64>().min_value(-2000.0).max_value(4000.0));
    let ww = tc.draw(gs::floats::<f64>().min_value(1.0).max_value(6000.0));
    let func_name = tc.draw(gs::sampled_from(&["LINEAR", "LINEAR_EXACT", "SIGMOID"]));
    let parsed_w = parse_window_param(&format!("{wc:.2},{ww:.2},{func_name}")).unwrap();
    assert_eq!(
        parsed_w.function,
        match func_name {
            "LINEAR_EXACT" => VoiLutFunction::LinearExact,
            "SIGMOID" => VoiLutFunction::Sigmoid,
            _ => VoiLutFunction::Linear,
        }
    );
    assert!(parse_window_param("40,0,LINEAR").is_err());
    assert!(parse_window_param("40,-5,SIGMOID").is_err());

    let vw = tc.draw(gs::integers::<u32>().min_value(8).max_value(256));
    let vh = tc.draw(gs::integers::<u32>().min_value(8).max_value(256));
    let vp = parse_viewport_param(&format!("{vw},{vh}")).unwrap();
    assert_eq!((vp.width, vp.height), (vw, vh));
    assert!(parse_viewport_param("0,128").is_err());
    assert!(parse_viewport_param("5000,128").is_err());

    // 3. Rendering arbitrary monochrome dimensions produces valid PNG/JPEG with bounded viewport dims
    let cols = tc.draw(gs::integers::<i32>().min_value(8).max_value(48));
    let rows = tc.draw(gs::integers::<i32>().min_value(8).max_value(48));
    let mono1 = tc.draw(gs::booleans());
    let n_px = (cols * rows) as usize;
    let mut raw = Vec::with_capacity(n_px * 2);
    for i in 0..n_px {
        let val = ((i * 53) % 3000) as u16;
        raw.extend_from_slice(&val.to_le_bytes());
    }
    let frame = RenderFrameInput {
        rows,
        columns: cols,
        samples_per_pixel: 1,
        bits_allocated: 16,
        pixel_representation: 0,
        photometric_interpretation: if mono1 {
            "MONOCHROME1".to_string()
        } else {
            "MONOCHROME2".to_string()
        },
        rescale_slope: 1.0,
        rescale_intercept: -1024.0,
        window_center: wc,
        window_width: ww,
        bytes: raw,
    };
    let opts = RenderOptions {
        window: Some(parsed_w),
        viewport: Some(vp),
        quality: 80,
    };
    let png_bytes = render_frame_image(&frame, RenderedImageFormat::Png, &opts).unwrap();
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let out_w = u32::from_be_bytes(png_bytes[16..20].try_into().unwrap());
    let out_h = u32::from_be_bytes(png_bytes[20..24].try_into().unwrap());
    assert!(out_w >= 1 && out_w <= vw && out_h >= 1 && out_h <= vh);

    let jpeg_bytes = render_frame_image(&frame, RenderedImageFormat::Jpeg, &opts).unwrap();
    assert!(jpeg_bytes.starts_with(&[0xff, 0xd8]));
    assert!(jpeg_bytes.ends_with(&[0xff, 0xd9]));
}

#[hegel::test(test_cases = 25)]
fn pbt_dimse_pdu_and_command_round_trip(tc: TestCase) {
    let calling_ae = tc.draw(gs::from_regex(r"[A-Z0-9_]{1,16}"));
    let called_ae = tc.draw(gs::from_regex(r"[A-Z0-9_]{1,16}"));
    let max_pdu = tc.draw(gs::integers::<u32>().min_value(4096).max_value(131_072));
    let sop_class = tc.draw(gs::sampled_from(&[
        "1.2.840.10008.5.1.4.1.1.2",
        "1.2.840.10008.5.1.4.1.1.4",
        "1.2.840.10008.1.1",
    ]));
    let sop_inst = tc.draw(gs::from_regex(
        r"1\.2\.826\.0\.1\.3680043\.[1-9][0-9]{2,6}\.[1-9][0-9]{0,3}",
    ));
    let ts_uid = tc.draw(gs::sampled_from(&[
        "1.2.840.10008.1.2.1",
        "1.2.840.10008.1.2",
        "1.2.840.10008.1.2.5",
    ]));

    let roles = vec![RoleSelection {
        sop_class_uid: sop_class.to_string(),
        scu_role: 0,
        scp_role: 1,
    }];
    let rq = AssociateRq {
        protocol_version: 1,
        called_ae: called_ae.clone(),
        calling_ae: calling_ae.clone(),
        application_context: APPLICATION_CONTEXT_UID.to_string(),
        presentation_contexts: vec![ProposedContext {
            id: 1,
            abstract_syntax: sop_class.to_string(),
            transfer_syntaxes: vec![ts_uid.to_string()],
        }],
        max_pdu_length: max_pdu,
        impl_class_uid: Some("1.2.826.0.1.3680043.10.5432.1".to_string()),
        impl_version_name: Some("PBT050".to_string()),
        role_selections: roles.clone(),
    };
    let rq_wire = encode_associate_rq(&rq).unwrap();
    assert_eq!(parse_associate_rq(&rq_wire).unwrap(), rq);

    let ac = AssociateAc {
        protocol_version: 1,
        called_ae,
        calling_ae,
        application_context: APPLICATION_CONTEXT_UID.to_string(),
        presentation_contexts: vec![AcceptedContext {
            id: 1,
            result: 0,
            transfer_syntax: Some(ts_uid.to_string()),
        }],
        max_pdu_length: max_pdu,
        impl_class_uid: Some("1.2.826.0.1.3680043.10.5432.1".to_string()),
        impl_version_name: Some("PBT050".to_string()),
        role_selections: roles,
    };
    let ac_wire = encode_associate_ac(&ac).unwrap();
    assert_eq!(parse_associate_ac(&ac_wire).unwrap(), ac);

    let cmd = DimseCommand {
        affected_sop_class_uid: sop_class.to_string(),
        command_field: CMD_C_STORE_RQ,
        message_id: Some(tc.draw(gs::integers::<u16>().min_value(1).max_value(65000))),
        message_id_being_responded_to: None,
        move_destination: None,
        priority: Some(0),
        data_set_type: DIMSE_DATASET_PRESENT,
        status: None,
        affected_sop_instance_uid: Some(sop_inst.clone()),
        number_of_remaining_subops: None,
        number_of_completed_subops: None,
        number_of_failed_subops: None,
        number_of_warning_subops: None,
        ..DimseCommand::default()
    };
    let cmd_wire = encode_dimse_command(&cmd);
    assert_eq!(parse_dimse_command(&cmd_wire).unwrap(), cmd);

    let sub_cmd = DimseCommand {
        affected_sop_class_uid: sop_class.to_string(),
        command_field: CMD_C_GET_RSP,
        message_id: None,
        message_id_being_responded_to: Some(7),
        move_destination: None,
        priority: None,
        data_set_type: DIMSE_NO_DATASET,
        status: Some(DIMSE_STATUS_PENDING),
        affected_sop_instance_uid: None,
        number_of_remaining_subops: Some(tc.draw(gs::integers::<u16>().max_value(500))),
        number_of_completed_subops: Some(tc.draw(gs::integers::<u16>().max_value(500))),
        number_of_failed_subops: Some(tc.draw(gs::integers::<u16>().max_value(50))),
        number_of_warning_subops: Some(tc.draw(gs::integers::<u16>().max_value(50))),
        ..DimseCommand::default()
    };
    assert_eq!(
        parse_dimse_command(&encode_dimse_command(&sub_cmd)).unwrap(),
        sub_cmd
    );

    let payload = tc.draw(gs::binary().min_size(4).max_size(256));
    let pdv_wire = encode_p_data_pdv(1, false, true, &payload).unwrap();
    let pdvs = decode_p_data_pdvs(&pdv_wire).unwrap();
    assert_eq!(pdvs.len(), 1);
    assert_eq!(pdvs[0].data, payload);

    let part10 = build_part10_from_dimse_dataset(sop_class, &sop_inst, ts_uid, &payload);
    let (out_cls, out_inst, out_ts, out_ds) = extract_dimse_dataset_from_part10(&part10).unwrap();
    assert_eq!(out_cls, sop_class);
    assert_eq!(out_inst, sop_inst);
    assert_eq!(out_ts, ts_uid);
    assert_eq!(out_ds, payload);

    // Arbitrary truncated/fuzzed bytes must never panic
    let noise = tc.draw(gs::binary().max_size(128));
    let _ = parse_associate_rq(&noise);
    let _ = parse_associate_ac(&noise);
    let _ = decode_p_data_pdvs(&noise);
    let _ = parse_dimse_command(&noise);
    let _ = extract_dimse_dataset_from_part10(&noise);
}

#[hegel::test(test_cases = 30)]
fn pbt_qido_wildcard_and_date_range_invariants(tc: TestCase) {
    let val = tc.draw(gs::from_regex(r"[A-Za-z0-9^._ -]{1,32}"));
    assert!(match_dicom_wildcard("*", &val, true, false));
    assert!(match_dicom_wildcard(&val, &val, false, false));
    assert!(match_dicom_wildcard(
        &val.to_ascii_lowercase(),
        &val.to_ascii_uppercase(),
        true,
        false
    ));
    let sub = &val[..val.len().min(3)];
    assert!(match_dicom_wildcard(sub, &val, true, true));

    // Adversarial backtracking pattern completes in linear time
    let long_a = "a".repeat(64);
    assert!(!match_dicom_wildcard("a*a*a*a*a*b", &long_a, false, false));

    let d1 = "20261101";
    let d2 = "20261130";
    assert!(match_dicom_date_range(&format!("{d1}-{d2}"), "20261115"));
    assert!(match_dicom_date_range(&format!("-{d2}"), "20200101"));
    assert!(match_dicom_date_range(&format!("{d1}-"), "20300101"));
    assert!(!match_dicom_date_range(&format!("{d1}-{d2}"), "20250101"));
    // Reversed range returns false cleanly without panicking
    assert!(!match_dicom_date_range(&format!("{d2}-{d1}"), "20261115"));

    let u1 = tc.draw(gs::from_regex(r"1\.2\.826\.[1-9][0-9]{1,5}"));
    let u2 = tc.draw(gs::from_regex(r"1\.2\.840\.[1-9][0-9]{1,5}"));
    assert!(match_uid_list(&format!("{u1}\\{u2}"), &u2));
    assert!(match_uid_list(&format!("{u1}\\{u2}"), &u1));
}

#[hegel::test(test_cases = 25)]
fn pbt_part10_reconstruction_and_wado_instance_accept_invariants(tc: TestCase) {
    let rows = tc.draw(gs::integers::<i32>().min_value(8).max_value(32));
    let cols = tc.draw(gs::integers::<i32>().min_value(8).max_value(32));
    let bits = tc.draw(gs::sampled_from(&[8i32, 16i32]));
    let n_frames = tc.draw(gs::integers::<usize>().min_value(1).max_value(3));
    let syntax = tc.draw(gs::sampled_from(&[
        Part10TransferSyntax::ExplicitVrLittleEndian,
        Part10TransferSyntax::ImplicitVrLittleEndian,
        Part10TransferSyntax::DeflatedExplicitVrLittleEndian,
        Part10TransferSyntax::RleLossless,
    ]));

    let bytes_per_sample = if bits == 16 { 2 } else { 1 };
    let frame_len = (rows as usize) * (cols as usize) * bytes_per_sample;
    let mut frames = Vec::with_capacity(n_frames);
    for f_idx in 0..n_frames {
        let mut buf = Vec::with_capacity(frame_len);
        for px in 0..((rows as usize) * (cols as usize)) {
            if bits == 16 {
                let v = ((px * 17 + f_idx * 41) % 4096) as u16;
                buf.extend_from_slice(&v.to_le_bytes());
            } else {
                buf.push(((px * 13 + f_idx * 29) % 255) as u8);
            }
        }
        frames.push(buf);
    }

    let mut hdr = InMemDicomObject::new_empty();
    put_str(&mut hdr, tags::STUDY_INSTANCE_UID, VR::UI, CT_STUDY_UID);
    put_str(&mut hdr, tags::SERIES_INSTANCE_UID, VR::UI, CT_SERIES_UID);
    put_str(
        &mut hdr,
        tags::SOP_INSTANCE_UID,
        VR::UI,
        "1.2.826.0.1.3680043.10.5432.8888.1",
    );
    put_str(
        &mut hdr,
        tags::SOP_CLASS_UID,
        VR::UI,
        uids::CT_IMAGE_STORAGE,
    );
    put_str(&mut hdr, tags::MODALITY, VR::CS, "CT");
    put_str(
        &mut hdr,
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        "MONOCHROME2",
    );
    put_u16(&mut hdr, tags::ROWS, rows as u16);
    put_u16(&mut hdr, tags::COLUMNS, cols as u16);
    put_u16(&mut hdr, tags::SAMPLES_PER_PIXEL, 1);
    put_u16(&mut hdr, tags::BITS_ALLOCATED, bits as u16);
    put_u16(&mut hdr, tags::BITS_STORED, bits as u16);
    put_u16(&mut hdr, tags::HIGH_BIT, (bits - 1) as u16);
    put_u16(&mut hdr, tags::PIXEL_REPRESENTATION, 0);

    let input = InstanceReconstructionInput {
        sop_class_uid: uids::CT_IMAGE_STORAGE.to_string(),
        sop_instance_uid: "1.2.826.0.1.3680043.10.5432.8888.1".to_string(),
        dicom_json_header: dicom_json::to_string(&hdr).unwrap(),
        rows,
        columns: cols,
        samples_per_pixel: 1,
        bits_allocated: bits,
        frames: frames.clone(),
    };

    let part10_bytes = encode_reconstructed_part10(&input, syntax).unwrap();
    assert_eq!(&part10_bytes[128..132], b"DICM");
    let parsed_p10 = from_reader(Cursor::new(&part10_bytes)).unwrap();
    assert_eq!(parsed_p10.meta().transfer_syntax(), syntax.uid());
    let decoded_p10 = parsed_p10.decode_pixel_data().unwrap();
    assert_eq!(decoded_p10.number_of_frames() as usize, n_frames);
    for (idx, expected) in frames.iter().enumerate() {
        assert_eq!(
            decoded_p10.frame_data(idx as u32).unwrap().to_vec(),
            *expected
        );
    }

    // Raw DIMSE dataset wrapped cleanly back to Part-10 must also decode identically
    let dimse_ds = encode_reconstructed_dimse_dataset(&input, syntax).unwrap();
    let wrapped = build_part10_from_dimse_dataset(
        uids::CT_IMAGE_STORAGE,
        &input.sop_instance_uid,
        syntax.uid(),
        &dimse_ds,
    );
    let parsed_wrapped = from_reader(Cursor::new(wrapped)).unwrap();
    let decoded_wrapped = parsed_wrapped.decode_pixel_data().unwrap();
    for (idx, expected) in frames.iter().enumerate() {
        assert_eq!(
            decoded_wrapped.frame_data(idx as u32).unwrap().to_vec(),
            *expected
        );
    }

    // Random Accept strings never panic and enforce force_multipart invariant
    let fuzz_accept = tc.draw(gs::text().max_size(64));
    let force_mp = tc.draw(gs::booleans());
    if let Ok(neg) = negotiate_wado_instance_accept(Some(&fuzz_accept), force_mp) {
        if force_mp {
            assert!(neg.multipart);
        }
    }
    let single = negotiate_wado_instance_accept(
        Some(&format!(
            "application/dicom; transfer-syntax={TS_RLE_LOSSLESS}"
        )),
        false,
    )
    .unwrap();
    assert!(!single.multipart);
    assert_eq!(single.syntax, Part10TransferSyntax::RleLossless);
    assert!(negotiate_wado_instance_accept(Some("application/dicom"), true).is_err());
}

#[hegel::test(test_cases = 25)]
fn pbt_prometheus_metrics_formatting_and_histogram_invariants(tc: TestCase) {
    let raw_label = tc.draw(gs::text().max_size(64));
    let escaped = escape_prom_label_value(&raw_label);
    assert!(!escaped.contains('\n'));
    assert!(!escaped.contains('\r'));
    // Every double-quote in escaped output must be preceded by an odd number of backslashes
    let bytes = escaped.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            let mut slashes = 0usize;
            let mut p = idx;
            while p > 0 && bytes[p - 1] == b'\\' {
                slashes += 1;
                p -= 1;
            }
            assert_eq!(slashes % 2, 1, "unescaped quote in {escaped:?}");
        }
    }

    let uid_part = tc.draw(gs::from_regex(r"1\.2\.826\.[1-9][0-9]{1,8}"));
    let dyn_paths = [
        format!("/dicomweb/studies/{uid_part}"),
        format!("/dicomweb/studies/{uid_part}/series/{uid_part}.1"),
        format!("/dicomweb/studies/{uid_part}/series/{uid_part}.1/metadata"),
        format!("/dicomweb/studies/{uid_part}/series/{uid_part}.1/instances/{uid_part}.2"),
        format!(
            "/dicomweb/studies/{uid_part}/series/{uid_part}.1/instances/{uid_part}.2/frames/1,2"
        ),
        format!("/api/studies/{uid_part}/series/{uid_part}.1/frames-manifest"),
    ];
    for p in &dyn_paths {
        let label = classify_http_route(p);
        assert!(
            !label.contains(&uid_part),
            "route label leaked UID: {label}"
        );
    }

    let metrics = AppMetrics::new();
    let sample_ms = tc.draw(
        gs::vecs(gs::integers::<u64>().max_value(4000))
            .min_size(1)
            .max_size(16),
    );
    for ms in &sample_ms {
        metrics.record_http_request(
            "GET",
            "/healthz",
            200,
            std::time::Duration::from_millis(*ms),
        );
    }
    let body = metrics.render_prometheus(None);
    let mut bucket_vals = Vec::with_capacity(LATENCY_BUCKETS_SECS.len());
    for bound in LATENCY_BUCKETS_SECS {
        let needle = format!("tomo_http_request_duration_seconds_bucket{{le=\"{bound}\"}} ");
        let line = body.lines().find(|l| l.starts_with(&needle)).unwrap();
        let val = line[needle.len()..].trim().parse::<u64>().unwrap();
        bucket_vals.push(val);
    }
    for win in bucket_vals.windows(2) {
        assert!(
            win[0] <= win[1],
            "histogram buckets not monotonic: {bucket_vals:?}"
        );
    }
    let inf_line = body
        .lines()
        .find(|l| l.starts_with("tomo_http_request_duration_seconds_bucket{le=\"+Inf\"} "))
        .unwrap();
    let inf_val = inf_line
        .split_whitespace()
        .last()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let count_line = body
        .lines()
        .find(|l| l.starts_with("tomo_http_request_duration_seconds_count "))
        .unwrap();
    let count_val = count_line
        .split_whitespace()
        .last()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert_eq!(inf_val, sample_ms.len() as u64);
    assert_eq!(count_val, sample_ms.len() as u64);
    assert!(bucket_vals.last().copied().unwrap_or(0) <= inf_val);
}

#[hegel::test(test_cases = 25)]
fn pbt_csv_rfc4180_escaping_and_cohort_export_invariants(tc: TestCase) {
    let raw_fields = tc.draw(
        gs::vecs(gs::from_regex(r#"[A-Za-z0-9,." ^-]{0,24}"#))
            .min_size(1)
            .max_size(10),
    );
    let encoded_row: String = raw_fields
        .iter()
        .map(|f| escape_csv_field(f))
        .collect::<Vec<_>>()
        .join(",");
    let decoded_row = parse_csv_row_rfc4180(&encoded_row);
    assert_eq!(decoded_row, raw_fields);

    // Multi-row series CSV + NDJSON preserve exact row counts without newlines inside fields breaking rows
    let patient_name = tc.draw(gs::from_regex(r#"[A-Za-z^, "]{1,20}"#));
    let sr_note = tc.draw(gs::from_regex(r#"[A-Za-z0-9.,;" ()-]{0,32}"#));
    let n_rows = tc.draw(gs::integers::<usize>().min_value(1).max_value(5));
    let mut rows = Vec::with_capacity(n_rows);
    for idx in 0..n_rows {
        rows.push(SeriesSummary {
            study_instance_uid: format!("{CT_STUDY_UID}.{idx}"),
            series_instance_uid: format!("{CT_SERIES_UID}.{idx}"),
            patient_id: format!("PAT-{idx}"),
            patient_name: patient_name.clone(),
            accession_number: String::new(),
            study_date: "20261128".to_string(),
            study_description: "Cohort, \"CT\"".to_string(),
            modality: "CT".to_string(),
            body_part_examined: "CHEST".to_string(),
            series_number: idx as i32,
            series_description: "Lung Window".to_string(),
            instance_count: 1,
            frame_count: 1,
            rows: 128,
            columns: 128,
            spacing_x_mm: 0.75,
            spacing_y_mm: 0.75,
            spacing_z_mm: 2.5,
            window_center_default: -600.0,
            window_width_default: 1500.0,
            is_volumetric: false,
            sr_text: sr_note.clone(),
            cohort_tags: vec!["baseline".to_string(), "cohort-a".to_string()],
            thumbnail_url: None,
            score: None,
            ..Default::default()
        });
    }

    let csv = format_series_cohort_csv(&rows);
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines.len(), n_rows + 1);
    assert_eq!(parse_csv_row_rfc4180(lines[1]).len(), 23);
    assert_eq!(parse_csv_row_rfc4180(lines[1])[3], patient_name);
    assert_eq!(parse_csv_row_rfc4180(lines[1])[21], sr_note);
    assert_eq!(parse_csv_row_rfc4180(lines[1])[22], "baseline;cohort-a");

    let ndjson = format_cohort_ndjson(&rows).unwrap();
    assert_eq!(ndjson.lines().count(), n_rows);

    assert_eq!(
        negotiate_cohort_format(None, Some("application/x-ndjson")).unwrap(),
        CohortFormat::Ndjson
    );
    assert_eq!(
        negotiate_cohort_format(Some("json"), Some("text/csv")).unwrap(),
        CohortFormat::Json
    );
    assert!(negotiate_cohort_format(Some("xml"), None).is_err());
}

#[hegel::test(test_cases = 25)]
fn pbt_onnx_preprocessing_dimension_adaptation_and_pooling_invariants(tc: TestCase) {
    let rows = tc.draw(gs::integers::<i32>().min_value(1).max_value(16));
    let cols = tc.draw(gs::integers::<i32>().min_value(1).max_value(16));
    let bits = tc.draw(gs::sampled_from(&[8i32, 16, 32]));
    let spp = tc.draw(gs::sampled_from(&[1i32, 3]));
    let bytes_per_sample = (bits / 8) as usize;
    let total_bytes = (rows as usize) * (cols as usize) * (spp as usize) * bytes_per_sample;
    let seed = tc.draw(gs::binary().min_size(1).max_size(32));
    let mut pixel_bytes = Vec::with_capacity(total_bytes);
    for i in 0..total_bytes {
        pixel_bytes.push(seed[i % seed.len()]);
    }

    let mut frame = FrameRecord {
        study_instance_uid: CT_STUDY_UID.to_string(),
        series_instance_uid: CT_SERIES_UID.to_string(),
        sop_instance_uid: format!("{CT_SERIES_UID}.1"),
        sop_class_uid: uids::CT_IMAGE_STORAGE.to_string(),
        instance_number: 1,
        frame_number: 1,
        slice_sort_index: 0,
        rows,
        columns: cols,
        samples_per_pixel: spp,
        bits_allocated: bits,
        bits_stored: bits,
        high_bit: bits - 1,
        pixel_representation: tc.draw(gs::integers::<i32>().min_value(0).max_value(1)),
        photometric_interpretation: if spp == 1 {
            "MONOCHROME2".to_string()
        } else {
            "RGB".to_string()
        },
        transfer_syntax_uid: uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
        rescale_slope: 1.0,
        rescale_intercept: 0.0,
        window_center: 50.0,
        window_width: 200.0,
        slice_location: 0.0,
        slice_thickness: 1.0,
        pixel_spacing_row_mm: 1.0,
        pixel_spacing_col_mm: 1.0,
        ipp_x: 0.0,
        ipp_y: 0.0,
        ipp_z: 0.0,
        iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
        dicom_json_header: "{}".to_string(),
        frame_embedding: None,
        pixel_bytes,
        embedding_model: None,
    };

    let image_size = tc.draw(gs::integers::<usize>().min_value(8).max_value(32));
    let preset = tc.draw(gs::sampled_from(&[
        ImageNormPreset::Clip,
        ImageNormPreset::ImageNet,
        ImageNormPreset::ZeroOne,
    ]));
    let nchw = preprocess_frame_to_nchw_rgb(&frame, image_size, preset);
    assert_eq!(nchw.len(), 3 * image_size * image_size);
    assert!(nchw.iter().all(|v| v.is_finite()));

    // Under ZeroOne preset on grayscale MONOCHROME1 vs MONOCHROME2, pixels invert to 1.0 - v
    if spp == 1 {
        let mono2 = preprocess_frame_to_nchw_rgb(&frame, image_size, ImageNormPreset::ZeroOne);
        frame.photometric_interpretation = "MONOCHROME1".to_string();
        let mono1 = preprocess_frame_to_nchw_rgb(&frame, image_size, ImageNormPreset::ZeroOne);
        for (&a, &b) in mono2.iter().zip(mono1.iter()) {
            assert!((a + b - 1.0).abs() < 1e-4, "a={a}, b={b}");
        }
    }

    assert!(parse_image_norm_preset("clip").is_ok());
    assert!(parse_image_norm_preset("imagenet").is_ok());
    assert!(parse_image_norm_preset("zero-one").is_ok());
    assert!(parse_image_norm_preset("invalid").is_err());

    // Dimension adaptation <= 768 preserves exact cosine similarity & unit norm
    let dim_le = tc.draw(gs::integers::<usize>().min_value(16).max_value(768));
    let mut raw_a = Vec::with_capacity(dim_le);
    let mut raw_b = Vec::with_capacity(dim_le);
    for i in 0..dim_le {
        raw_a.push(((i as f32) + 1.0) * 0.13);
        raw_b.push((((dim_le - i) as f32) + 0.5) * 0.09);
    }
    let ad_a = adapt_embedding_to_768(&raw_a).unwrap();
    let ad_b = adapt_embedding_to_768(&raw_b).unwrap();
    assert_eq!(ad_a.len(), EMBEDDING_DIM as usize);
    assert!((l2_norm(&ad_a) - 1.0).abs() < 1e-4);

    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    let mut dot_raw = 0.0_f64;
    for (&x, &y) in raw_a.iter().zip(raw_b.iter()) {
        norm_a += f64::from(x) * f64::from(x);
        norm_b += f64::from(y) * f64::from(y);
        dot_raw += f64::from(x) * f64::from(y);
    }
    let expected_cos = dot_raw / (norm_a.sqrt() * norm_b.sqrt());
    let actual_cos: f64 = ad_a
        .iter()
        .zip(ad_b.iter())
        .map(|(&x, &y)| f64::from(x) * f64::from(y))
        .sum();
    assert!((expected_cos - actual_cos).abs() < 1e-4);

    // High-dimensional (> 768) Rademacher projection produces finite unit-norm 768-d vectors
    let big = adapt_embedding_to_768(&vec![0.5_f32; 1024]).unwrap();
    assert_eq!(big.len(), EMBEDDING_DIM as usize);
    assert!((l2_norm(&big) - 1.0).abs() < 1e-4);
    assert!(adapt_embedding_to_768(&[0.0_f32; 64]).is_err());

    // Masked 3D sequence pooling ignores zero-masked trailing tokens
    let seq = [1.0_f32, 3.0, 5.0, 7.0, 999.0, 999.0];
    let pooled = pool_sequence_output(&[1, 3, 2], &seq, Some(&[1, 1, 0])).unwrap();
    assert_eq!(pooled, vec![3.0, 5.0]);
}

#[hegel::test]
fn pbt_study_date_validation_and_query_image_decoding(tc: TestCase) {
    let year = tc.draw(gs::integers::<u16>().min_value(1900).max_value(2999));
    let month = tc.draw(gs::integers::<u8>().min_value(1).max_value(12));
    let day = tc.draw(gs::integers::<u8>().min_value(1).max_value(31));

    let compact = format!("{year:04}{month:02}{day:02}");
    let dashed = format!("{year:04}-{month:02}-{day:02}");
    let norm_compact = validate_study_date_yyyymmdd(&compact, "study_date_from").unwrap();
    let norm_dashed = validate_study_date_yyyymmdd(&dashed, "study_date_from").unwrap();
    assert_eq!(norm_compact, compact);
    assert_eq!(norm_dashed, compact);

    for bad in [
        "",
        "20261301",
        "20260010",
        "20260100",
        "20260132",
        "18990101",
        "20260101' OR '1'='1",
        "not-a-date",
    ] {
        assert!(
            validate_study_date_yyyymmdd(bad, "study_date_from").is_err(),
            "expected invalid date error for {bad:?}"
        );
    }

    assert!(decode_query_image_to_frame(&[]).is_err());
    let noise_len = tc.draw(gs::integers::<usize>().min_value(1).max_value(64));
    let noise: Vec<u8> = (0..noise_len).map(|i| ((i * 7 + 3) % 251) as u8).collect();
    assert!(decode_query_image_to_frame(&noise).is_err());

    let w = tc.draw(gs::integers::<u32>().min_value(4).max_value(32));
    let h = tc.draw(gs::integers::<u32>().min_value(4).max_value(32));
    let img: dicom_pixeldata::image::GrayImage =
        dicom_pixeldata::image::ImageBuffer::from_fn(w, h, |x, y| {
            dicom_pixeldata::image::Luma([((x * 13 + y * 29) % 256) as u8])
        });
    let mut png_bytes = Vec::new();
    img.write_to(
        &mut Cursor::new(&mut png_bytes),
        dicom_pixeldata::image::ImageFormat::Png,
    )
    .unwrap();

    let decoded = decode_query_image_to_frame(&png_bytes).unwrap();
    assert_eq!(decoded.source_kind, "image");
    assert_eq!(decoded.width, w);
    assert_eq!(decoded.height, h);
    assert_eq!(decoded.frame.rows, h as i32);
    assert_eq!(decoded.frame.columns, w as i32);
    assert_eq!(decoded.frame.photometric_interpretation, "MONOCHROME2");
    assert_eq!(decoded.frame.pixel_bytes.len(), (w * h) as usize);
}

#[hegel::test]
fn pbt_job_manager_lifecycle_and_route_normalization(tc: TestCase) {
    let cap = tc.draw(gs::integers::<usize>().min_value(1).max_value(16));
    let total_created = tc.draw(gs::integers::<usize>().min_value(1).max_value(32));
    let mgr = JobManager::with_capacity(cap);

    let mut seen_ids = std::collections::HashSet::new();
    for i in 0..total_created {
        let kind = if i % 2 == 0 {
            JobKind::Reembed
        } else {
            JobKind::Compact
        };
        let (job, _) = mgr.create_job(kind, "queued");
        assert!(seen_ids.insert(job.id.clone()));
        assert_eq!(
            classify_http_route(&format!("/api/jobs/{}", job.id)),
            "/api/jobs/{id}"
        );
        assert_eq!(
            classify_http_route(&format!("/api/jobs/{}/cancel", job.id)),
            "/api/jobs/{id}/cancel"
        );
        assert!(mgr.list_jobs(cap * 2).len() <= cap);

        if i % 3 == 0 {
            mgr.mark_running(&job.id, "running");
            mgr.update_progress(&job.id, "scanning", 0, 0);
            assert_eq!(mgr.get_job(&job.id).unwrap().progress.percent, None);
            let done = tc.draw(gs::integers::<usize>().min_value(0).max_value(200));
            let total = tc.draw(gs::integers::<usize>().min_value(1).max_value(100));
            mgr.update_progress(&job.id, "working", done, total);
            let pct = mgr.get_job(&job.id).unwrap().progress.percent.unwrap();
            assert!(pct <= 100);
            mgr.mark_succeeded(&job.id, serde_json::json!({ "ok": true }));
            assert_eq!(
                mgr.request_cancel(&job.id),
                Err(JobCancelError::AlreadyFinished(JobStatus::Succeeded))
            );
        }
    }
    assert!(mgr.list_jobs(cap + 5).len() <= cap);
}

#[hegel::test]
fn pbt_cohort_tag_normalization_and_validation(tc: TestCase) {
    let n_tags = tc.draw(gs::integers::<usize>().min_value(0).max_value(8));
    let mut raw = Vec::with_capacity(n_tags * 2);
    for _ in 0..n_tags {
        let tok = tc.draw(gs::from_regex(r"[A-Za-z0-9][A-Za-z0-9._-]{0,16}"));
        raw.push(format!("  {}  ", tok.to_ascii_uppercase()));
        raw.push(tok.to_ascii_lowercase());
    }

    let norm1 = normalize_cohort_tags(&raw).unwrap();
    let norm2 = normalize_cohort_tags(&norm1).unwrap();
    assert_eq!(norm1, norm2);
    assert!(norm1.len() <= MAX_COHORT_TAGS_PER_SERIES);
    assert!(norm1.windows(2).all(|w| w[0] < w[1]));

    let encoded = encode_cohort_tags(&norm1);
    if norm1.is_empty() {
        assert!(encoded.is_empty());
    } else {
        assert!(encoded.starts_with('|') && encoded.ends_with('|'));
    }
    let decoded = decode_cohort_tags(if encoded.is_empty() {
        None
    } else {
        Some(encoded.as_str())
    });
    assert_eq!(decoded, norm1);

    for bad in [
        "",
        "   ",
        "bad tag",
        "a|b",
        "x' OR '1'='1",
        "-starts-dash",
        &"a".repeat(49),
    ] {
        assert!(
            validate_cohort_tag(bad).is_err(),
            "expected error for {bad:?}"
        );
    }
    let too_many: Vec<String> = (0..=MAX_COHORT_TAGS_PER_SERIES)
        .map(|i| format!("tag-{i:02}"))
        .collect();
    assert!(normalize_cohort_tags(&too_many).is_err());

    assert_eq!(
        classify_http_route("/api/studies/1.2.3/series/4.5.6/tags"),
        "/api/studies/{study}/series/{series}/tags"
    );
}

#[hegel::test]
fn pbt_bulk_tag_set_algebra_and_route(tc: TestCase) {
    let n_existing = tc.draw(gs::integers::<usize>().min_value(0).max_value(8));
    let n_add = tc.draw(gs::integers::<usize>().min_value(0).max_value(6));
    let n_remove = tc.draw(gs::integers::<usize>().min_value(0).max_value(6));

    let mut existing_raw = Vec::with_capacity(n_existing);
    for _ in 0..n_existing {
        existing_raw.push(tc.draw(gs::from_regex(r"[a-z0-9][a-z0-9._-]{0,12}")));
    }
    let existing = normalize_cohort_tags(&existing_raw).unwrap();

    let mut add_raw = Vec::with_capacity(n_add);
    for _ in 0..n_add {
        add_raw.push(tc.draw(gs::from_regex(r"[a-z0-9][a-z0-9._-]{0,12}")));
    }
    let add_tags = normalize_cohort_tags(&add_raw).unwrap();

    let mut remove_raw = Vec::with_capacity(n_remove);
    for _ in 0..n_remove {
        remove_raw.push(tc.draw(gs::from_regex(r"[a-z0-9][a-z0-9._-]{0,12}")));
    }
    let remove_tags: Vec<String> = normalize_cohort_tags(&remove_raw)
        .unwrap()
        .into_iter()
        .filter(|t| !add_tags.contains(t))
        .collect();

    let once =
        tomo::store::apply_cohort_tag_delta(&existing, &add_tags, &remove_tags).unwrap();
    let twice = tomo::store::apply_cohort_tag_delta(&once, &add_tags, &remove_tags).unwrap();

    assert_eq!(once, twice, "bulk tag delta must be idempotent");
    assert!(once.len() <= MAX_COHORT_TAGS_PER_SERIES);
    assert!(once.windows(2).all(|w| w[0] < w[1]));
    for t in &add_tags {
        assert!(once.contains(t), "added tag {t} missing from result");
    }
    for t in &remove_tags {
        assert!(!once.contains(t), "removed tag {t} remained in result");
    }
    assert_eq!(classify_http_route("/api/tags/bulk"), "/api/tags/bulk");
}

#[hegel::test]
fn pbt_rbac_role_lattice_and_audit_hash_chain(tc: TestCase) {
    use tomo::audit::{verify_audit_file, AuditSink};
    use tomo::auth::{
        authenticate_token, required_role_for_request, token_fingerprint, AuthContext, Role,
    };

    // 1. Role lattice + precedence invariants (Admin > Annotate > Read)
    assert!(Role::Admin.satisfies(Role::Admin));
    assert!(Role::Admin.satisfies(Role::Annotate));
    assert!(Role::Admin.satisfies(Role::Read));
    assert!(!Role::Annotate.satisfies(Role::Admin));
    assert!(Role::Annotate.satisfies(Role::Annotate));
    assert!(Role::Annotate.satisfies(Role::Read));
    assert!(!Role::Read.satisfies(Role::Annotate));
    assert!(Role::Read.satisfies(Role::Read));

    let tok_a = tc.draw(gs::from_regex(r"[a-zA-Z0-9_-]{4,20}"));
    let tok_b = format!("{tok_a}-extra");
    assert_eq!(
        authenticate_token(
            &tok_a,
            None,
            std::slice::from_ref(&tok_a),
            std::slice::from_ref(&tok_a),
            std::slice::from_ref(&tok_b),
        ),
        Some(Role::Annotate)
    );
    assert_eq!(
        authenticate_token(
            &tok_b,
            None,
            std::slice::from_ref(&tok_a),
            &[],
            std::slice::from_ref(&tok_b),
        ),
        Some(Role::Admin)
    );
    assert_eq!(
        authenticate_token("wrong-token", Some(&tok_a), &[], &[], &[]),
        None
    );

    let fp = token_fingerprint(&tok_a);
    assert!(fp.starts_with("tok:"));
    assert_eq!(fp.len(), 16);
    assert!(!fp.contains(&tok_a));

    assert_eq!(
        required_role_for_request(&axum::http::Method::GET, "/api/audit"),
        Role::Admin
    );
    assert_eq!(
        required_role_for_request(&axum::http::Method::POST, "/api/tags/bulk"),
        Role::Annotate
    );
    assert_eq!(
        required_role_for_request(&axum::http::Method::POST, "/api/search"),
        Role::Read
    );
    assert_eq!(
        required_role_for_request(&axum::http::Method::POST, "/api/maintenance/compact"),
        Role::Admin
    );
    assert_eq!(classify_http_route("/api/audit"), "/api/audit");

    // 2. Durable hash-chained NDJSON audit sink survives reopen & detects tampering
    let tmp = tempfile::tempdir().unwrap();
    let log_path = tmp.path().join("audit.ndjson");
    let count = tc.draw(gs::integers::<usize>().min_value(1).max_value(6));
    let role = Role::Annotate;
    let ctx = AuthContext {
        role,
        actor_fingerprint: Some(fp),
        auth_enabled: true,
    };

    {
        let sink = AuditSink::open(&log_path).unwrap();
        for i in 0..count {
            sink.record(
                "series_tags_updated",
                "ok",
                Some(&ctx),
                serde_json::json!({ "idx": i, "b": "two", "a": "one" }),
            );
        }
    }
    {
        let reopened = AuditSink::open(&log_path).unwrap();
        reopened.record("ingest", "ok", None, serde_json::json!({ "series": 1 }));
        let tail = reopened.read_tail_and_verify(100);
        assert!(tail.chain_valid, "{:?}", tail.error);
        assert_eq!(tail.total_entries, count + 1);
    }
    assert_eq!(verify_audit_file(&log_path).unwrap(), count + 1);

    // Tamper first line event name -> verifier rejects chain
    let orig = std::fs::read_to_string(&log_path).unwrap();
    let mut lines: Vec<String> = orig.lines().map(ToString::to_string).collect();
    lines[0] = lines[0].replacen("series_tags_updated", "tampered_event_name", 1);
    std::fs::write(&log_path, format!("{}\n", lines.join("\n"))).unwrap();
    assert!(verify_audit_file(&log_path).is_err());
}

#[hegel::test]
fn pbt_zip_archive_round_trip_and_cmove_command_codec(tc: TestCase) {
    use tomo::dimse::{
        parse_dimse_command, parse_move_destinations, CMD_C_MOVE_RQ, DIMSE_DATASET_PRESENT,
    };
    use tomo::part10::{build_zip_archive, parse_zip_and_verify, ZipEntryInput};

    let n_files = tc.draw(gs::integers::<usize>().min_value(0).max_value(6));
    let mut entries = Vec::with_capacity(n_files);
    for i in 0..n_files {
        let len = tc.draw(gs::integers::<usize>().min_value(0).max_value(256));
        let seed = tc.draw(gs::binary().min_size(1).max_size(16));
        let mut payload = Vec::with_capacity(len);
        for idx in 0..len {
            payload.push(seed[idx % seed.len()]);
        }
        entries.push(ZipEntryInput {
            path: format!("series_0001/inst_{i}.dcm"),
            bytes: payload,
        });
    }

    let mut archive = build_zip_archive(&entries).unwrap();
    let decoded = parse_zip_and_verify(&archive).unwrap();
    let expected: Vec<(String, Vec<u8>)> = entries.into_iter().map(|e| (e.path, e.bytes)).collect();
    assert_eq!(decoded, expected);

    // Path traversal rejection
    assert!(build_zip_archive(&[ZipEntryInput {
        path: "../escape.dcm".to_string(),
        bytes: vec![1, 2, 3],
    }])
    .is_err());

    // Tampering any byte of non-empty archive payload or directory fails verification
    if n_files > 0 && archive.len() > 35 {
        archive[32] ^= 0xFF;
        assert!(parse_zip_and_verify(&archive).is_err());
    }

    let ae = tc.draw(gs::from_regex(r"[A-Z0-9_]{1,15}"));
    let move_cmd = DimseCommand {
        affected_sop_class_uid: tomo::dimse::STUDY_ROOT_QR_MOVE_UID.to_string(),
        command_field: CMD_C_MOVE_RQ,
        message_id: Some(11),
        message_id_being_responded_to: None,
        move_destination: Some(ae.clone()),
        priority: Some(0),
        data_set_type: DIMSE_DATASET_PRESENT,
        status: None,
        affected_sop_instance_uid: None,
        number_of_remaining_subops: None,
        number_of_completed_subops: None,
        number_of_failed_subops: None,
        number_of_warning_subops: None,
    ..DimseCommand::default()
    };
    let wire = encode_dimse_command(&move_cmd);
    assert_eq!(parse_dimse_command(&wire).unwrap(), move_cmd);

    let dests =
        parse_move_destinations(&format!(" {ae}=127.0.0.1:11113 , PACS2=pacs.local:104 ")).unwrap();
    assert_eq!(dests.get(&ae).map(String::as_str), Some("127.0.0.1:11113"));
    assert_eq!(
        dests.get("PACS2").map(String::as_str),
        Some("pacs.local:104")
    );
    assert!(parse_move_destinations("NO_ADDR").is_err());
    assert!(parse_move_destinations("AE=missingport").is_err());
    assert_eq!(
        classify_http_route("/api/studies/1.2.3.4/archive.zip"),
        "/api/studies/{study}/archive.zip"
    );
    assert_eq!(
        classify_http_route("/api/studies/1.2.3.4/route"),
        "/api/studies/{study}/route"
    );
    assert_eq!(
        classify_http_route("/api/openapi.json"),
        "/api/openapi.json"
    );
}

#[hegel::test]
fn pbt_openapi_spec_and_route_rbac_invariants(tc: TestCase) {
    use tomo::auth::{required_role_for_request, Role};
    use tomo::metrics::classify_http_route;
    use tomo::openapi::build_openapi_spec;

    let spec = build_openapi_spec();
    assert_eq!(spec["openapi"].as_str(), Some("3.1.0"));
    assert_eq!(
        spec["info"]["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    let paths = spec["paths"].as_object().unwrap();
    for expected in [
        "/healthz",
        "/metrics",
        "/api/openapi.json",
        "/api/stats",
        "/api/audit",
        "/api/tags/bulk",
        "/api/studies/{study}",
        "/api/studies/{study}/series/{series}",
        "/api/studies/{study}/archive.zip",
        "/api/studies/{study}/series/{series}/archive.zip",
        "/api/studies/{study}/route",
        "/api/gateway/status",
        "/api/gateway/peers",
        "/api/gateway/peers/{ae}",
        "/api/gateway/peers/{ae}/test",
        "/api/gateway/spool/flush",
        "/dicomweb/studies",
        "/dicomweb/studies/{study}/metadata",
        "/dicomweb/studies/{study}/thumbnail",
        "/dicomweb/studies/{study}/series/{series}/thumbnail",
        "/dicomweb/studies/{study}/series/{series}/instances/{sop}/metadata",
        "/dicomweb/studies/{study}/series/{series}/instances/{sop}/bulkdata/{tag}",
        "/dicomweb/studies/{study}/series/{series}/instances/{sop}/thumbnail",
    ] {
        assert!(
            paths.contains_key(expected),
            "missing OpenAPI path {expected}"
        );
    }

    let suffix = tc.draw(gs::from_regex(r"[1-9][0-9]{0,8}(\.[1-9][0-9]{0,6}){1,3}"));
    let uid = format!("2.25.{suffix}");
    assert_eq!(
        required_role_for_request(
            &axum::http::Method::POST,
            &format!("/api/studies/{uid}/route")
        ),
        Role::Annotate
    );
    assert_eq!(
        required_role_for_request(
            &axum::http::Method::DELETE,
            &format!("/api/studies/{uid}/series/{uid}.1")
        ),
        Role::Admin
    );
    assert_eq!(
        required_role_for_request(
            &axum::http::Method::GET,
            &format!("/dicomweb/studies/{uid}/metadata")
        ),
        Role::Read
    );
    assert_eq!(
        required_role_for_request(
            &axum::http::Method::GET,
            &format!("/dicomweb/studies/{uid}/series/{uid}.1/instances/{uid}.2/metadata")
        ),
        Role::Read
    );
    assert_eq!(
        classify_http_route(&format!("/api/studies/{uid}/series/{uid}.1")),
        "/api/studies/{study}/series/{series}"
    );
    assert_eq!(
        classify_http_route(&format!("/dicomweb/studies/{uid}/metadata")),
        "/dicomweb/studies/{study}/metadata"
    );
    assert_eq!(
        classify_http_route(&format!(
            "/dicomweb/studies/{uid}/series/{uid}.1/instances/{uid}.2/metadata"
        )),
        "/dicomweb/.../instances/{sop}/metadata"
    );
    assert_eq!(
        classify_http_route(&format!(
            "/dicomweb/studies/{uid}/series/{uid}.1/instances/{uid}.2/bulkdata/7FE00010"
        )),
        "/dicomweb/.../instances/{sop}/bulkdata/{tag}"
    );
    assert_eq!(
        required_role_for_request(
            &axum::http::Method::GET,
            &format!("/api/studies/{uid}/series/{uid}.1/archive.zip?deidentify=true")
        ),
        Role::Read
    );
    assert_eq!(
        required_role_for_request(&axum::http::Method::GET, "/api/gateway/status"),
        Role::Read
    );
    assert_eq!(
        required_role_for_request(&axum::http::Method::POST, "/api/gateway/peers"),
        Role::Admin
    );
    assert_eq!(
        required_role_for_request(&axum::http::Method::DELETE, "/api/gateway/peers/PACS_A"),
        Role::Admin
    );
    assert_eq!(
        required_role_for_request(&axum::http::Method::POST, "/api/gateway/peers/PACS_A/test"),
        Role::Admin
    );
    assert_eq!(
        required_role_for_request(&axum::http::Method::POST, "/api/gateway/spool/flush"),
        Role::Admin
    );
    assert_eq!(classify_http_route("/api/gateway/status"), "/api/gateway/status");
    assert_eq!(classify_http_route("/api/gateway/peers"), "/api/gateway/peers");
    assert_eq!(
        classify_http_route("/api/gateway/peers/PACS_A"),
        "/api/gateway/peers/{ae}"
    );
    assert_eq!(
        classify_http_route("/api/gateway/peers/PACS_A/test"),
        "/api/gateway/peers/{ae}/test"
    );
    assert_eq!(
        classify_http_route("/api/gateway/spool/flush"),
        "/api/gateway/spool/flush"
    );
    assert_eq!(
        required_role_for_request(
            &axum::http::Method::GET,
            &format!("/dicomweb/studies/{uid}/thumbnail")
        ),
        Role::Read
    );
    assert_eq!(
        required_role_for_request(
            &axum::http::Method::GET,
            &format!("/dicomweb/studies/{uid}/series/{uid}.1/thumbnail")
        ),
        Role::Read
    );
    assert_eq!(
        required_role_for_request(
            &axum::http::Method::GET,
            &format!("/dicomweb/studies/{uid}/series/{uid}.1/instances/{uid}.2/thumbnail")
        ),
        Role::Read
    );
    assert_eq!(
        classify_http_route(&format!("/api/studies/{uid}/series/{uid}.1/archive.zip")),
        "/api/studies/{study}/series/{series}/archive.zip"
    );
    assert_eq!(
        classify_http_route(&format!("/dicomweb/studies/{uid}/thumbnail")),
        "/dicomweb/studies/{study}/thumbnail"
    );
    assert_eq!(
        classify_http_route(&format!("/dicomweb/studies/{uid}/series/{uid}.1/thumbnail")),
        "/dicomweb/.../series/{series}/thumbnail"
    );
    assert_eq!(
        classify_http_route(&format!(
            "/dicomweb/studies/{uid}/series/{uid}.1/instances/{uid}.2/thumbnail"
        )),
        "/dicomweb/.../instances/{sop}/thumbnail"
    );
    assert_eq!(
        required_role_for_request(&axum::http::Method::GET, "/api/openapi.json"),
        Role::Read
    );
    let normalized = classify_http_route(&format!("/api/studies/{uid}/route"));
    assert_eq!(normalized, "/api/studies/{study}/route");
    assert!(!normalized.contains(&suffix));
    assert_eq!(
        classify_http_route("/api/maintenance/retention"),
        "/api/maintenance/retention"
    );
    assert_eq!(
        required_role_for_request(&axum::http::Method::POST, "/api/maintenance/retention"),
        Role::Admin
    );
}

#[hegel::test]
fn pbt_retention_policy_cutoff_and_tag_protection_invariants(tc: TestCase) {
    use tomo::store::{
        civil_yyyymmdd_from_unix_days, resolve_retention_cutoff_date, select_retention_candidates,
        SeriesSummary, StudySummary,
    };

    assert_eq!(civil_yyyymmdd_from_unix_days(0), "19700101");
    assert!(resolve_retention_cutoff_date(None, None, 20_000).is_err());
    assert!(resolve_retention_cutoff_date(Some("2025-02-29"), None, 20_000).is_err());
    assert_eq!(
        resolve_retention_cutoff_date(Some("2025-06-01"), None, 20_000).unwrap(),
        "20250601"
    );

    let now_days = tc.draw(gs::integers::<i64>().min_value(19_000).max_value(25_000));
    let max_age = tc.draw(gs::integers::<u32>().min_value(1).max_value(1_500));
    let cutoff = resolve_retention_cutoff_date(None, Some(max_age), now_days).unwrap();
    assert_eq!(cutoff.len(), 8);
    assert!(cutoff.bytes().all(|b| b.is_ascii_digit()));

    let mk_study = |uid: &str, date: &str, modality: &str, tags: &[&str]| StudySummary {
        study_instance_uid: uid.to_string(),
        patient_id: format!("PAT-{uid}"),
        patient_name: "Test^Patient".to_string(),
        accession_number: "ACC1".to_string(),
        study_date: date.to_string(),
        study_description: "Study".to_string(),
        modalities: vec![modality.to_string()],
        max_score: None,
        series: vec![SeriesSummary {
            study_instance_uid: uid.to_string(),
            series_instance_uid: format!("{uid}.1"),
            patient_id: format!("PAT-{uid}"),
            patient_name: "Test^Patient".to_string(),
            accession_number: "ACC1".to_string(),
            study_date: date.to_string(),
            study_description: "Study".to_string(),
            modality: modality.to_string(),
            body_part_examined: "CHEST".to_string(),
            series_number: 1,
            series_description: "Series".to_string(),
            instance_count: 1,
            frame_count: 10,
            rows: 64,
            columns: 64,
            spacing_x_mm: 1.0,
            spacing_y_mm: 1.0,
            spacing_z_mm: 1.0,
            window_center_default: 40.0,
            window_width_default: 400.0,
            is_volumetric: true,
            sr_text: String::new(),
            cohort_tags: tags.iter().map(|s| s.to_string()).collect(),
            thumbnail_url: None,
            score: None,
            ..Default::default()
        }],
    };

    let studies = vec![
        mk_study("1.1", "20200101", "CT", &[]),
        mk_study("1.2", "20200201", "CT", &["validated"]),
        mk_study("1.3", "20990101", "MR", &[]),
    ];
    let (cands, protected) =
        select_retention_candidates(&studies, "20250101", Some("CT"), &["validated".to_string()]);
    assert_eq!(protected, 1);
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].study_instance_uid, "1.1");
}

#[hegel::test]
fn prop_oidc_role_extraction_is_monotonic_and_fingerprint_stable(tc: TestCase) {
    let roles_pool = [
        "read",
        "viewer",
        "annotate",
        "curator",
        "tomo:admin",
        "tomo:annotate",
        "offline_access",
        "uma_authorization",
        "unknown_role",
    ];
    let n = tc.draw(gs::integers::<usize>().min_value(0).max_value(5));
    let mut chosen = Vec::with_capacity(n);
    let mut expected: Option<AuthRole> = None;
    for _ in 0..n {
        let role_str = tc.draw(gs::sampled_from(&roles_pool));
        chosen.push(role_str);
        let mapped = match role_str {
            "read" | "viewer" => Some(AuthRole::Read),
            "annotate" | "curator" | "tomo:annotate" => Some(AuthRole::Annotate),
            "tomo:admin" => Some(AuthRole::Admin),
            _ => None,
        };
        if let Some(m) = mapped {
            expected = Some(match expected {
                Some(prev) => prev.max(m),
                None => m,
            });
        }
    }

    let claims = serde_json::json!({
        "realm_access": { "roles": chosen },
    });
    assert_eq!(
        extract_oidc_role(&claims, "realm_access.roles", None),
        expected
    );

    let issuer = "https://idp.example.org/realms/tomo";
    let sub_suffix = tc.draw(gs::integers::<u64>().min_value(1).max_value(1_000_000));
    let sub = format!("subject-{sub_suffix}");
    let fp1 = oidc_actor_fingerprint(issuer, &sub);
    let fp2 = oidc_actor_fingerprint(issuer, &sub);
    assert_eq!(fp1, fp2);
    assert!(fp1.starts_with("oidc:"));
    assert_eq!(fp1.len(), 17);
}

#[hegel::test]
fn prop_sql_readonly_guard_and_format_parse(tc: TestCase) {
    let fmt_pairs = [
        ("table", QueryFormat::Table),
        ("TABLE", QueryFormat::Table),
        ("json", QueryFormat::Json),
        ("JSON", QueryFormat::Json),
        ("ndjson", QueryFormat::Ndjson),
        ("jsonl", QueryFormat::Ndjson),
        ("csv", QueryFormat::Csv),
        ("CSV", QueryFormat::Csv),
    ];
    let idx = tc.draw(
        gs::integers::<usize>()
            .min_value(0)
            .max_value(fmt_pairs.len() - 1),
    );
    let (raw, expected) = fmt_pairs[idx];
    assert_eq!(QueryFormat::parse(raw).unwrap(), expected);

    let mutating_kw = tc.draw(gs::sampled_from(&[
        "DROP", "DELETE", "INSERT", "UPDATE", "ALTER", "CREATE", "COPY", "TRUNCATE", "MERGE",
    ]));
    assert!(validate_readonly_sql(&format!("{mutating_kw} TABLE dicom_series")).is_err());

    let limit = tc.draw(gs::integers::<usize>().min_value(1).max_value(1000));
    let ok_sql = format!("SELECT modality, frame_count FROM dicom_series LIMIT {limit};");
    assert_eq!(
        validate_readonly_sql(&ok_sql).unwrap(),
        format!("SELECT modality, frame_count FROM dicom_series LIMIT {limit}")
    );
    assert!(validate_readonly_sql(&format!("{ok_sql} SELECT 1")).is_err());
}

#[hegel::test]
fn prop_wado_uri_query_validation_and_content_negotiation(tc: TestCase) {
    let valid_ct = tc.draw(gs::sampled_from(&[
        None,
        Some("application/dicom"),
        Some("image/jpeg"),
        Some("image/png"),
        Some("image/jpg, application/dicom"),
        Some("application/dicom, image/png"),
    ]));
    let req_type = tc.draw(gs::sampled_from(&["WADO", "wado", "QIDO", ""]));
    let frame = tc.draw(gs::integers::<i32>().min_value(-2).max_value(16));
    let quality = tc.draw(gs::integers::<i32>().min_value(0).max_value(110));
    let rows = tc.draw(gs::integers::<u32>().min_value(0).max_value(5000));
    let cols = tc.draw(gs::integers::<u32>().min_value(0).max_value(5000));
    let anon = tc.draw(gs::sampled_from(&[
        None,
        Some("yes"),
        Some("no"),
        Some("invalid"),
    ]));
    let accept = tc.draw(gs::sampled_from(&[
        None,
        Some("image/png"),
        Some("image/jpeg"),
        Some("application/dicom"),
        Some("application/pdf"),
    ]));

    let q = WadoUriQuery {
        requestType: Some(req_type.to_string()),
        studyUID: Some(CT_STUDY_UID.to_string()),
        seriesUID: Some(CT_SERIES_UID.to_string()),
        objectUID: Some(format!("{CT_SERIES_UID}.1")),
        contentType: valid_ct.map(str::to_string),
        anonymize: anon.map(str::to_string),
        frameNumber: Some(frame.to_string()),
        windowCenter: Some("-600".to_string()),
        windowWidth: Some("1500".to_string()),
        rows: Some(rows.to_string()),
        columns: Some(cols.to_string()),
        imageQuality: Some(quality.to_string()),
        ..WadoUriQuery::default()
    };

    let res = parse_wado_uri_request(&q, accept);
    if !req_type.eq_ignore_ascii_case("WADO") || anon == Some("invalid") {
        assert!(matches!(res, Err(WadoUriError::BadRequest(_))));
        return;
    }

    if valid_ct.is_none() && accept == Some("application/pdf") {
        assert!(matches!(res, Err(WadoUriError::NotAcceptable(_))));
        return;
    }

    let expect_dicom = match valid_ct {
        Some(s) if s.starts_with("application/dicom") => true,
        None if accept == Some("application/dicom") => true,
        _ => false,
    };

    if expect_dicom {
        let parsed = res.expect("DICOM WADO-URI request ignores rendered-only bounds");
        assert!(matches!(
            parsed.target,
            WadoUriTarget::Dicom {
                transfer_syntax: Part10TransferSyntax::ExplicitVrLittleEndian,
                ..
            }
        ));
    } else if frame < 1
        || !(1..=100).contains(&quality)
        || !(1..=4096).contains(&rows)
        || !(1..=4096).contains(&cols)
    {
        assert!(matches!(res, Err(WadoUriError::BadRequest(_))));
    } else {
        let parsed = res.expect("valid rendered WADO-URI request should succeed");
        match parsed.target {
            WadoUriTarget::Rendered {
                frame_number,
                options,
                ..
            } => {
                assert_eq!(frame_number, frame);
                assert_eq!(options.quality, quality as u8);
            }
            WadoUriTarget::Dicom { .. } => panic!("expected Rendered target"),
        }
    }
}

#[hegel::test]
fn prop_sql_csv_formatting_preserves_dimensions_and_escapes(tc: TestCase) {
    let col_count = tc.draw(gs::integers::<usize>().min_value(1).max_value(5));
    let row_count = tc.draw(gs::integers::<usize>().min_value(0).max_value(8));

    let mut columns = Vec::with_capacity(col_count);
    for c in 0..col_count {
        let name = format!("col_{c}");
        columns.push(SqlQueryColumn {
            name,
            data_type: "Utf8".to_string(),
        });
    }

    let mut rows = Vec::with_capacity(row_count);
    for _ in 0..row_count {
        let mut r = Vec::with_capacity(col_count);
        for _ in 0..col_count {
            let kind = tc.draw(gs::integers::<u8>().min_value(0).max_value(3));
            let val = match kind {
                0 => serde_json::Value::Null,
                1 => serde_json::Value::Bool(tc.draw(gs::booleans())),
                2 => serde_json::json!(
                    tc.draw(gs::integers::<i64>().min_value(-10_000).max_value(10_000))
                ),
                _ => {
                    let s = tc.draw(gs::sampled_from(&[
                        "CT",
                        "Chest, 2.5mm",
                        "Note \"RUL\"",
                        "line1\nline2",
                        "1.2.826.0.1",
                    ]));
                    serde_json::Value::String(s.to_string())
                }
            };
            r.push(val);
        }
        rows.push(r);
    }

    let res = SqlQueryResult {
        columns,
        rows,
        row_count,
        truncated: false,
        elapsed_ms: 1,
        series_version: None,
        frames_version: None,
    };

    let csv = format_sql_result_csv(&res);
    let parsed_rows = parse_csv_records_rfc4180(&csv);
    assert_eq!(parsed_rows.len(), row_count + 1);
    for row in &parsed_rows {
        assert_eq!(row.len(), col_count);
    }
}

#[hegel::test]
fn prop_move_destination_uri_parses_tls_and_plain_targets(tc: TestCase) {
    let host = tc.draw(gs::from_regex(
        r"[a-z][a-z0-9-]{1,12}(\.[a-z0-9-]{1,8}){0,2}",
    ));
    let port = tc.draw(gs::integers::<u16>().min_value(1).max_value(65535));
    let use_tls = tc.draw(gs::booleans());
    let custom_sni = tc.draw(gs::booleans());
    let sni_host = tc.draw(gs::from_regex(r"[a-z][a-z0-9-]{1,10}\.internal"));

    let raw = if !use_tls {
        format!("{host}:{port}")
    } else if custom_sni {
        format!("tls://{host}:{port}?sni={sni_host}")
    } else {
        format!("tls://{host}:{port}")
    };

    let parsed = parse_move_destination_uri(&raw).expect("valid destination should parse");
    assert_eq!(parsed.address, format!("{host}:{port}"));
    assert_eq!(parsed.use_tls, use_tls);
    if use_tls {
        let expected_sni = if custom_sni { sni_host } else { host };
        assert_eq!(
            parsed.tls_server_name.as_deref(),
            Some(expected_sni.as_str())
        );
    } else {
        assert_eq!(parsed.tls_server_name, None);
    }
}

#[hegel::test]
fn prop_webhook_hmac_and_validation_invariants(tc: TestCase) {
    let secret_a = tc.draw(gs::binary().min_size(1).max_size(128));
    let secret_b = tc.draw(gs::binary().min_size(1).max_size(128));
    tc.assume(secret_a != secret_b);
    let payload_a = tc.draw(gs::binary().max_size(256));
    let payload_b = tc.draw(gs::binary().min_size(1).max_size(256));
    tc.assume(payload_a != payload_b);

    let sig1 = hmac_sha256_hex(&secret_a, &payload_a);
    let sig1_repeat = hmac_sha256_hex(&secret_a, &payload_a);
    let sig_diff_key = hmac_sha256_hex(&secret_b, &payload_a);
    let sig_diff_payload = hmac_sha256_hex(&secret_a, &payload_b);

    assert_eq!(sig1.len(), 64);
    assert!(sig1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert_eq!(sig1, sig1_repeat);
    assert_ne!(sig1, sig_diff_key);
    assert_ne!(sig1, sig_diff_payload);

    let scheme = tc.draw(gs::sampled_from(&["http", "https"]));
    let host = tc.draw(gs::from_regex(r"[a-z][a-z0-9-]{2,12}\.example\.org"));
    let port = tc.draw(gs::integers::<u16>().min_value(1).max_value(65535));
    let path = tc.draw(gs::from_regex(r"/[a-z0-9/_-]{1,16}"));
    let valid_url = format!("{scheme}://{host}:{port}{path}");
    assert_eq!(validate_webhook_url(&valid_url).unwrap(), valid_url);

    let bad_url = tc.draw(gs::sampled_from(&[
        "",
        "   ",
        "ftp://hooks.example.org/hook",
        "https://",
        "http:///no-host",
        "https://bad host.org/hook",
    ]));
    assert!(validate_webhook_url(bad_url).is_err());

    let default_events = validate_webhook_events(&[]).unwrap();
    assert!(!default_events.is_empty());
    assert!(!default_events.contains(&"webhook.test".to_string()));
    let wildcard_events = validate_webhook_events(&["*".to_string()]).unwrap();
    assert_eq!(wildcard_events.len(), SUPPORTED_WEBHOOK_EVENTS.len());
    assert!(validate_webhook_events(&["unknown.event".to_string()]).is_err());
}

#[hegel::test]
fn prop_deid_profiles_longitudinal_dates_and_safe_private_invariants(tc: TestCase) {
    let salt1 = tc.draw(gs::from_regex(r"[A-Za-z0-9_-]{4,20}"));
    let salt2 = tc.draw(gs::from_regex(r"[A-Za-z0-9_-]{4,20}"));
    tc.assume(salt1 != salt2);
    let pid = tc.draw(gs::from_regex(r"PAT-[A-Z0-9]{4,10}"));

    let cfg_long =
        DeidConfig::enabled_with_salt(&salt1).with_profile(DeidProfile::RetainLongitudinalDates);
    let shift1 = cfg_long.patient_date_shift_days(&pid);
    assert!(shift1 != 0 && (-365..=365).contains(&shift1));
    assert_eq!(cfg_long.patient_date_shift_days(&pid), shift1);

    let y = tc.draw(gs::integers::<u16>().min_value(1940).max_value(2050));
    let m = tc.draw(gs::integers::<u8>().min_value(1).max_value(12));
    let d = tc.draw(gs::integers::<u8>().min_value(1).max_value(28));
    let date_raw = format!("{y:04}{m:02}{d:02}");
    let shifted = shift_dicom_date(&date_raw, shift1).unwrap();
    assert_eq!(shift_dicom_date(&shifted, -shift1), Some(date_raw.clone()));

    let delta_study = tc.draw(gs::integers::<i32>().min_value(1).max_value(90));
    let date_followup = shift_dicom_date(&date_raw, delta_study).unwrap();
    let shifted_followup = shift_dicom_date(&date_followup, shift1).unwrap();
    assert_eq!(
        shift_dicom_date(&shifted, delta_study),
        Some(shifted_followup)
    );

    let g = tc.draw(gs::integers::<u16>());
    let e = tc.draw(gs::integers::<u16>());
    assert_eq!(
        parse_dicom_tag_hex(&format!("({g:04X},{e:04X})")).unwrap(),
        Tag(g, e)
    );
    assert_eq!(
        parse_dicom_tag_hex(&format!("{g:04x}{e:04x}")).unwrap(),
        Tag(g, e)
    );

    // Verify safe private blocks survive RetainSafePrivate while unknown private tags strip
    let mut obj = InMemDicomObject::new_empty();
    put_str(&mut obj, tags::PATIENT_ID, VR::LO, &pid);
    obj.put_element(DataElement::new(
        Tag(0x0019, 0x0010),
        VR::LO,
        PrimitiveValue::from("TOMO_RESEARCH"),
    ));
    obj.put_element(DataElement::new(
        Tag(0x0019, 0x1001),
        VR::LO,
        PrimitiveValue::from("SafeScore=0.92"),
    ));
    obj.put_element(DataElement::new(
        Tag(0x0029, 0x0010),
        VR::LO,
        PrimitiveValue::from("UNTRUSTED_CREATOR"),
    ));
    obj.put_element(DataElement::new(
        Tag(0x0029, 0x1002),
        VR::LO,
        PrimitiveValue::from("SensitiveRaw"),
    ));

    let mut safe_obj = obj.clone();
    let cfg_safe = DeidConfig::enabled_with_salt(&salt2).with_profile(DeidProfile::RetainSafePrivate);
    cfg_safe.deidentify_dataset(&mut safe_obj, true);
    assert!(safe_obj.element_opt(Tag(0x0019, 0x0010)).unwrap().is_some());
    assert!(safe_obj.element_opt(Tag(0x0019, 0x1001)).unwrap().is_some());
    assert!(safe_obj.element_opt(Tag(0x0029, 0x0010)).unwrap().is_none());
    assert!(safe_obj.element_opt(Tag(0x0029, 0x1002)).unwrap().is_none());

    let mut basic_obj = obj;
    let cfg_basic = DeidConfig::enabled_with_salt(&salt2);
    cfg_basic.deidentify_dataset(&mut basic_obj, true);
    assert!(basic_obj.element_opt(Tag(0x0019, 0x1001)).unwrap().is_none());

    // Research custom policy parsing preserves explicit keep_tags/remove_tags overrides
    let policy = DeidPolicyFile::from_json_str(
        r#"{"profile":"research_custom","date_strategy":"retain","keep_tags":["00100040"],"remove_tags":["00080070"]}"#,
    )
    .unwrap();
    let mut cfg_custom = DeidConfig::enabled_with_salt(&salt1);
    policy.apply_to_config(&mut cfg_custom).unwrap();
    assert_eq!(cfg_custom.profile, DeidProfile::ResearchCustom);
    assert_eq!(cfg_custom.date_strategy, DeidDateStrategy::Retain);
    assert_eq!(cfg_custom.keep_tags, vec![Tag(0x0010, 0x0040)]);
    assert_eq!(cfg_custom.remove_tags, vec![Tag(0x0008, 0x0070)]);
}

#[hegel::test(test_cases = 25)]
fn pbt_nifti_volume_and_seg_roundtrip(tc: TestCase) {
    let cols = tc.draw(gs::integers::<usize>().min_value(4).max_value(16));
    let rows = tc.draw(gs::integers::<usize>().min_value(4).max_value(16));
    let slices_n = tc.draw(gs::integers::<usize>().min_value(2).max_value(6));
    let gzip = tc.draw(gs::booleans());
    let slope = tc.draw(gs::sampled_from(&[1.0_f64, 2.0]));
    let inter = tc.draw(gs::sampled_from(&[0.0_f64, -1024.0]));
    let sx = 0.75_f64;
    let sy = 1.25_f64;
    let sz = 3.0_f64;

    let mut slices = Vec::with_capacity(slices_n);
    for z in 0..slices_n {
        let mut bytes = Vec::with_capacity(cols * rows * 2);
        for y in 0..rows {
            for x in 0..cols {
                let raw: i16 = ((x + y * 3 + z * 7) % 1000) as i16 - 200;
                bytes.extend_from_slice(&raw.to_le_bytes());
            }
        }
        slices.push(NiftiSliceInput {
            sop_instance_uid: format!("1.2.3.4.{z}"),
            sop_class_uid: uids::CT_IMAGE_STORAGE.to_string(),
            rows: rows as i32,
            columns: cols as i32,
            samples_per_pixel: 1,
            bits_allocated: 16,
            pixel_representation: 1,
            rescale_slope: slope,
            rescale_intercept: inter,
            pixel_spacing_row_mm: sy,
            pixel_spacing_col_mm: sx,
            slice_thickness: sz,
            ipp: [-12.0, -24.0, -30.0 + (z as f64) * sz],
            iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            bytes,
        });
    }

    let nifti_bytes = encode_nifti_volume(&slices, gzip).unwrap();
    let decoded = decode_nifti_volume(&nifti_bytes).unwrap();
    assert_eq!(decoded.dims, [cols, rows, slices_n]);
    assert_eq!(decoded.voxels_f32.len(), cols * rows * slices_n);
    assert!((decoded.srow_x[0] + sx as f32).abs() < 1e-4);
    assert!((decoded.srow_y[1] + sy as f32).abs() < 1e-4);
    assert!((decoded.srow_z[2] - sz as f32).abs() < 1e-4);

    // Mask round-trip with binary foreground voxel -> valid DICOM SEG
    let mut mask_slices = slices.clone();
    for (z, sl) in mask_slices.iter_mut().enumerate() {
        sl.bits_allocated = 8;
        sl.pixel_representation = 0;
        sl.rescale_slope = 1.0;
        sl.rescale_intercept = 0.0;
        let mut buf = vec![0u8; cols * rows];
        if z == 0 {
            buf[0] = 1;
        }
        sl.bytes = buf;
    }
    let mask_nii = encode_nifti_volume(&mask_slices, gzip).unwrap();
    let decoded_mask = decode_nifti_volume(&mask_nii).unwrap();
    let summary = tomo::store::SeriesSummary {
        study_instance_uid: "1.2.3".to_string(),
        series_instance_uid: "1.2.3.4".to_string(),
        patient_id: "P".to_string(),
        patient_name: "N".to_string(),
        accession_number: String::new(),
        study_date: "20261206".to_string(),
        study_description: "CT".to_string(),
        modality: "CT".to_string(),
        body_part_examined: "CHEST".to_string(),
        series_number: 1,
        series_description: "Axial".to_string(),
        instance_count: slices_n as i32,
        frame_count: slices_n as i32,
        rows: rows as i32,
        columns: cols as i32,
        spacing_x_mm: sx,
        spacing_y_mm: sy,
        spacing_z_mm: sz,
        window_center_default: 40.0,
        window_width_default: 400.0,
        is_volumetric: true,
        sr_text: String::new(),
        cohort_tags: vec![],
        thumbnail_url: None,
        score: None,
        ..Default::default()
    };
    let (seg_dcm, res) = build_dicom_seg_from_nifti_mask(
        &decoded_mask,
        &summary,
        &slices,
        &NiftiSegImportOptions::default(),
    )
    .unwrap();
    assert_eq!(res.segments_created, 1);
    assert_eq!(res.seg_frames_written, 1);
    let parsed = parse_dicom_instances(&[Bytes::from(seg_dcm)]).unwrap();
    assert_eq!(parsed[0].series.modality, "SEG");
}

#[hegel::test(test_cases = 30)]
fn pbt_fhir_date_mapping_and_range_operators(tc: TestCase) {
    let year = tc.draw(gs::integers::<u16>().min_value(1990).max_value(2035));
    let month = tc.draw(gs::integers::<u8>().min_value(1).max_value(12));
    let day = tc.draw(gs::integers::<u8>().min_value(1).max_value(28));
    let ymd = format!("{year:04}{month:02}{day:02}");
    let iso = dicom_date_to_fhir(&ymd).expect("valid FHIR date");
    assert_eq!(iso, format!("{year:04}-{month:02}-{day:02}"));

    assert!(match_fhir_date_param(&ymd, &iso).unwrap());
    assert!(match_fhir_date_param(&ymd, &format!("ge{year:04}")).unwrap());
    assert!(match_fhir_date_param(&ymd, &format!("le{year:04}")).unwrap());
    assert!(!match_fhir_date_param(&ymd, &format!("ne{year:04}")).unwrap());
    assert!(match_fhir_date_param(&ymd, &format!("eq{year:04}-{month:02}")).unwrap());
    assert!(!match_fhir_date_param(&ymd, "gt2099-12-31").unwrap());
}

#[hegel::test(test_cases = 25)]
fn pbt_ups_worklist_state_invariants(tc: TestCase) {
    let list = UpsWorklist::noop();
    let study_uid = tc.draw(gs::from_regex(r"1\.2\.826\.0\.1\.[1-9][0-9]{1,5}"));
    let priority = tc.draw(gs::sampled_from(&["HIGH", "MEDIUM", "LOW"]));
    let label = tc.draw(gs::from_regex(r"[A-Z][A-Z0-9_]{2,12}"));
    let item = list
        .create(CreateUpsWorkitemRequest {
            study_instance_uid: Some(study_uid.clone()),
            priority: Some(priority.to_string()),
            worklist_label: Some(label.clone()),
            procedure_step_label: Some("PBT Task".to_string()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(item.state, UpsState::Scheduled);

    // Direct jump to COMPLETED always fails with Conflict
    assert!(matches!(
        list.change_state(
            &item.workitem_uid,
            ChangeUpsStateRequest {
                state: "COMPLETED".to_string(),
                transaction_uid: Some("2.25.1".to_string()),
                ..Default::default()
            },
            true,
        ),
        Err(UpsError::Conflict(_))
    ));

    let in_prog = list
        .change_state(
            &item.workitem_uid,
            ChangeUpsStateRequest {
                state: "IN PROGRESS".to_string(),
                transaction_uid: None,
                ..Default::default()
            },
            false,
        )
        .unwrap();
    let txn = in_prog.transaction_uid.clone().unwrap();
    let done = list
        .change_state(
            &item.workitem_uid,
            ChangeUpsStateRequest {
                state: "COMPLETED".to_string(),
                transaction_uid: Some(txn),
                ..Default::default()
            },
            true,
        )
        .unwrap();
    assert_eq!(done.state, UpsState::Completed);

    let dcm = workitem_to_dicom_json(&done);
    let reparsed = parse_create_ups_payload(&dcm, None).unwrap();
    assert_eq!(reparsed.study_instance_uid.as_deref(), Some(study_uid.as_str()));
}

#[hegel::test(test_cases = 20)]
fn pbt_parquet_cohort_export_roundtrip(tc: TestCase) {
    assert_eq!(
        negotiate_cohort_format(Some("parquet"), None).unwrap(),
        CohortFormat::Parquet
    );
    assert_eq!(
        negotiate_cohort_format(None, Some("application/vnd.apache.parquet")).unwrap(),
        CohortFormat::Parquet
    );
    let mod_code = tc.draw(gs::sampled_from(&["CT", "MR", "US"]));
    let frames = tc.draw(gs::integers::<i32>().min_value(1).max_value(256));
    let rows = vec![SeriesSummary {
        study_instance_uid: "1.2.826.0.1.3680043.10.5432.1".to_string(),
        series_instance_uid: "1.2.826.0.1.3680043.10.5432.1.1".to_string(),
        patient_id: "PAT-PBT".to_string(),
        patient_name: "Test^Patient".to_string(),
        accession_number: "ACC-1".to_string(),
        study_date: "20261206".to_string(),
        study_description: "Parquet Test".to_string(),
        modality: mod_code.to_string(),
        body_part_examined: "CHEST".to_string(),
        series_number: 1,
        series_description: "Series 1".to_string(),
        instance_count: frames,
        frame_count: frames,
        rows: 64,
        columns: 64,
        spacing_x_mm: 1.0,
        spacing_y_mm: 1.0,
        spacing_z_mm: 2.0,
        window_center_default: 40.0,
        window_width_default: 400.0,
        is_volumetric: frames > 1,
        sr_text: String::new(),
        cohort_tags: vec!["pbt".to_string()],
        thumbnail_url: None,
        score: None,
        ..Default::default()
    }];
    let pq = format_series_cohort_parquet(&rows).unwrap();
    assert_eq!(&pq[..4], b"PAR1");
    let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
        Bytes::from(pq),
    )
    .unwrap()
    .build()
    .unwrap();
    let batches: Vec<arrow_array::RecordBatch> = reader.collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 1);
}

#[hegel::test(test_cases = 20)]
fn pbt_ai_inference_connected_component_and_radiomics_invariants(tc: TestCase) {
    use tomo::inference::{
        run_builtin_inference, InferenceConfig, InferenceRequest, MODEL_CT_NODULE,
        MODEL_RADIOMICS_QC,
    };
    use tomo::nifti::NiftiSliceInput;

    let lesion_hu = tc.draw(gs::integers::<i16>().min_value(-150).max_value(200));
    let bg_hu = tc.draw(gs::integers::<i16>().min_value(-950).max_value(-650));
    let mut slices = Vec::with_capacity(4);
    for z in 0..4 {
        let mut bytes = Vec::with_capacity(12 * 12 * 2);
        for y in 0..12 {
            for x in 0..12 {
                let inside = (4..=6).contains(&x) && (4..=6).contains(&y) && (1..=2).contains(&z);
                let val: i16 = if inside { lesion_hu } else { bg_hu };
                bytes.extend_from_slice(&val.to_le_bytes());
            }
        }
        slices.push(NiftiSliceInput {
            sop_instance_uid: format!("1.2.826.0.1.555.1.{z}"),
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
            rows: 12,
            columns: 12,
            samples_per_pixel: 1,
            bits_allocated: 16,
            pixel_representation: 1,
            rescale_slope: 1.0,
            rescale_intercept: 0.0,
            pixel_spacing_row_mm: 1.0,
            pixel_spacing_col_mm: 1.0,
            slice_thickness: 2.0,
            ipp: [0.0, 0.0, f64::from(z) * 2.0],
            iop: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            bytes,
        });
    }

    let series = SeriesSummary {
        study_instance_uid: "1.2.826.0.1.555".to_string(),
        series_instance_uid: "1.2.826.0.1.555.1".to_string(),
        patient_id: "PAT-INF".to_string(),
        patient_name: "Inf^PBT".to_string(),
        accession_number: "ACC-INF".to_string(),
        study_date: "20261212".to_string(),
        study_description: "CT Inference PBT".to_string(),
        modality: "CT".to_string(),
        body_part_examined: "CHEST".to_string(),
        series_number: 1,
        series_description: "Thin CT".to_string(),
        instance_count: 4,
        frame_count: 4,
        rows: 12,
        columns: 12,
        spacing_x_mm: 1.0,
        spacing_y_mm: 1.0,
        spacing_z_mm: 2.0,
        window_center_default: -600.0,
        window_width_default: 1500.0,
        is_volumetric: true,
        sr_text: String::new(),
        cohort_tags: vec![],
        thumbnail_url: None,
        score: None,
        ..Default::default()
    };

    let res = run_builtin_inference(
        &series,
        &slices,
        &InferenceRequest {
            model_id: Some(MODEL_CT_NODULE.to_string()),
            min_hu: Some(-300.0),
            max_hu: Some(300.0),
            ..Default::default()
        },
        &InferenceConfig::default(),
    )
    .unwrap();
    assert_eq!(res.findings.len(), 1);
    assert_eq!(res.findings[0].voxel_count, 3 * 3 * 2);
    assert!((res.findings[0].mean_value - f64::from(lesion_hu)).abs() < 1e-3);
    assert_eq!(
        res.mask_volume_u8.as_ref().unwrap().len(),
        12 * 12 * 4
    );

    let qc = run_builtin_inference(
        &series,
        &slices,
        &InferenceRequest {
            model_id: Some(MODEL_RADIOMICS_QC.to_string()),
            ..Default::default()
        },
        &InferenceConfig::default(),
    )
    .unwrap();
    assert_eq!(qc.findings[0].voxel_count, 12 * 12 * 4);
    assert!(qc.mask_volume_u8.is_none());
}

#[hegel::test(test_cases = 20)]
fn pbt_gsps_fhir_task_and_jpeg_transcode_invariants(tc: TestCase) {
    use tomo::codecs::{
        encode_jpeg_baseline_frame, negotiate_wado_accept, NegotiatedTransferSyntax,
        TS_JPEG_BASELINE,
    };
    use tomo::fhir::{
        build_fhir_task, fhir_priority_to_ups, fhir_task_status_to_ups, parse_fhir_task_create,
        ups_priority_to_fhir, ups_state_to_fhir_task_status,
    };
    use tomo::gsps::{
        build_gsps_part10, parse_gsps_from_dicom_json, CreateGspsRequest, GspsTextAnnotation,
    };
    use tomo::ups::{UpsPriority, UpsState, UpsWorkitem};

    let rot_idx = tc.draw(gs::integers::<usize>().min_value(0).max_value(3));
    let rotation_deg = [0, 90, 180, 270][rot_idx];
    let invert = tc.draw(gs::booleans());
    let horizontal_flip = tc.draw(gs::booleans());
    let wc = tc.draw(gs::integers::<i32>().min_value(-800).max_value(400)) as f64;
    let ww = tc.draw(gs::integers::<i32>().min_value(50).max_value(2000)) as f64;

    let parent = SeriesSummary {
        study_instance_uid: "1.2.826.0.1.777".to_string(),
        series_instance_uid: "1.2.826.0.1.777.1".to_string(),
        patient_id: "PAT-GSPS-PBT".to_string(),
        patient_name: "Gsps^Pbt".to_string(),
        accession_number: "ACC-777".to_string(),
        study_date: "20261212".to_string(),
        study_description: "CT PBT".to_string(),
        modality: "CT".to_string(),
        body_part_examined: "CHEST".to_string(),
        series_number: 1,
        series_description: "CT Series".to_string(),
        instance_count: 1,
        frame_count: 1,
        rows: 16,
        columns: 16,
        spacing_x_mm: 1.0,
        spacing_y_mm: 1.0,
        spacing_z_mm: 2.0,
        window_center_default: -600.0,
        window_width_default: 1500.0,
        is_volumetric: false,
        sr_text: String::new(),
        cohort_tags: vec![],
        thumbnail_url: None,
        score: None,
        ..Default::default()
    };

    let gen = build_gsps_part10(
        &parent,
        &["1.2.826.0.1.777.1.1".to_string()],
        &CreateGspsRequest {
            label: "PBT_PRESET".to_string(),
            description: Some("Randomized view".to_string()),
            creator_name: Some("Tester^PBT".to_string()),
            window_center: Some(wc),
            window_width: Some(ww),
            invert,
            rotation_deg,
            horizontal_flip,
            referenced_sop_instance_uids: Vec::new(),
            text_annotations: vec![GspsTextAnnotation {
                text: "PBT Note".to_string(),
                anchor_x: Some(0.5),
                anchor_y: Some(0.25),
                bounding_box_tl: None,
                bounding_box_br: None,
            }],
            deidentify: None,
        },
    )
    .unwrap();
    let parsed_obj = dicom_object::from_reader(gen.dcm_bytes.as_slice()).unwrap();
    let json_val = dicom_json::to_value(&*parsed_obj).unwrap();
    let rt = parse_gsps_from_dicom_json(
        &gen.series_instance_uid,
        &gen.sop_instance_uid,
        &gen.study_instance_uid,
        "Randomized view",
        &json_val,
    )
    .unwrap();
    assert_eq!(rt.invert, invert);
    assert_eq!(rt.rotation_deg, rotation_deg);
    assert_eq!(rt.horizontal_flip, horizontal_flip);
    assert_eq!(rt.window_center, Some(wc));
    assert_eq!(rt.window_width, Some(ww));

    // Bijective FHIR Task <-> UPS state & priority round-trip
    let st_idx = tc.draw(gs::integers::<usize>().min_value(0).max_value(3));
    let ups_state = [
        UpsState::Scheduled,
        UpsState::InProgress,
        UpsState::Completed,
        UpsState::Canceled,
    ][st_idx];
    assert_eq!(
        fhir_task_status_to_ups(ups_state_to_fhir_task_status(ups_state)).unwrap(),
        ups_state
    );
    let pr_idx = tc.draw(gs::integers::<usize>().min_value(0).max_value(2));
    let ups_pr = [UpsPriority::High, UpsPriority::Medium, UpsPriority::Low][pr_idx];
    assert_eq!(
        fhir_priority_to_ups(ups_priority_to_fhir(ups_pr)).unwrap(),
        ups_pr
    );

    if ups_state == UpsState::Scheduled {
        let task = build_fhir_task(
            &UpsWorkitem {
                workitem_uid: "2.25.12345".to_string(),
                state: ups_state,
                transaction_uid: None,
                priority: ups_pr,
                procedure_step_label: "PBT Step".to_string(),
                worklist_label: "AI_TRIAGE".to_string(),
                study_instance_uid: "1.2.826.0.1.777".to_string(),
                series_instance_uid: None,
                patient_id: "PAT-PBT".to_string(),
                patient_name: "Pbt^Patient".to_string(),
                modality: "CT".to_string(),
                assigned_to: None,
                accession_number: None,
                scheduled_date: None,
                output_summary: None,
                cancellation_reason: None,
                created_at_unix_secs: 1_765_540_000,
                updated_at_unix_secs: 1_765_540_000,
            },
            "https://tomo.example.org",
        );
        let req = parse_fhir_task_create(&task).unwrap();
        assert_eq!(req.study_instance_uid.as_deref(), Some("1.2.826.0.1.777"));
        assert_eq!(req.priority.as_deref(), Some(ups_pr.as_str()));
    }

    // JPEG Baseline negotiation + encoding invariants (SOI FF D8, EOI FF D9, even length)
    let neg = negotiate_wado_accept(Some(&format!(
        "multipart/related; type=\"image/jpeg\"; transfer-syntax={TS_JPEG_BASELINE}"
    )))
    .unwrap();
    assert_eq!(neg.syntax, NegotiatedTransferSyntax::JpegBaseline);

    let dim = tc.draw(gs::integers::<usize>().min_value(8).max_value(24));
    let signed = tc.draw(gs::booleans());
    let mut raw16 = Vec::with_capacity(dim * dim * 2);
    for idx in 0..(dim * dim) {
        let s: i16 = if signed {
            -500 + ((idx % 120) as i16) * 5
        } else {
            ((idx % 200) as i16) * 10
        };
        raw16.extend_from_slice(&s.to_le_bytes());
    }
    let jpg = encode_jpeg_baseline_frame(&raw16, dim, dim, 1, 16, signed, 85).unwrap();
    assert!(jpg.starts_with(&[0xFF, 0xD8]));
    assert!(jpg.windows(2).any(|w| w == [0xFF, 0xD9]));
    assert_eq!(jpg.len() % 2, 0);
}

#[hegel::test(test_cases = 20)]
fn pbt_arrow_ipc_cohort_export_and_saved_sql_invariants(tc: TestCase) {
    use std::io::Cursor;

    use arrow_array::cast::AsArray;
    use tomo::export::format_series_cohort_arrow_ipc;
    use tomo::sql::{CreateSavedSqlRequest, SavedSqlStore};

    let n = tc.draw(gs::integers::<usize>().min_value(1).max_value(10));
    let mut rows = Vec::with_capacity(n);
    for idx in 0..n {
        let mod_pick = tc.draw(gs::integers::<usize>().min_value(0).max_value(2));
        let modality = ["CT", "MR", "SEG"][mod_pick].to_string();
        let fc = tc.draw(gs::integers::<i32>().min_value(1).max_value(64));
        rows.push(SeriesSummary {
            study_instance_uid: format!("1.2.826.0.1.990.{idx}"),
            series_instance_uid: format!("1.2.826.0.1.990.{idx}.1"),
            patient_id: format!("PAT-{idx:03}"),
            patient_name: "Arrow^PBT".to_string(),
            accession_number: format!("ACC-{idx}"),
            study_date: "20261212".to_string(),
            study_description: "Arrow Cohort".to_string(),
            modality,
            body_part_examined: "CHEST".to_string(),
            series_number: (idx + 1) as i32,
            series_description: format!("Series {idx}"),
            instance_count: fc,
            frame_count: fc,
            rows: 32,
            columns: 32,
            spacing_x_mm: 1.0,
            spacing_y_mm: 1.0,
            spacing_z_mm: 2.0,
            window_center_default: -600.0,
            window_width_default: 1500.0,
            is_volumetric: fc >= 3,
            sr_text: String::new(),
            cohort_tags: vec!["pbt".to_string()],
            thumbnail_url: None,
            score: None,
            ..Default::default()
        });
    }

    let bytes = format_series_cohort_arrow_ipc(&rows).unwrap();
    assert!(bytes.starts_with(b"ARROW1"));
    let reader = arrow_ipc::reader::FileReader::try_new(Cursor::new(bytes), None).unwrap();
    let batches: Vec<arrow_array::RecordBatch> = reader.collect::<Result<Vec<_>, _>>().unwrap();
    let total_rows: usize = batches.iter().map(|b| b.num_rows()).sum();
    assert_eq!(total_rows, n);
    let mod_col = batches[0]["modality"].as_string::<i32>();
    assert_eq!(mod_col.value(0), rows[0].modality);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("saved_sql.json");
    let store = SavedSqlStore::new(Some(path.clone())).unwrap();
    let lim = tc.draw(gs::integers::<usize>().min_value(1).max_value(50));
    let q = store
        .create(CreateSavedSqlRequest {
            name: format!("Top {lim} series"),
            description: None,
            sql: format!("SELECT study_instance_uid, modality FROM dicom_series LIMIT {lim}"),
        })
        .unwrap();
    let reloaded = SavedSqlStore::new(Some(path)).unwrap();
    assert!(reloaded.list().iter().any(|s| s.id == q.id));
    reloaded.delete(&q.id).unwrap();
    assert!(reloaded.list().is_empty());
}

#[hegel::test]
fn pbt_prefetch_selection_invariants(tc: TestCase) {
    use tomo::prefetch::{select_prior_studies, PrefetchPolicy, StudyCandidate};

    let max_priors = tc.draw(gs::integers::<usize>().min_value(0).max_value(5));
    let lookback_days = tc.draw(gs::integers::<u32>().min_value(1).max_value(730));
    let match_modality = tc.draw(gs::booleans());
    let match_body_part = tc.draw(gs::booleans());
    let modalities = ["CT", "MR", "MG", "CR"];
    let body_parts = ["CHEST", "BRAIN", "ABDOMEN", ""];

    let cur_mod = modalities[tc.draw(gs::integers::<usize>().min_value(0).max_value(3))];
    let cur_bp = body_parts[tc.draw(gs::integers::<usize>().min_value(0).max_value(2))];
    let current = StudyCandidate {
        study_instance_uid: "1.2.999.0".to_string(),
        patient_id: "PAT-A".to_string(),
        study_date: "20260615".to_string(),
        modality: cur_mod.to_string(),
        body_part: cur_bp.to_string(),
    };

    let n = tc.draw(gs::integers::<usize>().min_value(0).max_value(12));
    let mut candidates = Vec::with_capacity(n + 1);
    candidates.push(current.clone());
    for i in 0..n {
        if i > 0 && tc.draw(gs::booleans()) {
            let dup_idx = tc.draw(gs::integers::<usize>().min_value(1).max_value(candidates.len() - 1));
            candidates.push(candidates[dup_idx].clone());
            continue;
        }
        let uid = format!("1.2.999.{}", i + 1);
        let pat = if tc.draw(gs::integers::<u8>().min_value(0).max_value(3)) == 0 {
            "PAT-B"
        } else {
            "PAT-A"
        };
        let year = tc.draw(gs::integers::<u16>().min_value(2024).max_value(2026));
        let month = tc.draw(gs::integers::<u8>().min_value(1).max_value(12));
        let day = tc.draw(gs::integers::<u8>().min_value(1).max_value(28));
        let m = modalities[tc.draw(gs::integers::<usize>().min_value(0).max_value(3))];
        let bp = body_parts[tc.draw(gs::integers::<usize>().min_value(0).max_value(3))];
        candidates.push(StudyCandidate {
            study_instance_uid: uid,
            patient_id: pat.to_string(),
            study_date: format!("{year:04}{month:02}{day:02}"),
            modality: if m == cur_mod && tc.draw(gs::booleans()) {
                format!("{m}\\SR")
            } else {
                m.to_string()
            },
            body_part: bp.to_string(),
        });
    }

    let policy = PrefetchPolicy {
        max_priors,
        lookback_days,
        match_modality,
        match_body_part,
    };
    let plan = select_prior_studies(&current, &candidates, &policy);

    assert_eq!(plan.current_study_uid, current.study_instance_uid);
    assert!(plan.selected_prior_uids.len() <= max_priors);
    assert!(!plan.selected_prior_uids.contains(&current.study_instance_uid));

    let unique: std::collections::BTreeSet<&str> =
        plan.selected_prior_uids.iter().map(String::as_str).collect();
    assert_eq!(unique.len(), plan.selected_prior_uids.len());

    let mut prev_key: Option<(String, String)> = None;
    for uid in &plan.selected_prior_uids {
        let cand = candidates
            .iter()
            .find(|c| &c.study_instance_uid == uid)
            .unwrap();
        assert_eq!(cand.patient_id, current.patient_id);
        assert!(cand.study_date <= current.study_date);
        if match_modality {
            assert!(cand
                .modality
                .split('\\')
                .any(|part| part.trim().eq_ignore_ascii_case(&current.modality)));
        }
        if match_body_part && !cand.body_part.is_empty() {
            assert!(cand.body_part.eq_ignore_ascii_case(&current.body_part));
        }
        if let Some((ref pd, ref pu)) = prev_key {
            assert!(
                pd > &cand.study_date || (pd == &cand.study_date && pu < uid),
                "priors not sorted newest-first then UID ascending"
            );
        }
        prev_key = Some((cand.study_date.clone(), uid.clone()));
    }
}
