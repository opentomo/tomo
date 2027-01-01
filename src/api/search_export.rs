use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::{Multipart, Path as AxumPath, Query, State};
use axum::http::header::{ACCEPT, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, ETAG, VARY};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use axum::Json;
use bytes::Bytes;
use serde::Deserialize;

use crate::deid::DeidConfig;
use crate::dicom_ingest::{
    decode_query_image_to_frame, parse_dicom_instances_with_deid, MAX_QUERY_IMAGE_BYTES,
};
use crate::export::{
    format_cohort_ndjson, format_frames_cohort_arrow_ipc, format_frames_cohort_csv,
    format_frames_cohort_parquet, format_series_cohort_arrow_ipc, format_series_cohort_csv,
    format_series_cohort_parquet, negotiate_cohort_format, CohortFormat,
};
use crate::metrics::{
    audit_bulk_tags_updated, audit_cohort_export, audit_directory_ingest_blocked, audit_ingest,
    audit_series_tags_updated,
};
use crate::phantom::generate_phantom_dicom_files;
use crate::qido::match_dicom_date_range;
use crate::sql::{
    execute_store_sql, format_sql_result_csv, CreateSavedSqlRequest, SavedSqlError, SqlQueryError,
    StoreSqlOptions, DEFAULT_SQL_MAX_ROWS, DEFAULT_SQL_TIMEOUT_MS,
};
use crate::store::{validate_cohort_tag, DicomLanceStore, IngestReport, SearchFilters};

use super::etag;
use super::fhir_ups::auto_enqueue_ups_after_ingest;
use super::gateway::maybe_spawn_auto_prefetch;
use super::*;

#[derive(Debug, Deserialize, Default)]
pub struct SeriesExportQuery {
    pub format: Option<String>,
    pub version: Option<u64>,
    pub study_uid: Option<String>,
    pub modality: Option<String>,
    pub patient_id: Option<String>,
    pub study_date: Option<String>,
    pub tag: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
pub struct FramesExportQuery {
    pub format: Option<String>,
    pub version: Option<u64>,
    pub study_uid: Option<String>,
    pub series_uid: Option<String>,
    pub modality: Option<String>,
    pub limit: Option<usize>,
}

pub(super) async fn get_dataset_versions(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    let versions = state.store.list_dataset_versions().await?;
    Ok(Json(versions))
}

pub(super) async fn export_series_cohort(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<SeriesExportQuery>,
) -> Result<Response, ApiError> {
    let format = negotiate_cohort_format(
        query.format.as_deref(),
        headers.get(ACCEPT).and_then(|v| v.to_str().ok()),
    )
    .map_err(ApiError::BadRequest)?;

    let (resolved_version, mut rows) = state
        .store
        .query_series_rows_at_version(
            query.version,
            query.study_uid.as_deref(),
            query.modality.as_deref(),
            query.patient_id.as_deref(),
        )
        .await?;

    if let Some(date_filter) = query
        .study_date
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        rows.retain(|r| match_dicom_date_range(date_filter, &r.study_date));
    }
    if let Some(tag_raw) = query
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let safe_tag = validate_cohort_tag(tag_raw)?;
        rows.retain(|r| r.cohort_tags.iter().any(|t| t == &safe_tag));
    }
    if let Some(lim) = query.limit {
        rows.truncate(lim.clamp(1, 100_000));
    }

    let payload = match format {
        CohortFormat::Csv => format_series_cohort_csv(&rows).into_bytes(),
        CohortFormat::Ndjson => format_cohort_ndjson(&rows)
            .map_err(|e| ApiError::BadRequest(e.to_string()))?
            .into_bytes(),
        CohortFormat::Json => {
            serde_json::to_vec(&rows).map_err(|e| ApiError::BadRequest(e.to_string()))?
        }
        CohortFormat::Parquet => {
            format_series_cohort_parquet(&rows).map_err(ApiError::BadRequest)?
        }
        CohortFormat::ArrowIpc => {
            format_series_cohort_arrow_ipc(&rows).map_err(ApiError::BadRequest)?
        }
    };

    audit_cohort_export("series", format.as_str(), resolved_version, rows.len());
    state.audit.record(
        "cohort_export",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "table": "series",
            "format": format.as_str(),
            "version": resolved_version,
            "rows": rows.len(),
        }),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, format.content_type())
        .header(
            CONTENT_DISPOSITION,
            format!(
                "attachment; filename=\"tomo-series-v{resolved_version}.{}\"",
                format.extension()
            ),
        )
        .header("x-lance-dataset-version", resolved_version.to_string())
        .header(VARY, "Accept")
        .body(Body::from(payload))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn export_frames_cohort(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<FramesExportQuery>,
) -> Result<Response, ApiError> {
    let format = negotiate_cohort_format(
        query.format.as_deref(),
        headers.get(ACCEPT).and_then(|v| v.to_str().ok()),
    )
    .map_err(ApiError::BadRequest)?;

    let (resolved_version, rows) = state
        .store
        .query_frame_cohort_at_version(
            query.version,
            query.study_uid.as_deref(),
            query.series_uid.as_deref(),
            query.modality.as_deref(),
            query.limit,
        )
        .await?;

    let payload = match format {
        CohortFormat::Csv => format_frames_cohort_csv(&rows).into_bytes(),
        CohortFormat::Ndjson => format_cohort_ndjson(&rows)
            .map_err(|e| ApiError::BadRequest(e.to_string()))?
            .into_bytes(),
        CohortFormat::Json => {
            serde_json::to_vec(&rows).map_err(|e| ApiError::BadRequest(e.to_string()))?
        }
        CohortFormat::Parquet => {
            format_frames_cohort_parquet(&rows).map_err(ApiError::BadRequest)?
        }
        CohortFormat::ArrowIpc => {
            format_frames_cohort_arrow_ipc(&rows).map_err(ApiError::BadRequest)?
        }
    };

    audit_cohort_export("frames", format.as_str(), resolved_version, rows.len());
    state.audit.record(
        "cohort_export",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "table": "frames",
            "format": format.as_str(),
            "version": resolved_version,
            "rows": rows.len(),
        }),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, format.content_type())
        .header(
            CONTENT_DISPOSITION,
            format!(
                "attachment; filename=\"tomo-frames-v{resolved_version}.{}\"",
                format.extension()
            ),
        )
        .header("x-lance-dataset-version", resolved_version.to_string())
        .header(VARY, "Accept")
        .body(Body::from(payload))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn update_series_tags(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Json(req): Json<UpdateSeriesTagsRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let tags = state
        .store
        .update_series_tags(&study, &series, &req.tags)
        .await?;
    audit_series_tags_updated(&study, &series, &tags);
    state.audit.record(
        "series_tags_updated",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "study_instance_uid": study,
            "series_instance_uid": series,
            "tags": tags,
        }),
    );
    state.events.publish(
        "tags.updated",
        serde_json::json!({
            "study_instance_uid": study,
            "series_instance_uid": series,
            "tags": tags,
        }),
    );
    Ok(Json(UpdateSeriesTagsResponse {
        study_instance_uid: study,
        series_instance_uid: series,
        cohort_tags: tags,
    }))
}

pub(super) async fn bulk_update_series_tags(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(req): Json<BulkUpdateTagsRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let report = state
        .store
        .bulk_update_series_tags(&req.series, &req.add_tags, &req.remove_tags)
        .await?;
    audit_bulk_tags_updated(
        report.series_matched,
        report.series_updated,
        report.series_missing,
        &report.added_tags,
        &report.removed_tags,
    );
    state.audit.record(
        "bulk_tags_updated",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "series_matched": report.series_matched,
            "series_updated": report.series_updated,
            "series_missing": report.series_missing,
            "series_version": report.series_version,
            "added_tags": report.added_tags,
            "removed_tags": report.removed_tags,
        }),
    );
    state.events.publish(
        "tags.updated",
        serde_json::json!({
            "series_updated": report.series_updated,
            "series_version": report.series_version,
            "added_tags": report.added_tags,
            "removed_tags": report.removed_tags,
        }),
    );
    Ok(Json(report))
}

pub(super) async fn search_get(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> Result<Json<SearchResponse>, ApiError> {
    let mode = params.mode.unwrap_or_default();
    let filters = SearchFilters {
        modality: params.modality.as_deref(),
        patient_id: params.patient_id.as_deref(),
        body_part: params.body_part.as_deref(),
        study_date_from: params.study_date_from.as_deref(),
        study_date_to: params.study_date_to.as_deref(),
        tag: params.tag.as_deref(),
        manufacturer: params.manufacturer.as_deref(),
        institution: params.institution.as_deref(),
        protocol: params.protocol.as_deref(),
        kernel: params.kernel.as_deref(),
        max_slice_thickness_mm: params.max_slice_thickness_mm,
        max_ctdi_vol: params.max_ctdi_vol,
    };
    let studies = state
        .store
        .search_series_with_filters(
            params.q.as_deref(),
            &filters,
            params.limit.unwrap_or(50),
            mode,
        )
        .await?;
    Ok(Json(SearchResponse { mode, studies }))
}

pub(super) async fn search_post(
    State(state): State<AppState>,
    Json(params): Json<SearchParams>,
) -> Result<Json<SearchResponse>, ApiError> {
    let mode = params.mode.unwrap_or_default();
    let filters = SearchFilters {
        modality: params.modality.as_deref(),
        patient_id: params.patient_id.as_deref(),
        body_part: params.body_part.as_deref(),
        study_date_from: params.study_date_from.as_deref(),
        study_date_to: params.study_date_to.as_deref(),
        tag: params.tag.as_deref(),
        manufacturer: params.manufacturer.as_deref(),
        institution: params.institution.as_deref(),
        protocol: params.protocol.as_deref(),
        kernel: params.kernel.as_deref(),
        max_slice_thickness_mm: params.max_slice_thickness_mm,
        max_ctdi_vol: params.max_ctdi_vol,
    };
    let studies = state
        .store
        .search_series_with_filters(
            params.q.as_deref(),
            &filters,
            params.limit.unwrap_or(50),
            mode,
        )
        .await?;
    Ok(Json(SearchResponse { mode, studies }))
}

pub(super) async fn search_by_image(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<impl IntoResponse, ApiError> {
    let mut image_bytes: Option<Vec<u8>> = None;
    let mut text_hint = String::new();
    let mut modality: Option<String> = None;
    let mut limit: usize = 6;
    let mut include_seg = false;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::BadRequest(format!("multipart error: {e}")))?
    {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "file" | "image" => {
                let data = field.bytes().await.map_err(|e| {
                    ApiError::BadRequest(format!("failed reading image bytes: {e}"))
                })?;
                if data.len() > MAX_QUERY_IMAGE_BYTES {
                    return Err(ApiError::BadRequest(format!(
                        "query image exceeds {} MiB limit",
                        MAX_QUERY_IMAGE_BYTES / (1024 * 1024)
                    )));
                }
                if !data.is_empty() && image_bytes.is_none() {
                    image_bytes = Some(data.to_vec());
                }
            }
            "text_hint" => {
                let txt = field
                    .text()
                    .await
                    .map_err(|e| ApiError::BadRequest(format!("invalid text_hint field: {e}")))?;
                text_hint = txt.trim().to_string();
            }
            "modality" => {
                let txt = field
                    .text()
                    .await
                    .map_err(|e| ApiError::BadRequest(format!("invalid modality field: {e}")))?;
                let trimmed = txt.trim();
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("ALL") {
                    modality = Some(trimmed.to_string());
                }
            }
            "limit" => {
                let txt = field
                    .text()
                    .await
                    .map_err(|e| ApiError::BadRequest(format!("invalid limit field: {e}")))?;
                let trimmed = txt.trim();
                if !trimmed.is_empty() {
                    let parsed: usize = trimmed.parse().map_err(|_| {
                        ApiError::BadRequest(format!("invalid integer limit: {trimmed}"))
                    })?;
                    limit = parsed.clamp(1, 50);
                }
            }
            "include_seg" => {
                let txt = field
                    .text()
                    .await
                    .map_err(|e| ApiError::BadRequest(format!("invalid include_seg field: {e}")))?;
                let trimmed = txt.trim();
                include_seg = trimmed.eq_ignore_ascii_case("true") || trimmed == "1";
            }
            _ => {}
        }
    }

    let img_bytes = image_bytes.ok_or_else(|| {
        ApiError::BadRequest("missing uploaded image field ('file' or 'image')".to_string())
    })?;

    let decoded = tokio::task::spawn_blocking(move || decode_query_image_to_frame(&img_bytes))
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .map_err(ApiError::BadRequest)?;

    let hits = state
        .store
        .search_similar_by_image(
            &decoded.frame,
            &text_hint,
            modality.as_deref(),
            limit,
            include_seg,
        )
        .await?;

    Ok(Json(serde_json::json!({
        "embedder": state.store.embedder_name(),
        "query": {
            "source_kind": decoded.source_kind,
            "width": decoded.width,
            "height": decoded.height,
            "text_hint": text_hint,
            "modality": modality,
        },
        "hits": hits,
    })))
}

pub(super) async fn similar_frames(
    State(state): State<AppState>,
    AxumPath((study, series, sop, frame)): AxumPath<(String, String, String, i32)>,
    Query(params): Query<SimilarParams>,
) -> Result<impl IntoResponse, ApiError> {
    let limit = params.limit.unwrap_or(6);
    let exclude_self = params.exclude_self.unwrap_or(true);
    let hits = state
        .store
        .find_similar_frames(&study, &series, &sop, frame, limit, exclude_self)
        .await?;
    Ok(Json(serde_json::json!({
        "query": {
            "study_instance_uid": study,
            "series_instance_uid": series,
            "sop_instance_uid": sop,
            "frame_number": frame,
        },
        "hits": hits,
    })))
}

pub(super) async fn get_frames_manifest(
    State(state): State<AppState>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let frames = state
        .store
        .get_series_frame_descriptors(&study, &series)
        .await?;
    Ok(Json(serde_json::json!({ "frames": frames })))
}

pub(super) async fn get_series_thumbnail(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    let bytes = state
        .store
        .get_series_thumbnail(&study, &series)
        .await?
        .ok_or_else(|| ApiError::NotFound("thumbnail not found".to_string()))?;
    let series_ver = state.store.current_dataset_versions().await?.0.to_string();
    let (etag_str, etag_val) =
        etag::build_strong_etag(&[&series_ver, "series-thumb", &study, &series]);
    if etag::matches_if_none_match(&headers, &etag_str) {
        state.metrics.record_http_not_modified();
        return etag::not_modified_response(etag_val, "private, max-age=300", None);
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "image/png")
        .header(ETAG, etag_val)
        .header(CACHE_CONTROL, "private, max-age=300")
        .body(Body::from(bytes))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub async fn seed_phantoms_into_store(store: &DicomLanceStore) -> Result<IngestReport, ApiError> {
    seed_phantoms_into_store_with_deid(store, None).await
}

pub async fn seed_phantoms_into_store_with_deid(
    store: &DicomLanceStore,
    deid: Option<DeidConfig>,
) -> Result<IngestReport, ApiError> {
    let (phantom_dir, cleanup_dir) = if let Some(local_root) = store.local_root_dir() {
        (local_root.join("phantoms"), None)
    } else {
        let unique = format!(
            "tomo-phantoms-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let tmp = std::env::temp_dir().join(unique);
        (tmp.clone(), Some(tmp))
    };

    let gen_dir = phantom_dir.clone();
    let paths = tokio::task::spawn_blocking(move || generate_phantom_dicom_files(&gen_dir))
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))??;
    let result = ingest_paths(store, &paths, deid).await;
    if let Some(dir) = cleanup_dir {
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
    result
}

pub(super) async fn seed_phantoms(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Query(query): Query<IngestQuery>,
) -> Result<Json<IngestReport>, ApiError> {
    let deid = effective_deid(&state.config.deid, query.deidentify);
    let deid_enabled = deid.is_some();
    let report = seed_phantoms_into_store_with_deid(&state.store, deid).await?;
    state
        .metrics
        .record_ingest(report.series_ingested, report.frames_ingested);
    audit_ingest(
        "seed_phantoms",
        deid_enabled,
        report.series_ingested,
        report.frames_ingested,
    );
    state.audit.record(
        "ingest",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "source": "seed_phantoms",
            "deidentify": deid_enabled,
            "series": report.series_ingested,
            "frames": report.frames_ingested,
        }),
    );
    emit_domain_event(
        &state,
        "study.ingested",
        serde_json::json!({
            "source": "seed_phantoms",
            "deidentify": deid_enabled,
            "study_uids": report.study_uids,
            "series_ingested": report.series_ingested,
            "frames_ingested": report.frames_ingested,
        }),
    );
    auto_enqueue_ups_after_ingest(&state, &report.study_uids).await;
    Ok(Json(report))
}

pub(super) async fn ingest_upload(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Query(query): Query<IngestQuery>,
    mut multipart: Multipart,
) -> Result<Json<IngestReport>, ApiError> {
    let mut buffers = Vec::new();
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::BadRequest(format!("multipart error: {e}")))?
    {
        let data = field
            .bytes()
            .await
            .map_err(|e| ApiError::BadRequest(format!("failed reading multipart bytes: {e}")))?;
        if !data.is_empty() {
            buffers.push(data);
        }
    }
    if buffers.is_empty() {
        return Err(ApiError::BadRequest(
            "no DICOM files uploaded in multipart request".to_string(),
        ));
    }
    let deid = effective_deid(&state.config.deid, query.deidentify);
    let deid_enabled = deid.is_some();
    let parsed = tokio::task::spawn_blocking(move || {
        parse_dicom_instances_with_deid(&buffers, deid.as_ref())
    })
    .await
    .map_err(|e| ApiError::BadRequest(e.to_string()))??;
    let report = state.store.ingest(&parsed).await?;
    state
        .metrics
        .record_ingest(report.series_ingested, report.frames_ingested);
    audit_ingest(
        "upload",
        deid_enabled,
        report.series_ingested,
        report.frames_ingested,
    );
    state.audit.record(
        "ingest",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "source": "upload",
            "deidentify": deid_enabled,
            "series": report.series_ingested,
            "frames": report.frames_ingested,
        }),
    );
    emit_domain_event(
        &state,
        "study.ingested",
        serde_json::json!({
            "source": "upload",
            "deidentify": deid_enabled,
            "study_uids": report.study_uids,
            "series_ingested": report.series_ingested,
            "frames_ingested": report.frames_ingested,
        }),
    );
    auto_enqueue_ups_after_ingest(&state, &report.study_uids).await;
    maybe_spawn_auto_prefetch(&state, &report.study_uids);
    Ok(Json(report))
}

fn collect_dcm_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), std::io::Error> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            collect_dcm_files_recursive(&p, out)?;
        } else if p.is_file() {
            let ext_ok = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("dcm") || e.eq_ignore_ascii_case("dicom"))
                .unwrap_or(true);
            if ext_ok
                && !p
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            {
                out.push(p);
            }
        }
    }
    Ok(())
}

async fn ingest_paths(
    store: &DicomLanceStore,
    paths: &[PathBuf],
    deid: Option<DeidConfig>,
) -> Result<IngestReport, ApiError> {
    let mut raw_files = Vec::with_capacity(paths.len());
    for p in paths {
        let bytes = tokio::fs::read(p).await?;
        raw_files.push(Bytes::from(bytes));
    }
    let parsed = tokio::task::spawn_blocking(move || {
        parse_dicom_instances_with_deid(&raw_files, deid.as_ref())
    })
    .await
    .map_err(|e| ApiError::BadRequest(e.to_string()))??;
    let report = store.ingest(&parsed).await?;
    Ok(report)
}

pub(super) async fn ingest_directory(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(req): Json<DirectoryIngestRequest>,
) -> Result<Json<IngestReport>, ApiError> {
    if !state.config.allow_directory_ingest {
        audit_directory_ingest_blocked(&req.path);
        state.audit.record(
            "directory_ingest_blocked",
            "denied",
            auth_ext.as_ref().map(|Extension(c)| c),
            serde_json::json!({ "path": req.path }),
        );
        return Err(ApiError::Forbidden(
            "directory ingestion is disabled on this server".to_string(),
        ));
    }
    let dir = PathBuf::from(&req.path);
    if !dir.is_dir() {
        return Err(ApiError::BadRequest(format!(
            "directory does not exist: {}",
            req.path
        )));
    }
    let paths = tokio::task::spawn_blocking(move || -> Result<Vec<PathBuf>, std::io::Error> {
        let mut out = Vec::new();
        collect_dcm_files_recursive(&dir, &mut out)?;
        out.sort();
        Ok(out)
    })
    .await
    .map_err(|e| ApiError::BadRequest(e.to_string()))??;
    if paths.is_empty() {
        return Err(ApiError::BadRequest(format!(
            "no DICOM files found in {}",
            req.path
        )));
    }
    let deid = effective_deid(&state.config.deid, req.deidentify);
    let deid_enabled = deid.is_some();
    let report = ingest_paths(&state.store, &paths, deid).await?;
    state
        .metrics
        .record_ingest(report.series_ingested, report.frames_ingested);
    audit_ingest(
        "directory",
        deid_enabled,
        report.series_ingested,
        report.frames_ingested,
    );
    state.audit.record(
        "ingest",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "source": "directory",
            "deidentify": deid_enabled,
            "series": report.series_ingested,
            "frames": report.frames_ingested,
        }),
    );
    emit_domain_event(
        &state,
        "study.ingested",
        serde_json::json!({
            "source": "directory",
            "deidentify": deid_enabled,
            "study_uids": report.study_uids,
            "series_ingested": report.series_ingested,
            "frames_ingested": report.frames_ingested,
        }),
    );
    auto_enqueue_ups_after_ingest(&state, &report.study_uids).await;
    maybe_spawn_auto_prefetch(&state, &report.study_uids);
    Ok(Json(report))
}

#[derive(Debug, Deserialize)]
pub(super) struct SqlApiRequest {
    sql: String,
    #[serde(default)]
    max_rows: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    series_version: Option<u64>,
    #[serde(default)]
    frames_version: Option<u64>,
    #[serde(default)]
    format: Option<String>,
}

pub(super) async fn run_sql_query(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(req): Json<SqlApiRequest>,
) -> Result<Response, ApiError> {
    let want_csv = match req
        .format
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None | Some("json") | Some("JSON") => false,
        Some("csv") | Some("CSV") => true,
        Some(other) => {
            return Err(ApiError::BadRequest(format!(
                "unsupported SQL response format {other:?}; expected json or csv"
            )));
        }
    };

    let opts = StoreSqlOptions {
        max_rows: req.max_rows.unwrap_or(DEFAULT_SQL_MAX_ROWS),
        timeout_ms: req.timeout_ms.unwrap_or(DEFAULT_SQL_TIMEOUT_MS),
        series_version: req.series_version,
        frames_version: req.frames_version,
    };

    let result = execute_store_sql(&state.store, &req.sql, &opts)
        .await
        .map_err(|err| match err {
            SqlQueryError::InvalidSql(m) => ApiError::BadRequest(m),
            SqlQueryError::DataFusion(e) => ApiError::BadRequest(e.to_string()),
            SqlQueryError::NoDatasets(m) => ApiError::NotFound(m),
            SqlQueryError::TimedOut(ms) => {
                ApiError::RequestTimeout(format!("SQL query timed out after {ms} ms"))
            }
            SqlQueryError::Store(e) => ApiError::Store(e),
            SqlQueryError::Arrow(e) => ApiError::BadRequest(e.to_string()),
        })?;

    let actor_ctx = auth_ext.as_ref().map(|Extension(ctx)| ctx);
    state.audit.record(
        "sql_query",
        "ok",
        actor_ctx,
        serde_json::json!({
            "row_count": result.row_count,
            "truncated": result.truncated,
            "elapsed_ms": result.elapsed_ms,
        }),
    );

    if want_csv {
        let csv_body = format_sql_result_csv(&result);
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/csv; charset=utf-8")
            .header(
                CONTENT_DISPOSITION,
                "attachment; filename=\"tomo-query.csv\"",
            )
            .body(Body::from(csv_body))
            .map_err(|e| ApiError::BadRequest(e.to_string()))
    } else {
        Ok(Json(result).into_response())
    }
}

pub(super) async fn list_saved_sql_queries(State(state): State<AppState>) -> impl IntoResponse {
    Json(serde_json::json!({
        "queries": state.saved_sql.list(),
    }))
}

pub(super) async fn create_saved_sql_query(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(req): Json<CreateSavedSqlRequest>,
) -> Result<Response, ApiError> {
    let created = state.saved_sql.create(req).map_err(|e| match e {
        SavedSqlError::Invalid(m) => ApiError::BadRequest(m),
        SavedSqlError::Conflict(m) => ApiError::Conflict(m),
        SavedSqlError::NotFound(m) => ApiError::NotFound(m),
    })?;
    state.audit.record(
        "saved_sql_created",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "id": created.id,
            "name": created.name,
        }),
    );
    Ok((StatusCode::CREATED, Json(created)).into_response())
}

pub(super) async fn delete_saved_sql_query(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(id): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let removed = state.saved_sql.delete(&id).map_err(|e| match e {
        SavedSqlError::Invalid(m) => ApiError::BadRequest(m),
        SavedSqlError::Conflict(m) => ApiError::Conflict(m),
        SavedSqlError::NotFound(m) => ApiError::NotFound(m),
    })?;
    state.audit.record(
        "saved_sql_deleted",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "id": removed.id,
            "name": removed.name,
        }),
    );
    Ok(Json(serde_json::json!({
        "deleted": removed,
    })))
}
