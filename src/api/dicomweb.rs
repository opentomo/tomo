use std::collections::VecDeque;
use std::io;
use std::ops::Range;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{
    ACCEPT, ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    RANGE, VARY,
};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::Extension;
use bytes::Bytes;
use futures::stream;

use crate::codecs::{
    negotiate_wado_accept, transcode_frame_bytes_for_wado_with_rep, validate_wado_transcode_params,
    NegotiatedTransferSyntax,
};
use crate::deid::DeidConfig;
use crate::dicom_ingest::parse_stow_instances_with_deid;
use crate::encapsulated_pdf::ENCAPSULATED_PDF_SOP_CLASS_UID;
use crate::metrics::{audit_ingest, AppMetrics};
use crate::part10::{
    encode_reconstructed_part10, encode_reconstructed_part10_with_deid,
    negotiate_wado_instance_accept, Part10TransferSyntax,
};
use crate::qido::{
    filter_instances, filter_series, filter_studies, format_instance_qido_json,
    format_series_qido_json, format_study_qido_json, QidoQuery,
};
use crate::render::{
    negotiate_rendered_accept, parse_iccprofile_param, parse_quality_param, parse_viewport_param,
    parse_window_param, render_frame_image, RenderFrameInput, RenderOptions, RenderedImageFormat,
};
use crate::store::{
    DicomLanceStore, RenderedFrameBlob, ResolvedFrameHandle, ResolvedInstanceHandle,
};
use crate::wado_uri::{parse_wado_uri_request, WadoUriError, WadoUriQuery, WadoUriTarget};

use super::etag;
use super::fhir_ups::auto_enqueue_ups_after_ingest;
use super::gateway::maybe_spawn_auto_prefetch;
use super::*;

const WADO_BOUNDARY: &str = "tomo-boundary";
const WADO_STREAM_CHUNK_FRAMES: usize = 8;

pub fn extract_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';') {
        let trimmed = part.trim();
        if let Some((key, val)) = trimmed.split_once('=') {
            if key.trim().eq_ignore_ascii_case("boundary") {
                let val_trimmed = val.trim();
                let unquoted = val_trimmed
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(val_trimmed);
                if unquoted.is_empty() || unquoted.contains(['\r', '\n']) {
                    return None;
                }
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub fn encode_multipart_related(boundary: &str, parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for &(content_type, payload) in parts {
        let part_header = format!(
            "--{boundary}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
            payload.len()
        );
        body.extend_from_slice(part_header.as_bytes());
        body.extend_from_slice(payload);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

pub fn split_multipart_related(body: &[u8], boundary: &str) -> Vec<Bytes> {
    if boundary.is_empty() || boundary.contains(['\r', '\n']) {
        return Vec::new();
    }
    let delim = format!("--{boundary}").into_bytes();
    let mut parts = Vec::new();
    let mut pos = 0usize;

    while let Some(rel) = find_bytes(&body[pos..], &delim) {
        let start = pos + rel + delim.len();
        if start + 2 <= body.len() && &body[start..start + 2] == b"--" {
            break;
        }
        let header_start = if start + 2 <= body.len() && &body[start..start + 2] == b"\r\n" {
            start + 2
        } else if start < body.len() && body[start] == b'\n' {
            start + 1
        } else {
            start
        };

        let next_match = find_bytes(&body[header_start..], &delim);
        let has_next_delim = next_match.is_some();
        let next_delim = next_match.map(|r| header_start + r).unwrap_or(body.len());

        let segment = &body[header_start..next_delim];
        let payload_start = if let Some(idx) = find_bytes(segment, b"\r\n\r\n") {
            Some(idx + 4)
        } else {
            find_bytes(segment, b"\n\n").map(|idx| idx + 2)
        };

        if let Some(p_start) = payload_start {
            let mut p_end = segment.len();
            if has_next_delim {
                if p_end >= p_start + 2 && &segment[p_end - 2..p_end] == b"\r\n" {
                    p_end -= 2;
                } else if p_end > p_start && segment[p_end - 1] == b'\n' {
                    p_end -= 1;
                }
            }
            if p_start <= p_end {
                parts.push(Bytes::copy_from_slice(&segment[p_start..p_end]));
            }
        }
        pos = next_delim;
    }

    parts
}

pub(super) async fn stow_studies(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Query(query): Query<IngestQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    stow_instances_inner(state, auth_ext, query, headers, body, None).await
}

pub(super) async fn stow_study_instances(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(study): AxumPath<String>,
    Query(query): Query<IngestQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let trimmed = study.trim();
    if trimmed.is_empty() {
        return Err(ApiError::BadRequest(
            "target StudyInstanceUID must be non-empty".to_string(),
        ));
    }
    stow_instances_inner(
        state,
        auth_ext,
        query,
        headers,
        body,
        Some(trimmed.to_string()),
    )
    .await
}

async fn stow_instances_inner(
    state: AppState,
    auth_ext: Option<Extension<AuthContext>>,
    query: IngestQuery,
    headers: HeaderMap,
    body: Bytes,
    target_study_uid: Option<String>,
) -> Result<Response, ApiError> {
    let ct = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let buffers = if let Some(boundary) = extract_boundary(ct) {
        let parts: Vec<Bytes> = split_multipart_related(&body, &boundary)
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            return Err(ApiError::BadRequest(
                "STOW-RS multipart/related contained zero DICOM parts".to_string(),
            ));
        }
        parts
    } else if !body.is_empty() {
        vec![body]
    } else {
        return Err(ApiError::BadRequest("empty STOW-RS body".to_string()));
    };

    let deid = effective_deid(&state.config.deid, query.deidentify);
    let deid_enabled = deid.is_some();
    let target_for_parse = target_study_uid.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        parse_stow_instances_with_deid(&buffers, target_for_parse.as_deref(), deid.as_ref())
    })
    .await
    .map_err(|e| ApiError::BadRequest(e.to_string()))??;

    let (series_ingested, frames_ingested, study_uids) = if !outcome.ingested.is_empty() {
        let report = state.store.ingest(&outcome.ingested).await?;
        state
            .metrics
            .record_ingest(report.series_ingested, report.frames_ingested);
        audit_ingest(
            "stow_rs",
            deid_enabled,
            report.series_ingested,
            report.frames_ingested,
        );
        state.audit.record(
            "ingest",
            "ok",
            auth_ext.as_ref().map(|Extension(c)| c),
            serde_json::json!({
                "source": "stow_rs",
                "deidentify": deid_enabled,
                "series": report.series_ingested,
                "frames": report.frames_ingested,
            }),
        );
        emit_domain_event(
            &state,
            "study.ingested",
            serde_json::json!({
                "source": "stow_rs",
                "deidentify": deid_enabled,
                "study_uids": report.study_uids,
                "series_ingested": report.series_ingested,
                "frames_ingested": report.frames_ingested,
            }),
        );
        auto_enqueue_ups_after_ingest(&state, &report.study_uids).await;
        maybe_spawn_auto_prefetch(&state, &report.study_uids);
        (
            report.series_ingested,
            report.frames_ingested,
            report.study_uids,
        )
    } else {
        (0, 0, Vec::new())
    };

    let mut resp_map = serde_json::Map::new();
    if !study_uids.is_empty() {
        resp_map.insert(
            "00081190".to_string(),
            serde_json::json!({
                "vr": "UR",
                "Value": study_uids
                    .iter()
                    .map(|u| format!("/dicomweb/studies/{u}"))
                    .collect::<Vec<_>>(),
            }),
        );
    }
    if !outcome.referenced.is_empty() {
        let ref_items: Vec<serde_json::Value> = outcome
            .referenced
            .iter()
            .map(|r| {
                serde_json::json!({
                    "00081150": { "vr": "UI", "Value": [r.sop_class_uid] },
                    "00081155": { "vr": "UI", "Value": [r.sop_uid] },
                    "00081190": {
                        "vr": "UR",
                        "Value": [format!(
                            "/dicomweb/studies/{}/series/{}/instances/{}",
                            r.study_uid, r.series_uid, r.sop_uid
                        )]
                    }
                })
            })
            .collect();
        resp_map.insert(
            "00081199".to_string(),
            serde_json::json!({ "vr": "SQ", "Value": ref_items }),
        );
    }
    if !outcome.failed.is_empty() {
        let fail_items: Vec<serde_json::Value> = outcome
            .failed
            .iter()
            .map(|f| {
                let mut item = serde_json::Map::new();
                if let Some(ref cls) = f.sop_class_uid {
                    item.insert(
                        "00081150".to_string(),
                        serde_json::json!({ "vr": "UI", "Value": [cls] }),
                    );
                }
                if let Some(ref sop) = f.sop_uid {
                    item.insert(
                        "00081155".to_string(),
                        serde_json::json!({ "vr": "UI", "Value": [sop] }),
                    );
                }
                item.insert(
                    "00081197".to_string(),
                    serde_json::json!({ "vr": "US", "Value": [f.failure_reason] }),
                );
                serde_json::Value::Object(item)
            })
            .collect();
        resp_map.insert(
            "00081198".to_string(),
            serde_json::json!({ "vr": "SQ", "Value": fail_items }),
        );
    }
    resp_map.insert(
        "series_ingested".to_string(),
        serde_json::json!(series_ingested),
    );
    resp_map.insert(
        "frames_ingested".to_string(),
        serde_json::json!(frames_ingested),
    );

    let status = if !outcome.referenced.is_empty() && outcome.failed.is_empty() {
        StatusCode::OK
    } else if !outcome.referenced.is_empty() {
        StatusCode::ACCEPTED
    } else {
        StatusCode::CONFLICT
    };

    let resp_json = serde_json::Value::Object(resp_map);
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(
            serde_json::to_vec(&resp_json).unwrap_or_default(),
        ))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn qido_studies(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let q = QidoQuery::from_pairs(pairs).map_err(ApiError::BadRequest)?;
    let exact_mod = q.exact_modality_filter();
    let exact_pid = q
        .patient_id
        .as_deref()
        .filter(|p| !p.contains('*') && !p.contains('?') && !q.fuzzy_matching);

    let studies = if q.q.is_some() || q.mode.is_some() {
        state
            .store
            .search_series_with_mode(
                q.q.as_deref(),
                exact_mod,
                exact_pid,
                (q.limit + q.offset).max(200),
                q.mode.unwrap_or_default(),
            )
            .await?
    } else {
        let rows = state
            .store
            .query_series_rows(
                QidoQuery::single_exact_uid(q.study_instance_uid.as_deref()),
                exact_mod,
                exact_pid,
            )
            .await?;
        DicomLanceStore::group_studies(rows)
    };

    let filtered = filter_studies(studies, &q);
    let items: Vec<serde_json::Value> = filtered
        .iter()
        .map(|s| format_study_qido_json(s, &q.include_fields))
        .collect();

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(serde_json::to_vec(&items).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn handle_qido_series(
    state: &AppState,
    study_override: Option<String>,
    pairs: Vec<(String, String)>,
) -> Result<Response, ApiError> {
    let mut q = QidoQuery::from_pairs(pairs).map_err(ApiError::BadRequest)?;
    if let Some(st) = study_override {
        q.study_instance_uid = Some(st);
    }
    let exact_pid = q
        .patient_id
        .as_deref()
        .filter(|p| !p.contains('*') && !p.contains('?') && !q.fuzzy_matching);
    let rows = state
        .store
        .query_series_rows(
            QidoQuery::single_exact_uid(q.study_instance_uid.as_deref()),
            q.exact_modality_filter(),
            exact_pid,
        )
        .await?;
    let filtered = filter_series(rows, &q);
    let items: Vec<serde_json::Value> = filtered
        .iter()
        .map(|ser| format_series_qido_json(ser, &q.include_fields))
        .collect();

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(serde_json::to_vec(&items).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn qido_all_series(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    handle_qido_series(&state, None, pairs).await
}

pub(super) async fn qido_study_series(
    State(state): State<AppState>,
    AxumPath(study): AxumPath<String>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    handle_qido_series(&state, Some(study), pairs).await
}

async fn handle_qido_instances(
    state: &AppState,
    study_override: Option<String>,
    series_override: Option<String>,
    pairs: Vec<(String, String)>,
) -> Result<Response, ApiError> {
    let mut q = QidoQuery::from_pairs(pairs).map_err(ApiError::BadRequest)?;
    if let Some(st) = study_override {
        q.study_instance_uid = Some(st);
    }
    if let Some(sr) = series_override {
        q.series_instance_uid = Some(sr);
    }
    let rows = state
        .store
        .query_instances(
            QidoQuery::single_exact_uid(q.study_instance_uid.as_deref()),
            QidoQuery::single_exact_uid(q.series_instance_uid.as_deref()),
            QidoQuery::single_exact_uid(q.sop_instance_uid.as_deref()),
            QidoQuery::single_exact_uid(q.sop_class_uid.as_deref()),
            q.instance_number,
        )
        .await?;
    let filtered = filter_instances(rows, &q);
    let items: Vec<serde_json::Value> = filtered
        .iter()
        .map(|inst| format_instance_qido_json(inst, &q.include_fields))
        .collect();

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(serde_json::to_vec(&items).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn qido_all_instances(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    handle_qido_instances(&state, None, None, pairs).await
}

pub(super) async fn qido_study_instances(
    State(state): State<AppState>,
    AxumPath(study): AxumPath<String>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    handle_qido_instances(&state, Some(study), None, pairs).await
}

pub(super) async fn qido_series_instances(
    State(state): State<AppState>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    handle_qido_instances(&state, Some(study), Some(series), pairs).await
}

pub(super) fn extract_request_origin(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(axum::http::header::HOST)?.to_str().ok()?.trim();
    if host.is_empty() || host.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(',')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|s| s == "https" || s == "http")
        .unwrap_or_else(|| "http".to_string());
    Some(format!("{scheme}://{host}"))
}

fn apply_request_origin_to_bulkdata_uris(meta: &mut [serde_json::Value], headers: &HeaderMap) {
    let Some(origin) = extract_request_origin(headers) else {
        return;
    };
    for obj in meta {
        for tag in ["7FE00010", "00420011"] {
            if let Some(uri_val) = obj
                .get_mut(tag)
                .and_then(|entry| entry.as_object_mut())
                .and_then(|tag_obj| tag_obj.get_mut("BulkDataURI"))
            {
                if let Some(rel) = uri_val.as_str().filter(|s| s.starts_with('/')) {
                    *uri_val = serde_json::Value::String(format!("{origin}{rel}"));
                }
            }
        }
    }
}

pub(super) async fn wado_study_metadata(
    State(state): State<AppState>,
    AxumPath(study): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let mut meta = state.store.get_study_wado_metadata(&study).await?;
    if meta.is_empty() {
        return Err(ApiError::NotFound(format!(
            "no metadata found for study {study}"
        )));
    }
    let frames_ver = state.store.current_dataset_versions().await?.1.to_string();
    let origin = extract_request_origin(&headers).unwrap_or_default();
    let (etag_str, etag_val) =
        etag::build_strong_etag(&[&frames_ver, "wado-meta", "study", &study, &origin]);
    if etag::matches_if_none_match(&headers, &etag_str) {
        state.metrics.record_http_not_modified();
        return etag::not_modified_response(etag_val, "private, no-cache", Some("Origin, Host"));
    }
    apply_request_origin_to_bulkdata_uris(&mut meta, &headers);
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .header(ETAG, etag_val)
        .header(CACHE_CONTROL, "private, no-cache")
        .header(VARY, "Origin, Host")
        .body(Body::from(serde_json::to_vec(&meta).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn wado_series_metadata(
    State(state): State<AppState>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let mut meta = state
        .store
        .get_series_wado_metadata(&study, &series)
        .await?;
    if meta.is_empty() {
        return Err(ApiError::NotFound(format!(
            "no metadata found for series {series}"
        )));
    }
    let frames_ver = state.store.current_dataset_versions().await?.1.to_string();
    let origin = extract_request_origin(&headers).unwrap_or_default();
    let (etag_str, etag_val) =
        etag::build_strong_etag(&[&frames_ver, "wado-meta", "series", &study, &series, &origin]);
    if etag::matches_if_none_match(&headers, &etag_str) {
        state.metrics.record_http_not_modified();
        return etag::not_modified_response(etag_val, "private, no-cache", Some("Origin, Host"));
    }
    apply_request_origin_to_bulkdata_uris(&mut meta, &headers);
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .header(ETAG, etag_val)
        .header(CACHE_CONTROL, "private, no-cache")
        .header(VARY, "Origin, Host")
        .body(Body::from(serde_json::to_vec(&meta).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn wado_instance_metadata(
    State(state): State<AppState>,
    AxumPath((study, series, sop)): AxumPath<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let mut meta = state
        .store
        .get_instance_wado_metadata(&study, &series, &sop)
        .await?;
    if meta.is_empty() {
        return Err(ApiError::NotFound(format!(
            "no metadata found for instance {sop}"
        )));
    }
    let frames_ver = state.store.current_dataset_versions().await?.1.to_string();
    let origin = extract_request_origin(&headers).unwrap_or_default();
    let (etag_str, etag_val) = etag::build_strong_etag(&[
        &frames_ver,
        "wado-meta",
        "instance",
        &study,
        &series,
        &sop,
        &origin,
    ]);
    if etag::matches_if_none_match(&headers, &etag_str) {
        state.metrics.record_http_not_modified();
        return etag::not_modified_response(etag_val, "private, no-cache", Some("Origin, Host"));
    }
    apply_request_origin_to_bulkdata_uris(&mut meta, &headers);
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .header(ETAG, etag_val)
        .header(CACHE_CONTROL, "private, no-cache")
        .header(VARY, "Origin, Host")
        .body(Body::from(serde_json::to_vec(&meta).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn wado_instance_bulkdata(
    State(state): State<AppState>,
    AxumPath((study, series, sop, tag)): AxumPath<(String, String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let clean_tag = tag.trim().to_ascii_uppercase();
    if clean_tag != "7FE00010" && clean_tag != "00420011" {
        return Err(ApiError::NotFound(format!(
            "bulkdata tag {clean_tag} is not available for instance {sop}"
        )));
    }

    let (dataset, handles) = state
        .store
        .resolve_instance_handles(&study, Some(&series), Some(&sop))
        .await?;
    let Some(handle) = handles.first() else {
        return Err(ApiError::NotFound(format!(
            "no instance found for bulkdata {sop}"
        )));
    };
    if clean_tag == "7FE00010" && handle.rows <= 0 {
        return Err(ApiError::NotFound(format!(
            "instance {sop} does not contain pixel bulkdata"
        )));
    }
    if clean_tag == "00420011" && handle.sop_class_uid != ENCAPSULATED_PDF_SOP_CLASS_UID {
        return Err(ApiError::NotFound(format!(
            "instance {sop} does not contain EncapsulatedDocument bulkdata"
        )));
    }

    let accept_raw = headers
        .get(ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let has_multipart = accept_raw.contains("multipart/related");
    let (is_multipart, part_ct) = if clean_tag == "7FE00010" {
        let wants_raw_octet = accept_raw.contains("application/octet-stream") && !has_multipart;
        (!wants_raw_octet, "application/octet-stream")
    } else if accept_raw.contains("application/pdf") && !has_multipart {
        (false, "application/pdf")
    } else if accept_raw.contains("application/octet-stream") && !has_multipart {
        (false, "application/octet-stream")
    } else if accept_raw.contains("type=\"application/octet-stream\"")
        || accept_raw.contains("type=application/octet-stream")
    {
        (true, "application/octet-stream")
    } else {
        (true, "application/pdf")
    };

    let has_range = headers.contains_key(RANGE);
    let frames_ver = dataset.version().version.to_string();
    let framing_key = if is_multipart { "mp" } else { "raw" };
    let (etag_str, etag_val) = etag::build_strong_etag(&[
        &frames_ver,
        "wado-bulkdata",
        &study,
        &series,
        &sop,
        &clean_tag,
        part_ct,
        framing_key,
    ]);
    if !has_range && etag::matches_if_none_match(&headers, &etag_str) {
        state.metrics.record_http_not_modified();
        return etag::not_modified_response(etag_val, "private, max-age=300", Some("Accept"));
    }

    let input = DicomLanceStore::read_resolved_instance(&dataset, handle).await?;
    if input.frames.is_empty() {
        return Err(ApiError::NotFound(format!(
            "instance {sop} has empty bulkdata for tag {clean_tag}"
        )));
    }

    let raw_bytes: Vec<u8> = if clean_tag == "00420011" {
        input.frames.into_iter().next().unwrap_or_default()
    } else {
        let total_bytes: usize = input.frames.iter().map(Vec::len).sum();
        let mut buf = Vec::with_capacity(total_bytes);
        for frame in &input.frames {
            buf.extend_from_slice(frame);
        }
        buf
    };
    if raw_bytes.is_empty() {
        return Err(ApiError::NotFound(format!(
            "instance {sop} has empty bulkdata for tag {clean_tag}"
        )));
    }

    if has_range {
        let total_len = raw_bytes.len() as u64;
        let Some(range) = parse_range_header(&headers).filter(|r| r.start < total_len) else {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(CONTENT_RANGE, format!("bytes */{total_len}"))
                .header(ACCEPT_RANGES, "bytes")
                .header(VARY, "Accept")
                .body(Body::empty())
                .map_err(|e| ApiError::BadRequest(e.to_string()));
        };
        let start = range.start as usize;
        let end = range.end.min(total_len) as usize;
        let slice = &raw_bytes[start..end];
        let content_range = format!("bytes {start}-{}/{total_len}", end - 1);
        let (content_type, body_bytes) = if is_multipart {
            let mut body = Vec::new();
            let part_header = format!(
                "--{WADO_BOUNDARY}\r\nContent-Type: {part_ct}\r\nContent-Range: {content_range}\r\nContent-Length: {}\r\n\r\n",
                slice.len()
            );
            body.extend_from_slice(part_header.as_bytes());
            body.extend_from_slice(slice);
            body.extend_from_slice(format!("\r\n--{WADO_BOUNDARY}--\r\n").as_bytes());
            (
                format!("multipart/related; type=\"{part_ct}\"; boundary=\"{WADO_BOUNDARY}\""),
                body,
            )
        } else {
            (part_ct.to_string(), slice.to_vec())
        };
        state
            .metrics
            .record_wado_frames_bytes(body_bytes.len() as u64);
        return Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(CONTENT_TYPE, content_type)
            .header(CONTENT_RANGE, content_range)
            .header(ACCEPT_RANGES, "bytes")
            .header(CACHE_CONTROL, "private, max-age=300")
            .header(VARY, "Accept")
            .body(Body::from(body_bytes))
            .map_err(|e| ApiError::BadRequest(e.to_string()));
    }

    let (content_type, body_bytes) = if is_multipart {
        let body = encode_multipart_related(WADO_BOUNDARY, &[(part_ct, raw_bytes.as_slice())]);
        (
            format!("multipart/related; type=\"{part_ct}\"; boundary=\"{WADO_BOUNDARY}\""),
            body,
        )
    } else {
        (part_ct.to_string(), raw_bytes)
    };
    state
        .metrics
        .record_wado_frames_bytes(body_bytes.len() as u64);

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
        .header(ETAG, etag_val)
        .header(CACHE_CONTROL, "private, max-age=300")
        .header(ACCEPT_RANGES, "bytes")
        .header(VARY, "Accept")
        .body(Body::from(body_bytes))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub fn parse_range_header(headers: &HeaderMap) -> Option<Range<u64>> {
    let raw = headers.get(RANGE)?.to_str().ok()?.trim();
    let prefix = raw.get(..6)?;
    if !prefix.eq_ignore_ascii_case("bytes=") {
        return None;
    }
    let spec = &raw[6..];
    let (start_s, end_s) = spec.split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end_trimmed = end_s.trim();
    if end_trimmed.is_empty() {
        return Some(start..u64::MAX);
    }
    let end_inclusive = end_trimmed.parse::<u64>().ok()?;
    if end_inclusive < start {
        return None;
    }
    let end_exclusive = end_inclusive.checked_add(1)?;
    Some(start..end_exclusive)
}

pub fn parse_frame_numbers(frames_str: &str) -> Result<Vec<i32>, ApiError> {
    let trimmed = frames_str.trim();
    if trimmed.is_empty() {
        return Err(ApiError::BadRequest(format!(
            "invalid frame list: {frames_str}"
        )));
    }
    let mut out = Vec::new();
    for seg in trimmed.split(',') {
        let n = seg
            .trim()
            .parse::<i32>()
            .map_err(|_| ApiError::BadRequest(format!("invalid frame list: {frames_str}")))?;
        if n < 1 {
            return Err(ApiError::BadRequest(format!(
                "invalid frame number {n} in frame list: {frames_str}"
            )));
        }
        out.push(n);
    }
    Ok(out)
}

struct WadoInstanceStreamState {
    dataset: Arc<lance::Dataset>,
    metrics: Arc<AppMetrics>,
    handles: Vec<ResolvedInstanceHandle>,
    next_idx: usize,
    syntax: Part10TransferSyntax,
    part_content_type: String,
    pending: VecDeque<Bytes>,
    finished: bool,
}

async fn wado_retrieve_instances(
    state: AppState,
    headers: HeaderMap,
    study: String,
    series: Option<String>,
    sop: Option<String>,
    force_multipart: bool,
) -> Result<Response, ApiError> {
    let negotiated = negotiate_wado_instance_accept(
        headers.get(ACCEPT).and_then(|v| v.to_str().ok()),
        force_multipart,
    )
    .map_err(ApiError::NotAcceptable)?;

    let (dataset, handles) = state
        .store
        .resolve_instance_handles(&study, series.as_deref(), sop.as_deref())
        .await?;

    let frames_ver = dataset.version().version.to_string();
    let mode_key = if negotiated.multipart { "mp" } else { "single" };
    let (etag_str, etag_val) = etag::build_strong_etag(&[
        &frames_ver,
        "wado-part10",
        &study,
        series.as_deref().unwrap_or(""),
        sop.as_deref().unwrap_or(""),
        &negotiated.part_content_type,
        mode_key,
    ]);
    if etag::matches_if_none_match(&headers, &etag_str) {
        state.metrics.record_http_not_modified();
        return etag::not_modified_response(etag_val, "private, max-age=300", Some("Accept"));
    }

    if !negotiated.multipart {
        let handle = handles
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::NotFound("DICOM instance not found".to_string()))?;
        let input = DicomLanceStore::read_resolved_instance(&dataset, &handle).await?;
        let syntax = negotiated.syntax;
        let part10 =
            tokio::task::spawn_blocking(move || encode_reconstructed_part10(&input, syntax))
                .await
                .map_err(|e| ApiError::BadRequest(e.to_string()))?
                .map_err(ApiError::BadRequest)?;
        state.metrics.record_wado_part10_bytes(part10.len() as u64);
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, negotiated.part_content_type)
            .header(ETAG, etag_val)
            .header(CACHE_CONTROL, "private, max-age=300")
            .header(VARY, "Accept")
            .body(Body::from(part10))
            .map_err(|e| ApiError::BadRequest(e.to_string()));
    }

    let ct_header =
        format!("multipart/related; type=\"application/dicom\"; boundary=\"{WADO_BOUNDARY}\"");
    let stream_state = WadoInstanceStreamState {
        dataset,
        metrics: Arc::clone(&state.metrics),
        handles,
        next_idx: 0,
        syntax: negotiated.syntax,
        part_content_type: negotiated.part_content_type,
        pending: VecDeque::new(),
        finished: false,
    };

    let body_stream = stream::try_unfold(stream_state, |mut st| async move {
        loop {
            if let Some(chunk) = st.pending.pop_front() {
                return Ok::<_, io::Error>(Some((chunk, st)));
            }
            if st.finished {
                return Ok(None);
            }
            if st.next_idx >= st.handles.len() {
                st.finished = true;
                return Ok(Some((
                    Bytes::from(format!("--{WADO_BOUNDARY}--\r\n").into_bytes()),
                    st,
                )));
            }

            let handle = &st.handles[st.next_idx];
            st.next_idx += 1;
            let input = DicomLanceStore::read_resolved_instance(&st.dataset, handle)
                .await
                .map_err(|e| io::Error::other(e.to_string()))?;
            let syntax = st.syntax;
            let part10 =
                tokio::task::spawn_blocking(move || encode_reconstructed_part10(&input, syntax))
                    .await
                    .map_err(|e| io::Error::other(e.to_string()))?
                    .map_err(io::Error::other)?;
            st.metrics.record_wado_part10_bytes(part10.len() as u64);

            let part_header = format!(
                "--{WADO_BOUNDARY}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\r\n",
                st.part_content_type,
                part10.len()
            );
            st.pending.push_back(Bytes::from(part_header.into_bytes()));
            st.pending.push_back(Bytes::from(part10));
            st.pending.push_back(Bytes::from_static(b"\r\n"));
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, ct_header)
        .header(ETAG, etag_val)
        .header(CACHE_CONTROL, "private, max-age=300")
        .header(VARY, "Accept")
        .body(Body::from_stream(body_stream))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn wado_retrieve_study(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(study): AxumPath<String>,
) -> Result<Response, ApiError> {
    wado_retrieve_instances(state, headers, study, None, None, true).await
}

pub(super) async fn wado_retrieve_series(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    wado_retrieve_instances(state, headers, study, Some(series), None, true).await
}

pub(super) async fn wado_retrieve_instance(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((study, series, sop)): AxumPath<(String, String, String)>,
) -> Result<Response, ApiError> {
    wado_retrieve_instances(state, headers, study, Some(series), Some(sop), false).await
}

struct WadoFrameStreamState {
    dataset: Arc<lance::Dataset>,
    metrics: Arc<AppMetrics>,
    sop_label: String,
    handles: Vec<ResolvedFrameHandle>,
    next_idx: usize,
    byte_range: Option<Range<u64>>,
    syntax: NegotiatedTransferSyntax,
    part_content_type: String,
    pending: VecDeque<Bytes>,
    finished: bool,
}

pub(super) async fn wado_instance_frames(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((study, series, sop, frames_str)): AxumPath<(String, String, String, String)>,
) -> Result<Response, ApiError> {
    let frame_numbers = parse_frame_numbers(&frames_str)?;

    let byte_range = parse_range_header(&headers);
    let negotiated = negotiate_wado_accept(headers.get(ACCEPT).and_then(|v| v.to_str().ok()))
        .map_err(ApiError::NotAcceptable)?;
    let is_byte_range = byte_range.is_some();
    if is_byte_range && negotiated.syntax.is_compressed() {
        return Err(ApiError::NotAcceptable(
            "HTTP Range requests require an uncompressed transfer syntax (1.2.840.10008.1.2.1)"
                .to_string(),
        ));
    }

    let (dataset, handles) = state
        .store
        .resolve_frame_handles(&study, &series, &sop, &frame_numbers)
        .await?;

    for h in &handles {
        validate_wado_transcode_params(
            h.rows.max(0) as usize,
            h.columns.max(0) as usize,
            h.samples_per_pixel.max(0) as usize,
            h.bits_allocated.max(0) as usize,
            negotiated.syntax,
            is_byte_range,
        )
        .map_err(ApiError::NotAcceptable)?;
    }

    let frames_etag = if !is_byte_range {
        let ver = dataset.version().version.to_string();
        let (etag_str, etag_val) = etag::build_strong_etag(&[
            &ver,
            "wado-frames",
            &study,
            &series,
            &sop,
            &frames_str,
            &negotiated.part_content_type,
        ]);
        if etag::matches_if_none_match(&headers, &etag_str) {
            state.metrics.record_http_not_modified();
            return etag::not_modified_response(
                etag_val,
                "private, max-age=300",
                Some("Accept"),
            );
        }
        Some(etag_val)
    } else {
        None
    };

    let ct_header = format!(
        "multipart/related; type=\"{}\"; boundary=\"{WADO_BOUNDARY}\"",
        negotiated.multipart_type
    );
    let stream_state = WadoFrameStreamState {
        dataset,
        metrics: Arc::clone(&state.metrics),
        sop_label: sop,
        handles,
        next_idx: 0,
        byte_range,
        syntax: negotiated.syntax,
        part_content_type: negotiated.part_content_type,
        pending: VecDeque::new(),
        finished: false,
    };

    let body_stream = stream::try_unfold(stream_state, |mut st| async move {
        loop {
            if let Some(chunk) = st.pending.pop_front() {
                return Ok::<_, io::Error>(Some((chunk, st)));
            }
            if st.finished {
                return Ok(None);
            }
            if st.next_idx >= st.handles.len() {
                st.finished = true;
                return Ok(Some((
                    Bytes::from(format!("--{WADO_BOUNDARY}--\r\n").into_bytes()),
                    st,
                )));
            }

            let end = (st.next_idx + WADO_STREAM_CHUNK_FRAMES).min(st.handles.len());
            let chunk_handles = &st.handles[st.next_idx..end];
            st.next_idx = end;
            let raw_frames = DicomLanceStore::read_resolved_frame_chunk(
                &st.dataset,
                &st.sop_label,
                chunk_handles,
                st.byte_range.as_ref(),
            )
            .await
            .map_err(|e| io::Error::other(e.to_string()))?;

            let range_active = st.byte_range.is_some();
            for (handle, raw_bytes) in chunk_handles.iter().zip(raw_frames) {
                let encoded = transcode_frame_bytes_for_wado_with_rep(
                    raw_bytes,
                    handle.rows.max(0) as usize,
                    handle.columns.max(0) as usize,
                    handle.samples_per_pixel.max(0) as usize,
                    handle.bits_allocated.max(0) as usize,
                    handle.pixel_representation == 1,
                    st.syntax,
                    range_active,
                )
                .map_err(io::Error::other)?;
                st.metrics.record_wado_frames_bytes(encoded.len() as u64);
                let part_header = format!(
                    "--{WADO_BOUNDARY}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\r\n",
                    st.part_content_type,
                    encoded.len()
                );
                st.pending.push_back(Bytes::from(part_header.into_bytes()));
                st.pending.push_back(Bytes::from(encoded));
                st.pending.push_back(Bytes::from_static(b"\r\n"));
            }
        }
    });

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, ct_header)
        .header(VARY, "Accept");
    if let Some(etag_val) = frames_etag {
        builder = builder
            .header(ETAG, etag_val)
            .header(CACHE_CONTROL, "private, max-age=300");
    }
    builder
        .body(Body::from_stream(body_stream))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

fn parse_rendered_options(query: &RenderedQuery) -> Result<RenderOptions, ApiError> {
    parse_iccprofile_param(query.iccprofile.as_deref()).map_err(ApiError::BadRequest)?;
    let window = match query
        .window
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(parse_window_param(raw).map_err(ApiError::BadRequest)?),
        None => None,
    };
    let viewport = match query
        .viewport
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(parse_viewport_param(raw).map_err(ApiError::BadRequest)?),
        None => None,
    };
    let quality = parse_quality_param(query.quality).map_err(ApiError::BadRequest)?;
    Ok(RenderOptions {
        window,
        viewport,
        quality,
    })
}

pub(super) fn render_frame_blob(
    blob: RenderedFrameBlob,
    format: RenderedImageFormat,
    opts: &RenderOptions,
) -> Result<Vec<u8>, String> {
    let input = RenderFrameInput {
        rows: blob.rows,
        columns: blob.columns,
        samples_per_pixel: blob.samples_per_pixel,
        bits_allocated: blob.bits_allocated,
        pixel_representation: blob.pixel_representation,
        photometric_interpretation: blob.photometric_interpretation,
        rescale_slope: blob.rescale_slope,
        rescale_intercept: blob.rescale_intercept,
        window_center: blob.window_center,
        window_width: blob.window_width,
        bytes: blob.bytes,
    };
    render_frame_image(&input, format, opts)
}

async fn render_blobs_to_response(
    state: &AppState,
    blobs: Vec<RenderedFrameBlob>,
    headers: &HeaderMap,
    query: &RenderedQuery,
    force_multipart: bool,
    etag_scope: &[&str],
) -> Result<Response, ApiError> {
    let opts = parse_rendered_options(query)?;
    let negotiated = negotiate_rendered_accept(
        headers.get(ACCEPT).and_then(|v| v.to_str().ok()),
        force_multipart,
    )
    .map_err(ApiError::NotAcceptable)?;

    let frames_ver = state.store.current_dataset_versions().await?.1.to_string();
    let window_key = opts
        .window
        .map(|w| format!("{}:{}", w.center, w.width))
        .unwrap_or_default();
    let viewport_key = opts
        .viewport
        .map(|v| format!("{}x{}", v.width, v.height))
        .unwrap_or_default();
    let quality_key = opts.quality.to_string();
    let multipart_key = if negotiated.multipart { "mp" } else { "single" };
    let mut parts: Vec<&str> = Vec::with_capacity(etag_scope.len() + 6);
    parts.push(&frames_ver);
    parts.extend_from_slice(etag_scope);
    parts.push(negotiated.format.content_type());
    parts.push(multipart_key);
    parts.push(&window_key);
    parts.push(&viewport_key);
    parts.push(&quality_key);
    let (etag_str, etag_val) = etag::build_strong_etag(&parts);
    if etag::matches_if_none_match(headers, &etag_str) {
        state.metrics.record_http_not_modified();
        return etag::not_modified_response(etag_val, "private, max-age=300", Some("Accept"));
    }

    let rendered_parts = tokio::task::spawn_blocking(move || -> Result<Vec<Vec<u8>>, String> {
        let mut out = Vec::with_capacity(blobs.len());
        for blob in blobs {
            out.push(render_frame_blob(blob, negotiated.format, &opts)?);
        }
        Ok(out)
    })
    .await
    .map_err(|e| ApiError::BadRequest(e.to_string()))?
    .map_err(ApiError::BadRequest)?;

    let part_ct = negotiated.format.content_type();
    if negotiated.multipart {
        let refs: Vec<(&str, &[u8])> = rendered_parts
            .iter()
            .map(|bytes| (part_ct, bytes.as_slice()))
            .collect();
        let body = encode_multipart_related(WADO_BOUNDARY, &refs);
        let ct_header =
            format!("multipart/related; type=\"{part_ct}\"; boundary=\"{WADO_BOUNDARY}\"");
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, ct_header)
            .header(ETAG, etag_val)
            .header(CACHE_CONTROL, "private, max-age=300")
            .header(VARY, "Accept")
            .body(Body::from(body))
            .map_err(|e| ApiError::BadRequest(e.to_string()))
    } else {
        let payload = rendered_parts.into_iter().next().unwrap_or_default();
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, part_ct)
            .header(ETAG, etag_val)
            .header(CACHE_CONTROL, "private, max-age=300")
            .header(VARY, "Accept")
            .body(Body::from(payload))
            .map_err(|e| ApiError::BadRequest(e.to_string()))
    }
}

pub(super) async fn wado_study_rendered(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RenderedQuery>,
    AxumPath(study): AxumPath<String>,
) -> Result<Response, ApiError> {
    let rep = state
        .store
        .read_study_representative_frame_for_render(&study)
        .await?;
    render_blobs_to_response(
        &state,
        vec![rep],
        &headers,
        &query,
        false,
        &["wado-rendered", "study", &study],
    )
    .await
}

pub(super) async fn wado_series_rendered(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RenderedQuery>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    let mid = state
        .store
        .read_series_middle_frame_for_render(&study, &series)
        .await?;
    render_blobs_to_response(
        &state,
        vec![mid],
        &headers,
        &query,
        false,
        &["wado-rendered", "series", &study, &series],
    )
    .await
}

pub(super) async fn wado_instance_rendered(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RenderedQuery>,
    AxumPath((study, series, sop)): AxumPath<(String, String, String)>,
) -> Result<Response, ApiError> {
    let blobs = state
        .store
        .read_frames_for_render(&study, &series, &sop, &[1])
        .await?;
    render_blobs_to_response(
        &state,
        blobs,
        &headers,
        &query,
        false,
        &["wado-rendered", "instance", &study, &series, &sop],
    )
    .await
}

pub(super) async fn wado_frames_rendered(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RenderedQuery>,
    AxumPath((study, series, sop, frames_str)): AxumPath<(String, String, String, String)>,
) -> Result<Response, ApiError> {
    let frame_numbers = parse_frame_numbers(&frames_str)?;
    let force_multipart = frame_numbers.len() > 1;
    let blobs = state
        .store
        .read_frames_for_render(&study, &series, &sop, &frame_numbers)
        .await?;
    render_blobs_to_response(
        &state,
        blobs,
        &headers,
        &query,
        force_multipart,
        &["wado-rendered", "frames", &study, &series, &sop, &frames_str],
    )
    .await
}

pub(super) async fn wado_uri_retrieve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WadoUriQuery>,
) -> Result<Response, ApiError> {
    let accept = headers.get(ACCEPT).and_then(|v| v.to_str().ok());
    let parsed = parse_wado_uri_request(&query, accept).map_err(|e| match e {
        WadoUriError::BadRequest(msg) => ApiError::BadRequest(msg),
        WadoUriError::NotAcceptable(msg) => ApiError::NotAcceptable(msg),
    })?;

    match parsed.target {
        WadoUriTarget::Dicom {
            transfer_syntax,
            anonymize,
        } => {
            let (dataset, handles) = state
                .store
                .resolve_instance_handles(
                    &parsed.study_uid,
                    Some(&parsed.series_uid),
                    Some(&parsed.object_uid),
                )
                .await?;
            let handle = handles
                .into_iter()
                .next()
                .ok_or_else(|| ApiError::NotFound("DICOM instance not found".to_string()))?;
            let input = DicomLanceStore::read_resolved_instance(&dataset, &handle).await?;
            let apply_deid = anonymize || state.config.deid.enabled;
            let deid_cfg = DeidConfig {
                enabled: apply_deid,
                ..state.config.deid.clone()
            };
            let part10 = tokio::task::spawn_blocking(move || {
                if deid_cfg.enabled {
                    encode_reconstructed_part10_with_deid(&input, transfer_syntax, Some(&deid_cfg))
                        .map(|(bytes, _, _, _)| bytes)
                } else {
                    encode_reconstructed_part10(&input, transfer_syntax)
                }
            })
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?
            .map_err(ApiError::BadRequest)?;
            state.metrics.record_wado_part10_bytes(part10.len() as u64);
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/dicom")
                .header(
                    CONTENT_DISPOSITION,
                    format!("inline; filename=\"{}.dcm\"", parsed.object_uid),
                )
                .header(VARY, "Accept")
                .body(Body::from(part10))
                .map_err(|e| ApiError::BadRequest(e.to_string()))
        }
        WadoUriTarget::Rendered {
            format,
            frame_number,
            options,
        } => {
            let blobs = state
                .store
                .read_frames_for_render(
                    &parsed.study_uid,
                    &parsed.series_uid,
                    &parsed.object_uid,
                    &[frame_number],
                )
                .await?;
            let blob = blobs
                .into_iter()
                .next()
                .ok_or_else(|| ApiError::NotFound("DICOM frame not found".to_string()))?;
            let frames_ver = state.store.current_dataset_versions().await?.1.to_string();
            let frame_key = frame_number.to_string();
            let window_key = options
                .window
                .map(|w| format!("{}:{}", w.center, w.width))
                .unwrap_or_default();
            let viewport_key = options
                .viewport
                .map(|v| format!("{}x{}", v.width, v.height))
                .unwrap_or_default();
            let quality_key = options.quality.to_string();
            let (etag_str, etag_val) = etag::build_strong_etag(&[
                &frames_ver,
                "wado-uri",
                &parsed.study_uid,
                &parsed.series_uid,
                &parsed.object_uid,
                &frame_key,
                format.content_type(),
                &window_key,
                &viewport_key,
                &quality_key,
            ]);
            if etag::matches_if_none_match(&headers, &etag_str) {
                state.metrics.record_http_not_modified();
                return etag::not_modified_response(
                    etag_val,
                    "private, max-age=300",
                    Some("Accept"),
                );
            }
            let payload =
                tokio::task::spawn_blocking(move || render_frame_blob(blob, format, &options))
                    .await
                    .map_err(|e| ApiError::BadRequest(e.to_string()))?
                    .map_err(ApiError::BadRequest)?;
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, format.content_type())
                .header(ETAG, etag_val)
                .header(CACHE_CONTROL, "private, max-age=300")
                .header(VARY, "Accept")
                .body(Body::from(payload))
                .map_err(|e| ApiError::BadRequest(e.to_string()))
        }
    }
}

fn with_default_thumbnail_viewport(mut query: RenderedQuery) -> RenderedQuery {
    if query
        .viewport
        .as_deref()
        .is_none_or(|v| v.trim().is_empty())
    {
        query.viewport = Some("128,128".to_string());
    }
    query
}

pub(super) async fn wado_study_thumbnail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RenderedQuery>,
    AxumPath(study): AxumPath<String>,
) -> Result<Response, ApiError> {
    let thumb_query = with_default_thumbnail_viewport(query);
    let rep = state
        .store
        .read_study_representative_frame_for_render(&study)
        .await?;
    render_blobs_to_response(
        &state,
        vec![rep],
        &headers,
        &thumb_query,
        false,
        &["wado-thumb", "study", &study],
    )
    .await
}

pub(super) async fn wado_series_thumbnail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RenderedQuery>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    let thumb_query = with_default_thumbnail_viewport(query);
    let mid = state
        .store
        .read_series_middle_frame_for_render(&study, &series)
        .await?;
    render_blobs_to_response(
        &state,
        vec![mid],
        &headers,
        &thumb_query,
        false,
        &["wado-thumb", "series", &study, &series],
    )
    .await
}

pub(super) async fn wado_instance_thumbnail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RenderedQuery>,
    AxumPath((study, series, sop)): AxumPath<(String, String, String)>,
) -> Result<Response, ApiError> {
    let thumb_query = with_default_thumbnail_viewport(query);
    let blobs = state
        .store
        .read_frames_for_render(&study, &series, &sop, &[1])
        .await?;
    render_blobs_to_response(
        &state,
        blobs,
        &headers,
        &thumb_query,
        false,
        &["wado-thumb", "instance", &study, &series, &sop],
    )
    .await
}

pub(super) async fn wado_frames_thumbnail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RenderedQuery>,
    AxumPath((study, series, sop, frames_str)): AxumPath<(String, String, String, String)>,
) -> Result<Response, ApiError> {
    let frame_numbers = parse_frame_numbers(&frames_str)?;
    let force_multipart = frame_numbers.len() > 1;
    let thumb_query = with_default_thumbnail_viewport(query);
    let blobs = state
        .store
        .read_frames_for_render(&study, &series, &sop, &frame_numbers)
        .await?;
    render_blobs_to_response(
        &state,
        blobs,
        &headers,
        &thumb_query,
        force_multipart,
        &["wado-thumb", "frames", &study, &series, &sop, &frames_str],
    )
    .await
}
