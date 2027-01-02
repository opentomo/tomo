use std::collections::BTreeMap;

use axum::body::Body;
use axum::extract::{FromRequest, Multipart, Path as AxumPath, Query, State};
use axum::http::header::{ACCEPT, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use axum::Json;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::dicom_ingest::{parse_dicom_instances, parse_dicom_instances_with_deid};
use crate::encapsulated_pdf::{build_encapsulated_pdf_part10, sanitize_pdf_filename};
use crate::gsps::{build_gsps_part10, CreateGspsRequest};
use crate::inference::{
    available_models, execute_inference, mask_u8_to_decoded_nifti, InferenceRequest,
    MODEL_RADIOMICS_QC,
};
use crate::kos::{build_kos_part10, rebuild_kos_part10, CreateKosRequest, KosReferencedObject};
use crate::metrics::audit_ingest;
use crate::nifti::{
    build_dicom_seg_from_nifti_mask, decode_nifti_volume, encode_nifti_volume,
    NiftiSegImportOptions,
};
use crate::render::{parse_quality_param, RenderFrameInput, RenderOptions, RenderedImageFormat};
use crate::rtstruct::{build_rtstruct_part10, CreateRtStructRequest};
use crate::sc::{build_secondary_capture_part10, CreateSecondaryCaptureRequest};
use crate::sr::{
    build_tid1500_measurement_sr, MeasurementInput, MeasurementSrRequest, MeasurementToolKind,
};
use crate::store::validate_sql_literal;
use crate::ups::{ChangeUpsStateRequest, UpsState};
use crate::wsi::{parse_wsi_pyramid_from_wado_metadata, resolve_wsi_tile_frame_number};

use super::dicomweb::render_frame_blob;
use super::etag;
use super::fhir_ups::record_ups_updated_audit_and_webhook;
use super::*;

pub(super) async fn get_series_segmentations(
    State(state): State<AppState>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let segmentations = state
        .store
        .get_series_segmentations(&study, &series)
        .await?;
    Ok(Json(serde_json::json!({
        "study_instance_uid": study,
        "referenced_series_instance_uid": series,
        "segmentations": segmentations,
    })))
}

pub(super) async fn get_series_presentation_states(
    State(state): State<AppState>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let presentation_states = state
        .store
        .get_series_presentation_states(&study, &series)
        .await?;
    Ok(Json(serde_json::json!({
        "study_instance_uid": study,
        "referenced_series_instance_uid": series,
        "presentation_states": presentation_states,
    })))
}

pub(super) async fn create_series_presentation_state(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Json(req): Json<CreateGspsRequest>,
) -> Result<Response, ApiError> {
    let parent = state
        .store
        .get_series_summary(&study, &series)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("series not found: {study}/{series}")))?;

    let ref_sops: Vec<String> = if req.referenced_sop_instance_uids.is_empty() {
        state
            .store
            .get_series_frame_descriptors(&study, &series)
            .await?
            .into_iter()
            .map(|f| f.sop_instance_uid)
            .collect()
    } else {
        req.referenced_sop_instance_uids.clone()
    };

    let deid = effective_deid(&state.config.deid, req.deidentify);
    let generated = build_gsps_part10(&parent, &ref_sops, &req).map_err(ApiError::BadRequest)?;
    let raw_bytes = Bytes::from(generated.dcm_bytes.clone());
    let parsed = tokio::task::spawn_blocking(move || {
        parse_dicom_instances_with_deid(&[raw_bytes], deid.as_ref())
    })
    .await
    .map_err(|e| ApiError::BadRequest(e.to_string()))??;

    let report = state.store.ingest(&parsed).await?;
    state.store.invalidate_cache().await;
    state
        .metrics
        .record_ingest(report.series_ingested, report.frames_ingested);
    state.metrics.record_gsps_created();
    state.audit.record(
        "gsps_created",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "study_instance_uid": generated.study_instance_uid,
            "referenced_series_uid": series,
            "pr_series_instance_uid": generated.series_instance_uid,
            "pr_sop_instance_uid": generated.sop_instance_uid,
            "label": generated.summary.label,
        }),
    );
    emit_domain_event(
        &state,
        "gsps.created",
        serde_json::json!({
            "study_instance_uid": generated.study_instance_uid,
            "referenced_series_uid": series,
            "pr_series_instance_uid": generated.series_instance_uid,
            "pr_sop_instance_uid": generated.sop_instance_uid,
            "label": generated.summary.label,
        }),
    );

    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "pr_series_instance_uid": generated.series_instance_uid,
            "pr_sop_instance_uid": generated.sop_instance_uid,
            "summary": generated.summary,
            "ingested_instances": report.series_ingested,
        })),
    )
        .into_response())
}

pub(super) async fn get_series_rtstructs(
    State(state): State<AppState>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let rtstructs = state.store.get_series_rtstructs(&study, &series).await?;
    Ok(Json(serde_json::json!({
        "study_instance_uid": study,
        "referenced_series_instance_uid": series,
        "rtstructs": rtstructs,
    })))
}

pub(super) async fn create_series_rtstruct(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Json(req): Json<CreateRtStructRequest>,
) -> Result<Response, ApiError> {
    let parent = state
        .store
        .get_series_summary(&study, &series)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("series not found: {study}/{series}")))?;

    let frames = state
        .store
        .get_series_frame_descriptors(&study, &series)
        .await?;

    let inferred_for_uid = if req.frame_of_reference_uid.is_none() {
        state
            .store
            .get_series_wado_metadata(&study, &series)
            .await
            .ok()
            .and_then(|list| {
                list.into_iter().find_map(|obj| {
                    obj.get("00200052")
                        .and_then(|e| e.get("Value"))
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|s| s.as_str())
                        .map(str::to_string)
                })
            })
    } else {
        None
    };

    let deid = effective_deid(&state.config.deid, req.deidentify);
    let generated = build_rtstruct_part10(&parent, &frames, inferred_for_uid.as_deref(), &req)
        .map_err(ApiError::BadRequest)?;
    let raw_bytes = Bytes::from(generated.dcm_bytes.clone());
    let parsed = tokio::task::spawn_blocking(move || {
        parse_dicom_instances_with_deid(&[raw_bytes], deid.as_ref())
    })
    .await
    .map_err(|e| ApiError::BadRequest(e.to_string()))??;

    let report = state.store.ingest(&parsed).await?;
    state.store.invalidate_cache().await;
    state
        .metrics
        .record_ingest(report.series_ingested, report.frames_ingested);
    state.metrics.record_rtstruct_created();
    state.audit.record(
        "rtstruct_created",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "study_instance_uid": generated.study_instance_uid,
            "referenced_series_uid": series,
            "rt_series_instance_uid": generated.series_instance_uid,
            "rt_sop_instance_uid": generated.sop_instance_uid,
            "label": generated.summary.structure_set_label,
            "roi_count": generated.summary.rois.len(),
        }),
    );
    emit_domain_event(
        &state,
        "rtstruct.created",
        serde_json::json!({
            "study_instance_uid": generated.study_instance_uid,
            "referenced_series_uid": series,
            "rt_series_instance_uid": generated.series_instance_uid,
            "rt_sop_instance_uid": generated.sop_instance_uid,
            "label": generated.summary.structure_set_label,
            "roi_count": generated.summary.rois.len(),
        }),
    );

    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "rt_series_instance_uid": generated.series_instance_uid,
            "rt_sop_instance_uid": generated.sop_instance_uid,
            "summary": generated.summary,
            "ingested_instances": report.series_ingested,
        })),
    )
        .into_response())
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct UploadPdfQuery {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    deidentify: Option<bool>,
}

pub(super) async fn get_study_documents(
    State(state): State<AppState>,
    AxumPath(study): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let documents = state.store.get_study_documents(&study).await?;
    Ok(Json(serde_json::json!({
        "study_instance_uid": study,
        "documents": documents,
    })))
}

pub(super) async fn get_study_key_objects(
    State(state): State<AppState>,
    AxumPath(study): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let key_objects = state.store.get_study_key_objects(&study).await?;
    Ok(Json(serde_json::json!({
        "study_instance_uid": study,
        "key_objects": key_objects,
    })))
}

pub(super) async fn create_study_key_object(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(study): AxumPath<String>,
    Json(req): Json<CreateKosRequest>,
) -> Result<Response, ApiError> {
    if req.references.is_empty() {
        return Err(ApiError::BadRequest(
            "KOS must reference at least one DICOM object".to_string(),
        ));
    }

    let study_parent = state
        .store
        .get_study_first_series_summary(&study)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("study not found: {study}")))?;

    let mut sop_classes: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut distinct_series: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for r in &req.references {
        if r.sop_class_uid.as_deref().is_none_or(|s| s.trim().is_empty()) {
            distinct_series.insert(r.series_instance_uid.clone());
        }
    }
    for ref_series in distinct_series {
        if let Ok(frames) = state
            .store
            .get_series_frame_descriptors(&study, &ref_series)
            .await
        {
            for f in frames {
                if !f.sop_class_uid.trim().is_empty() {
                    sop_classes.insert((ref_series.clone(), f.sop_instance_uid), f.sop_class_uid);
                }
            }
        }
    }

    let resolved_refs: Vec<KosReferencedObject> = req
        .references
        .iter()
        .map(|r| {
            let sop_class_uid = r
                .sop_class_uid
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    sop_classes
                        .get(&(r.series_instance_uid.clone(), r.sop_instance_uid.clone()))
                        .cloned()
                })
                .unwrap_or_else(|| "1.2.840.10008.5.1.4.1.1.2".to_string());
            KosReferencedObject {
                study_instance_uid: study.clone(),
                series_instance_uid: r.series_instance_uid.trim().to_string(),
                sop_instance_uid: r.sop_instance_uid.trim().to_string(),
                sop_class_uid,
                frame_numbers: r.frame_numbers.clone(),
            }
        })
        .collect();

    let deid = effective_deid(&state.config.deid, req.deidentify);
    let generated = build_kos_part10(&study_parent, &req, &resolved_refs)
        .map_err(ApiError::BadRequest)?;
    let raw_bytes = Bytes::from(generated.dcm_bytes.clone());
    let parsed = tokio::task::spawn_blocking(move || {
        parse_dicom_instances_with_deid(&[raw_bytes], deid.as_ref())
    })
    .await
    .map_err(|e| ApiError::BadRequest(e.to_string()))??;

    let report = state.store.ingest(&parsed).await?;
    state.store.invalidate_cache().await;
    state
        .metrics
        .record_ingest(report.series_ingested, report.frames_ingested);
    state.metrics.record_kos_created();
    state.audit.record(
        "kos_created",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "study_instance_uid": generated.study_instance_uid,
            "kos_series_instance_uid": generated.series_instance_uid,
            "kos_sop_instance_uid": generated.sop_instance_uid,
            "title_code": generated.summary.title.code_value,
            "title_meaning": generated.summary.title.code_meaning,
            "reference_count": generated.summary.referenced_objects.len(),
        }),
    );
    emit_domain_event(
        &state,
        "kos.created",
        serde_json::json!({
            "study_instance_uid": generated.study_instance_uid,
            "kos_series_instance_uid": generated.series_instance_uid,
            "kos_sop_instance_uid": generated.sop_instance_uid,
            "title_code": generated.summary.title.code_value,
            "title_meaning": generated.summary.title.code_meaning,
            "reference_count": generated.summary.referenced_objects.len(),
        }),
    );

    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "kos_series_instance_uid": generated.series_instance_uid,
            "kos_sop_instance_uid": generated.sop_instance_uid,
            "summary": generated.summary,
            "ingested_instances": report.series_ingested,
        })),
    )
        .into_response())
}

pub(super) async fn download_study_key_object_dicom(
    State(state): State<AppState>,
    AxumPath((study, series, sop)): AxumPath<(String, String, String)>,
) -> Result<Response, ApiError> {
    let key_objects = state.store.get_study_key_objects(&study).await?;
    let Some(summary) = key_objects
        .into_iter()
        .find(|k| k.kos_series_instance_uid == series && k.kos_sop_instance_uid == sop)
    else {
        return Err(ApiError::NotFound(format!(
            "key object selection not found: {study}/{series}/{sop}"
        )));
    };
    let kos_series = state
        .store
        .get_series_summary(&study, &series)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("KOS series not found: {study}/{series}")))?;

    let dcm_bytes = rebuild_kos_part10(&kos_series, &summary).map_err(ApiError::BadRequest)?;
    let safe_sop: String = sop
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '_' || *c == '-')
        .take(64)
        .collect();
    let filename = if safe_sop.is_empty() {
        "kos.dcm".to_string()
    } else {
        format!("kos-{safe_sop}.dcm")
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom")
        .header(
            CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        .header(axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(axum::http::header::CACHE_CONTROL, "private, no-store")
        .body(Body::from(dcm_bytes))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn get_encapsulated_pdf(
    State(state): State<AppState>,
    AxumPath((study, series, sop)): AxumPath<(String, String, String)>,
) -> Result<Response, ApiError> {
    let Some((pdf_bytes, title)) = state
        .store
        .get_encapsulated_pdf_bytes(&study, &series, &sop)
        .await?
    else {
        return Err(ApiError::NotFound(format!(
            "encapsulated PDF not found: {study}/{series}/{sop}"
        )));
    };
    let filename = sanitize_pdf_filename(&title, &sop);
    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/pdf")
        .header(
            axum::http::header::CONTENT_DISPOSITION,
            format!("inline; filename=\"{filename}\""),
        )
        .header(axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(axum::http::header::CACHE_CONTROL, "private, no-store")
        .body(Body::from(pdf_bytes))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn create_series_encapsulated_pdf(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Query(query): Query<UploadPdfQuery>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let parent = state
        .store
        .get_series_summary(&study, &series)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("series not found: {study}/{series}")))?;

    let title = query
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Clinical Document");
    let deid = effective_deid(&state.config.deid, query.deidentify);
    let generated =
        build_encapsulated_pdf_part10(&parent, title, &body, query.description.as_deref())
            .map_err(ApiError::BadRequest)?;
    let raw_bytes = Bytes::from(generated.dcm_bytes.clone());
    let parsed = tokio::task::spawn_blocking(move || {
        parse_dicom_instances_with_deid(&[raw_bytes], deid.as_ref())
    })
    .await
    .map_err(|e| ApiError::BadRequest(e.to_string()))??;

    let report = state.store.ingest(&parsed).await?;
    state.store.invalidate_cache().await;
    state
        .metrics
        .record_ingest(report.series_ingested, report.frames_ingested);
    state.metrics.record_document_created();
    state.audit.record(
        "document_created",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "study_instance_uid": generated.study_instance_uid,
            "referenced_series_uid": series,
            "doc_series_instance_uid": generated.series_instance_uid,
            "doc_sop_instance_uid": generated.sop_instance_uid,
            "byte_length": generated.summary.byte_length,
        }),
    );
    emit_domain_event(
        &state,
        "document.created",
        serde_json::json!({
            "study_instance_uid": generated.study_instance_uid,
            "referenced_series_uid": series,
            "doc_series_instance_uid": generated.series_instance_uid,
            "doc_sop_instance_uid": generated.sop_instance_uid,
            "byte_length": generated.summary.byte_length,
        }),
    );

    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "series_instance_uid": generated.series_instance_uid,
            "sop_instance_uid": generated.sop_instance_uid,
            "summary": generated.summary,
            "ingested_instances": report.series_ingested,
        })),
    )
        .into_response())
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct WsiTileQuery {
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    quality: Option<u8>,
}

pub(super) async fn get_wsi_pyramid(
    State(state): State<AppState>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let meta_list = state
        .store
        .get_series_wado_metadata(&study, &series)
        .await?;
    let Some(pyramid) = parse_wsi_pyramid_from_wado_metadata(&study, &series, &meta_list) else {
        return Err(ApiError::NotFound(format!(
            "WSI pyramid not found for series: {study}/{series}"
        )));
    };
    Ok(Json(pyramid))
}

pub(super) async fn get_wsi_tile(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((study, series, level, col, row)): AxumPath<(String, String, usize, u32, u32)>,
    Query(query): Query<WsiTileQuery>,
) -> Result<Response, ApiError> {
    let meta_list = state
        .store
        .get_series_wado_metadata(&study, &series)
        .await?;
    let Some(pyramid) = parse_wsi_pyramid_from_wado_metadata(&study, &series, &meta_list) else {
        return Err(ApiError::NotFound(format!(
            "WSI pyramid not found for series: {study}/{series}"
        )));
    };
    let Some(level_info) = pyramid.levels.get(level) else {
        return Err(ApiError::NotFound(format!("WSI level {level} not found")));
    };
    if col >= level_info.tiles_x || row >= level_info.tiles_y {
        return Err(ApiError::NotFound(format!(
            "WSI tile ({col}, {row}) out of bounds for level {level} ({}x{})",
            level_info.tiles_x, level_info.tiles_y
        )));
    }
    let Some(instance_meta) = meta_list.iter().find(|m| {
        m.get("00080018")
            .and_then(|e| e.get("Value"))
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|s| s.as_str())
            .is_some_and(|u| u.trim() == level_info.sop_instance_uid)
    }) else {
        return Err(ApiError::NotFound(format!(
            "WSI instance metadata missing for level {level}"
        )));
    };

    let Some(frame_number) = resolve_wsi_tile_frame_number(level_info, instance_meta, col, row)
    else {
        if level_info
            .dimension_organization_type
            .eq_ignore_ascii_case("TILED_SPARSE")
        {
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        return Err(ApiError::NotFound(format!(
            "WSI tile ({col}, {row}) frame not found at level {level}"
        )));
    };

    let format = match query
        .format
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => RenderedImageFormat::Png,
        Some("jpeg") | Some("jpg") => RenderedImageFormat::Jpeg,
        _ => {
            let accept = headers
                .get(ACCEPT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if accept.to_ascii_lowercase().contains("image/png")
                && !accept.to_ascii_lowercase().contains("image/jpeg")
            {
                RenderedImageFormat::Png
            } else {
                RenderedImageFormat::Jpeg
            }
        }
    };
    let quality =
        parse_quality_param(Some(query.quality.unwrap_or(85))).map_err(ApiError::BadRequest)?;
    let opts = RenderOptions {
        window: None,
        viewport: None,
        quality,
    };

    let frames_ver = state.store.current_dataset_versions().await?.1.to_string();
    let frame_key = frame_number.to_string();
    let quality_key = quality.to_string();
    let (etag_str, etag_val) = etag::build_strong_etag(&[
        &frames_ver,
        "wsi-tile",
        &study,
        &series,
        &level_info.sop_instance_uid,
        &frame_key,
        format.content_type(),
        &quality_key,
    ]);
    if etag::matches_if_none_match(&headers, &etag_str) {
        state.metrics.record_http_not_modified();
        return etag::not_modified_response(etag_val, "private, max-age=300", Some("Accept"));
    }

    let mut blobs = state
        .store
        .read_frames_for_render(
            &study,
            &series,
            &level_info.sop_instance_uid,
            &[frame_number],
        )
        .await?;
    let Some(blob) = blobs.pop() else {
        return Err(ApiError::NotFound(format!(
            "WSI tile frame {frame_number} missing in store"
        )));
    };

    let encoded = tokio::task::spawn_blocking(move || render_frame_blob(blob, format, &opts))
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .map_err(ApiError::BadRequest)?;

    state.metrics.record_wsi_tile_served();
    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, format.content_type())
        .header(axum::http::header::ETAG, etag_val)
        .header(axum::http::header::CACHE_CONTROL, "private, max-age=300")
        .header(axum::http::header::VARY, "Accept")
        .header(axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(encoded))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn create_series_secondary_capture(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Json(req): Json<CreateSecondaryCaptureRequest>,
) -> Result<Response, ApiError> {
    validate_sql_literal(&study, "study_instance_uid")?;
    validate_sql_literal(&series, "series_instance_uid")?;

    let parent = state
        .store
        .get_series_summary(&study, &series)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("series not found: {study}/{series}")))?;

    let (blob, source_sop_uid) = if let Some(ref sop_uid) = req.sop_instance_uid {
        let clean_sop = sop_uid.trim().to_string();
        let frame_num = req.frame_index.map(|i| (i + 1) as i32).unwrap_or(1);
        let mut frames = state
            .store
            .read_frames_for_render(&study, &series, &clean_sop, &[frame_num])
            .await?;
        let frame = frames.pop().ok_or_else(|| {
            ApiError::NotFound(format!(
                "missing frame {frame_num} for instance {clean_sop} in {study}/{series}"
            ))
        })?;
        (frame, clean_sop)
    } else if let Some(idx) = req.frame_index {
        let descriptors = state
            .store
            .get_series_frame_descriptors(&study, &series)
            .await?;
        let target = descriptors.get(idx).ok_or_else(|| {
            ApiError::NotFound(format!(
                "frame index {idx} out of bounds for series {study}/{series}"
            ))
        })?;
        let mut frames = state
            .store
            .read_frames_for_render(
                &study,
                &series,
                &target.sop_instance_uid,
                &[target.frame_number],
            )
            .await?;
        let frame = frames.pop().ok_or_else(|| {
            ApiError::NotFound(format!(
                "missing frame blob for index {idx} in {study}/{series}"
            ))
        })?;
        (frame, target.sop_instance_uid.clone())
    } else {
        let descriptors = state
            .store
            .get_series_frame_descriptors(&study, &series)
            .await?;
        if descriptors.is_empty() {
            return Err(ApiError::NotFound(format!(
                "no renderable frames found for series {study}/{series}"
            )));
        }
        let mid = &descriptors[descriptors.len() / 2];
        let mut frames = state
            .store
            .read_frames_for_render(&study, &series, &mid.sop_instance_uid, &[mid.frame_number])
            .await?;
        let frame = frames.pop().ok_or_else(|| {
            ApiError::NotFound(format!(
                "missing middle frame blob for series {study}/{series}"
            ))
        })?;
        (frame, mid.sop_instance_uid.clone())
    };
    let mut req = req;
    req.sop_instance_uid = Some(source_sop_uid);

    let render_input = RenderFrameInput {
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

    let deid = effective_deid(&state.config.deid, req.deidentify);
    let generated = tokio::task::spawn_blocking(move || {
        let sc = build_secondary_capture_part10(&parent, &render_input, &req)?;
        let parsed =
            parse_dicom_instances_with_deid(&[Bytes::from(sc.dcm_bytes.clone())], deid.as_ref())
                .map_err(|e| e.to_string())?;
        Ok::<_, String>((sc, parsed))
    })
    .await
    .map_err(|e| ApiError::BadRequest(e.to_string()))?
    .map_err(ApiError::BadRequest)?;

    let (sc, parsed) = generated;
    let report = state.store.ingest(&parsed).await?;
    state.store.invalidate_cache().await;
    state
        .metrics
        .record_ingest(report.series_ingested, report.frames_ingested);
    state.metrics.record_sc_created();
    state.audit.record(
        "sc_created",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "study_instance_uid": sc.study_instance_uid,
            "referenced_series_uid": sc.referenced_series_uid,
            "sc_series_instance_uid": sc.series_instance_uid,
            "sc_sop_instance_uid": sc.sop_instance_uid,
            "rows": sc.rows,
            "columns": sc.columns,
        }),
    );
    emit_domain_event(
        &state,
        "sc.created",
        serde_json::json!({
            "study_instance_uid": sc.study_instance_uid,
            "referenced_series_uid": sc.referenced_series_uid,
            "sc_series_instance_uid": sc.series_instance_uid,
            "sc_sop_instance_uid": sc.sop_instance_uid,
            "rows": sc.rows,
            "columns": sc.columns,
        }),
    );

    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "study_instance_uid": sc.study_instance_uid,
            "referenced_series_uid": sc.referenced_series_uid,
            "sc_series_instance_uid": sc.series_instance_uid,
            "sc_sop_instance_uid": sc.sop_instance_uid,
            "rows": sc.rows,
            "columns": sc.columns,
            "ingested_instances": report.series_ingested,
        })),
    )
        .into_response())
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct NiftiExportQuery {
    gzip: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct NiftiSegImportQuery {
    series_description: Option<String>,
    labels: Option<String>,
    deidentify: Option<bool>,
}

fn sanitize_filename_token(raw: &str) -> String {
    let out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "series".to_string()
    } else {
        out
    }
}

fn parse_nifti_labels_map(raw: &str) -> Result<BTreeMap<u16, String>, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(BTreeMap::new());
    }
    if trimmed.starts_with('{') {
        let parsed: BTreeMap<String, String> = serde_json::from_str(trimmed)
            .map_err(|e| ApiError::BadRequest(format!("invalid labels JSON: {e}")))?;
        let mut out = BTreeMap::new();
        for (k, v) in parsed {
            let num: u16 = k.trim().parse().map_err(|_| {
                ApiError::BadRequest(format!("invalid segment number {k:?} in labels JSON"))
            })?;
            let clean = v.trim();
            if !clean.is_empty() {
                out.insert(num, clean.to_string());
            }
        }
        return Ok(out);
    }

    let mut out = BTreeMap::new();
    for pair in trimmed.split([',', ';']) {
        let part = pair.trim();
        if part.is_empty() {
            continue;
        }
        let (k, v) = part
            .split_once(':')
            .or_else(|| part.split_once('='))
            .ok_or_else(|| {
                ApiError::BadRequest(format!(
                    "invalid label entry {part:?}: expected '1:Label' or JSON object"
                ))
            })?;
        let num: u16 = k.trim().parse().map_err(|_| {
            ApiError::BadRequest(format!("invalid segment number {:?} in labels", k.trim()))
        })?;
        let clean = v.trim();
        if !clean.is_empty() {
            out.insert(num, clean.to_string());
        }
    }
    Ok(out)
}

pub(super) async fn export_series_nifti(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Query(query): Query<NiftiExportQuery>,
) -> Result<Response, ApiError> {
    let gzip = query.gzip.unwrap_or(true);
    let (summary, slices) = state
        .store
        .read_series_volume_for_nifti(&study, &series)
        .await?;
    let frame_count = slices.len();
    let payload = tokio::task::spawn_blocking(move || encode_nifti_volume(&slices, gzip))
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))??;

    state.metrics.record_nifti_export();
    state.audit.record(
        "nifti_exported",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "study_instance_uid": summary.study_instance_uid,
            "series_instance_uid": summary.series_instance_uid,
            "frames": frame_count,
            "gzip": gzip,
            "bytes": payload.len(),
        }),
    );

    let ext = if gzip { "nii.gz" } else { "nii" };
    let content_type = if gzip {
        "application/gzip"
    } else {
        "application/octet-stream"
    };
    let filename = format!(
        "tomo-{}.{ext}",
        sanitize_filename_token(&summary.series_instance_uid)
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
        .header(
            CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        .body(Body::from(payload))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn import_nifti_segmentation(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Query(query): Query<NiftiSegImportQuery>,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> Result<Response, ApiError> {
    let is_multipart = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("multipart/form-data"));

    let mut nifti_bytes = Vec::new();
    let mut series_description = query.series_description.clone();
    let mut labels_raw = query.labels.clone();

    if is_multipart {
        let mut multipart = Multipart::from_request(req, &state)
            .await
            .map_err(|e| ApiError::BadRequest(format!("multipart error: {e}")))?;
        while let Some(field) = multipart
            .next_field()
            .await
            .map_err(|e| ApiError::BadRequest(format!("multipart field error: {e}")))?
        {
            let name = field.name().unwrap_or("").to_string();
            match name.as_str() {
                "series_description" => {
                    let text = field.text().await.map_err(|e| {
                        ApiError::BadRequest(format!("invalid series_description: {e}"))
                    })?;
                    if !text.trim().is_empty() {
                        series_description = Some(text);
                    }
                }
                "labels" => {
                    let text = field
                        .text()
                        .await
                        .map_err(|e| ApiError::BadRequest(format!("invalid labels: {e}")))?;
                    if !text.trim().is_empty() {
                        labels_raw = Some(text);
                    }
                }
                _ => {
                    let bytes = field.bytes().await.map_err(|e| {
                        ApiError::BadRequest(format!("failed reading NIfTI file: {e}"))
                    })?;
                    if !bytes.is_empty() {
                        nifti_bytes = bytes.to_vec();
                    }
                }
            }
        }
    } else {
        let body = Bytes::from_request(req, &state)
            .await
            .map_err(|e| ApiError::BadRequest(format!("failed reading request body: {e}")))?;
        nifti_bytes = body.to_vec();
    }

    if nifti_bytes.is_empty() {
        return Err(ApiError::BadRequest(
            "empty NIfTI segmentation mask payload".to_string(),
        ));
    }

    let labels = match labels_raw.as_deref() {
        Some(raw) => parse_nifti_labels_map(raw)?,
        None => BTreeMap::new(),
    };
    let (ref_series, ref_slices) = state
        .store
        .read_series_volume_for_nifti(&study, &series)
        .await?;
    let deid = effective_deid(&state.config.deid, query.deidentify);
    let deid_enabled = deid.is_some();

    let (parsed, mut result) = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
        let mask = decode_nifti_volume(&nifti_bytes)?;
        let (dcm_bytes, res) = build_dicom_seg_from_nifti_mask(
            &mask,
            &ref_series,
            &ref_slices,
            &NiftiSegImportOptions {
                series_description,
                labels,
            },
        )?;
        let parsed = parse_dicom_instances_with_deid(&[Bytes::from(dcm_bytes)], deid.as_ref())?;
        Ok((parsed, res))
    })
    .await
    .map_err(|e| ApiError::BadRequest(e.to_string()))??;

    if let Some(first) = parsed.first() {
        result.seg_series_instance_uid = first.series.series_instance_uid.clone();
    }
    let report = state.store.ingest(&parsed).await?;
    state.store.invalidate_cache().await;
    state
        .metrics
        .record_ingest(report.series_ingested, report.frames_ingested);
    state.metrics.record_nifti_seg_import();
    audit_ingest(
        "nifti_seg",
        deid_enabled,
        report.series_ingested,
        report.frames_ingested,
    );
    state.audit.record(
        "nifti_seg_imported",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "referenced_study_uid": study,
            "referenced_series_uid": series,
            "seg_series_instance_uid": result.seg_series_instance_uid,
            "segments_created": result.segments_created,
            "seg_frames_written": result.seg_frames_written,
        }),
    );
    emit_domain_event(
        &state,
        "seg.imported",
        serde_json::json!({
            "study_instance_uid": study,
            "referenced_series_uid": series,
            "seg_series_instance_uid": result.seg_series_instance_uid,
            "segments_created": result.segments_created,
            "seg_frames_written": result.seg_frames_written,
        }),
    );

    Ok((StatusCode::CREATED, Json(result)).into_response())
}

#[derive(Debug, Serialize)]
struct InferenceRunResponse {
    model_id: String,
    study_instance_uid: String,
    series_instance_uid: String,
    findings: Vec<crate::inference::DetectedFinding>,
    summary_text: String,
    execution_ms: u64,
    seg_series_instance_uid: Option<String>,
    sr_series_instance_uid: Option<String>,
    workitem_uid: Option<String>,
    workitem_state: Option<String>,
}

pub(super) async fn list_inference_models(State(state): State<AppState>) -> impl IntoResponse {
    Json(serde_json::json!({
        "models": available_models(&state.config.inference),
    }))
}

pub(super) async fn run_series_inference(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    body: Option<Json<InferenceRequest>>,
) -> Result<Response, ApiError> {
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let workitem_uid = req
        .workitem_uid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(uid) = workitem_uid.as_deref() {
        let existing = state
            .worklist
            .get(uid)
            .ok_or_else(|| ApiError::NotFound(format!("UPS workitem not found: {uid}")))?;
        if !existing.state.is_open() {
            return Err(ApiError::Conflict(format!(
                "UPS workitem {uid} is already in terminal state {}",
                existing.state.as_str()
            )));
        }
    }

    let (ref_series, ref_slices) = state
        .store
        .read_series_volume_for_nifti(&study, &series)
        .await?;
    let slice_sops: Vec<String> = ref_slices
        .iter()
        .map(|s| s.sop_instance_uid.clone())
        .collect();

    let inf = execute_inference(
        &state.config.inference,
        ref_series.clone(),
        ref_slices.clone(),
        req.clone(),
    )
    .await?;

    let deid = effective_deid(&state.config.deid, req.deidentify);
    let mut seg_series_instance_uid: Option<String> = None;
    let mut sr_series_instance_uid: Option<String> = None;

    if req.create_seg.unwrap_or(true) {
        if let Some(mask_u8) = inf.mask_volume_u8.clone() {
            let mut labels = BTreeMap::new();
            for (idx, finding) in inf.findings.iter().enumerate() {
                labels.insert((idx + 1) as u16, finding.label.clone());
            }
            let seg_desc = format!("AI {} SEG", inf.model_id);
            let seg_dims = inf.dims;
            let ref_series_c = ref_series.clone();
            let ref_slices_c = ref_slices.clone();
            let deid_c = deid.clone();

            let parsed_seg = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
                let decoded = mask_u8_to_decoded_nifti(seg_dims, mask_u8);
                let (dcm_bytes, _) = build_dicom_seg_from_nifti_mask(
                    &decoded,
                    &ref_series_c,
                    &ref_slices_c,
                    &NiftiSegImportOptions {
                        series_description: Some(seg_desc),
                        labels,
                    },
                )?;
                Ok(parse_dicom_instances_with_deid(
                    &[Bytes::from(dcm_bytes)],
                    deid_c.as_ref(),
                )?)
            })
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))??;

            let created_seg_uid = parsed_seg
                .first()
                .map(|p| p.series.series_instance_uid.clone());
            let seg_report = state.store.ingest(&parsed_seg).await?;
            state
                .metrics
                .record_ingest(seg_report.series_ingested, seg_report.frames_ingested);
            state.metrics.record_nifti_seg_import();
            seg_series_instance_uid = created_seg_uid.clone();

            if let Some(uid) = created_seg_uid {
                emit_domain_event(
                    &state,
                    "seg.imported",
                    serde_json::json!({
                        "study_instance_uid": ref_series.study_instance_uid,
                        "referenced_series_uid": ref_series.series_instance_uid,
                        "seg_series_instance_uid": uid,
                        "source": "ai_inference",
                        "model_id": inf.model_id,
                    }),
                );
            }
        }
    }

    if req.create_sr.unwrap_or(true) {
        let mut measurements: Vec<MeasurementInput> = inf
            .findings
            .iter()
            .map(|f| MeasurementInput {
                tool: if inf.model_id == MODEL_RADIOMICS_QC {
                    MeasurementToolKind::EllipticalROI
                } else {
                    MeasurementToolKind::Length
                },
                label: f.label.clone(),
                sop_instance_uid: slice_sops.get(f.slice_index).cloned(),
                frame_number: Some(1),
                slice_z_mm: Some(f.centroid_z_mm),
                length_mm: (inf.model_id != MODEL_RADIOMICS_QC).then_some(f.max_diameter_mm),
                width_mm: None,
                area_mm2: Some(f.volume_mm3),
                mean_hu: Some(f.mean_value),
                std_dev_hu: Some(f.std_dev),
                unit: Some(
                    if ref_series.modality.eq_ignore_ascii_case("CT") {
                        "HU"
                    } else {
                        "intensity"
                    }
                    .to_string(),
                ),
                points_world: Vec::new(),
            })
            .collect();

        if measurements.is_empty() {
            measurements.push(MeasurementInput {
                tool: MeasurementToolKind::EllipticalROI,
                label: format!("AI {} Summary", inf.model_id),
                sop_instance_uid: slice_sops.first().cloned(),
                frame_number: Some(1),
                slice_z_mm: ref_slices.first().map(|s| s.ipp[2]),
                length_mm: None,
                width_mm: None,
                area_mm2: Some(0.0),
                mean_hu: Some(0.0),
                std_dev_hu: Some(0.0),
                unit: Some("HU".to_string()),
                points_world: Vec::new(),
            });
        }

        let sr_req = MeasurementSrRequest {
            series_description: Some(format!("AI {} Report (TID 1500)", inf.model_id)),
            findings_note: Some(inf.summary_text.clone()),
            measurements,
            deidentify: req.deidentify,
        };
        let parent_for_sr = ref_series.clone();
        let deid_c = deid.clone();
        let parsed_sr = tokio::task::spawn_blocking(move || -> Result<_, ApiError> {
            let generated = build_tid1500_measurement_sr(&parent_for_sr, &sr_req)
                .map_err(ApiError::BadRequest)?;
            Ok(parse_dicom_instances_with_deid(
                &[Bytes::from(generated.dcm_bytes)],
                deid_c.as_ref(),
            )?)
        })
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))??;

        let created_sr_uid = parsed_sr
            .first()
            .map(|p| p.series.series_instance_uid.clone());
        let sr_report = state.store.ingest(&parsed_sr).await?;
        state
            .metrics
            .record_ingest(sr_report.series_ingested, sr_report.frames_ingested);
        sr_series_instance_uid = created_sr_uid.clone();

        if let Some(uid) = created_sr_uid {
            emit_domain_event(
                &state,
                "sr.created",
                serde_json::json!({
                    "study_instance_uid": ref_series.study_instance_uid,
                    "series_instance_uid": uid,
                    "source": "ai_inference",
                    "model_id": inf.model_id,
                }),
            );
        }
    }

    if seg_series_instance_uid.is_some() || sr_series_instance_uid.is_some() {
        state.store.invalidate_cache().await;
    }

    let mut final_workitem_state: Option<String> = None;
    if let Some(uid) = workitem_uid.as_deref() {
        if let Some(cur) = state.worklist.get(uid) {
            let txn = if cur.state == UpsState::Scheduled {
                let claimed = state.worklist.change_state(
                    uid,
                    ChangeUpsStateRequest {
                        state: "IN PROGRESS".to_string(),
                        transaction_uid: None,
                        assigned_to: Some(inf.model_id.clone()),
                        output_summary: None,
                        cancellation_reason: None,
                    },
                    false,
                )?;
                claimed.transaction_uid
            } else {
                cur.transaction_uid
            };
            let completed = state.worklist.change_state(
                uid,
                ChangeUpsStateRequest {
                    state: "COMPLETED".to_string(),
                    transaction_uid: txn,
                    assigned_to: Some(inf.model_id.clone()),
                    output_summary: Some(inf.summary_text.clone()),
                    cancellation_reason: None,
                },
                false,
            )?;
            record_ups_updated_audit_and_webhook(
                &state,
                auth_ext.as_ref().map(|Extension(c)| c),
                &completed,
            );
            final_workitem_state = Some(completed.state.as_str().to_string());
        }
    }

    state.metrics.record_inference_run(&inf.model_id, "ok");
    state.audit.record(
        "inference_run",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "model_id": inf.model_id,
            "study_instance_uid": ref_series.study_instance_uid,
            "series_instance_uid": ref_series.series_instance_uid,
            "findings_count": inf.findings.len(),
            "seg_series_instance_uid": seg_series_instance_uid,
            "sr_series_instance_uid": sr_series_instance_uid,
            "workitem_uid": workitem_uid,
        }),
    );
    emit_domain_event(
        &state,
        "inference.completed",
        serde_json::json!({
            "model_id": inf.model_id,
            "study_instance_uid": ref_series.study_instance_uid,
            "series_instance_uid": ref_series.series_instance_uid,
            "findings_count": inf.findings.len(),
            "seg_series_instance_uid": seg_series_instance_uid,
            "sr_series_instance_uid": sr_series_instance_uid,
            "workitem_uid": workitem_uid,
        }),
    );

    Ok(Json(InferenceRunResponse {
        model_id: inf.model_id,
        study_instance_uid: ref_series.study_instance_uid,
        series_instance_uid: ref_series.series_instance_uid,
        findings: inf.findings,
        summary_text: inf.summary_text,
        execution_ms: inf.execution_ms,
        seg_series_instance_uid,
        sr_series_instance_uid,
        workitem_uid,
        workitem_state: final_workitem_state,
    })
    .into_response())
}

pub(super) async fn create_measurement_sr(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Json(req): Json<MeasurementSrRequest>,
) -> Result<Response, ApiError> {
    let parent = state
        .store
        .get_series_summary(&study, &series)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("series not found: {study}/{series}")))?;

    let generated = build_tid1500_measurement_sr(&parent, &req).map_err(ApiError::BadRequest)?;
    let wants_raw_dicom = headers
        .get(ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| {
            let low = a.to_ascii_lowercase();
            low.contains("application/dicom") && !low.contains("application/dicom+json")
        });

    if wants_raw_dicom {
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/dicom")
            .header("x-series-instance-uid", &generated.series_instance_uid)
            .header("x-sop-instance-uid", &generated.sop_instance_uid)
            .body(Body::from(generated.dcm_bytes))
            .map_err(|e| ApiError::BadRequest(e.to_string()));
    }

    let raw_bytes = Bytes::from(generated.dcm_bytes);
    let parsed = tokio::task::spawn_blocking(move || parse_dicom_instances(&[raw_bytes]))
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))??;
    let sr_text = parsed
        .first()
        .map(|s| s.series.sr_text.clone())
        .unwrap_or_default();
    let report = state.store.ingest(&parsed).await?;
    state
        .metrics
        .record_ingest(report.series_ingested, report.frames_ingested);
    audit_ingest(
        "measurement_sr",
        false,
        report.series_ingested,
        report.frames_ingested,
    );
    state.audit.record(
        "ingest",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "source": "measurement_sr",
            "study_instance_uid": generated.study_instance_uid,
            "series_instance_uid": generated.series_instance_uid,
            "series_ingested": report.series_ingested,
            "frames_ingested": report.frames_ingested,
        }),
    );
    emit_domain_event(
        &state,
        "sr.created",
        serde_json::json!({
            "study_instance_uid": generated.study_instance_uid,
            "series_instance_uid": generated.series_instance_uid,
            "sop_instance_uid": generated.sop_instance_uid,
            "series_ingested": report.series_ingested,
        }),
    );

    Ok(Json(serde_json::json!({
        "study_instance_uid": generated.study_instance_uid,
        "series_instance_uid": generated.series_instance_uid,
        "sop_instance_uid": generated.sop_instance_uid,
        "sr_text": sr_text,
        "series_ingested": report.series_ingested,
        "frames_ingested": report.frames_ingested,
        "study_uids": report.study_uids,
    }))
    .into_response())
}
