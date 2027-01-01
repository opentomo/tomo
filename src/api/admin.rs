use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use axum::Json;
use serde::Deserialize;

use crate::deid::{DeidDateStrategy, DeidPolicyFile, DeidProfile, PixelMaskRect};
use crate::jobs::{JobCancelError, JobKind};
use crate::metrics::{
    audit_compaction, audit_job_event, audit_reembed, audit_retention_run,
    audit_series_archive_export, audit_series_deleted, audit_study_archive_export,
    audit_study_deleted,
};
use crate::part10::{
    build_zip_archive, encode_reconstructed_part10_with_deid, Part10TransferSyntax, ZipEntryInput,
};
use crate::store::{
    validate_sql_literal, DicomLanceStore, MaintenanceOptions, ProgressCallback, ReembedOptions,
    RetentionPolicy, StoreError,
};
use crate::webhooks::validate_outbound_http_target;

use super::*;

pub(super) async fn get_stats(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
) -> Result<impl IntoResponse, ApiError> {
    let stats = state.store.get_stats().await?;
    let role = auth_ext.map_or(Role::Admin, |Extension(ctx)| ctx.role);
    Ok(Json(build_api_stats_response(
        stats,
        &state.config,
        &state.audit,
        role,
        state.webhooks.configured_count(),
        state.worklist.open_count(),
        state.peers.list_ae_titles(),
    )))
}

pub(super) async fn get_audit(
    State(state): State<AppState>,
    Query(query): Query<AuditQuery>,
) -> impl IntoResponse {
    let report = state.audit.read_tail_and_verify(query.limit.unwrap_or(100));
    Json(report)
}

#[derive(Debug, Deserialize)]
pub(super) struct DeidPreviewRequest {
    #[serde(default)]
    dicom_json: Option<serde_json::Value>,
    #[serde(default)]
    study_uid: Option<String>,
    #[serde(default)]
    series_uid: Option<String>,
    #[serde(default)]
    profile: Option<DeidProfile>,
    #[serde(default)]
    date_strategy: Option<DeidDateStrategy>,
    #[serde(default)]
    salt: Option<String>,
    #[serde(default)]
    keep_study_date_year: Option<bool>,
    #[serde(default)]
    keep_tags: Vec<String>,
    #[serde(default)]
    remove_tags: Vec<String>,
    #[serde(default)]
    retain_safe_private_creators: Vec<String>,
    #[serde(default)]
    scrub_overlays_and_curves: Option<bool>,
    #[serde(default)]
    mask_pixel_rects: Vec<PixelMaskRect>,
    #[serde(default)]
    auto_mask_burned_in_banner_pct: Option<u8>,
}

pub(super) async fn preview_deid(
    State(state): State<AppState>,
    Json(req): Json<DeidPreviewRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let mut cfg = state.config.deid.clone();
    if let Some(salt) = req.salt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cfg.salt = salt.to_string();
    }
    let policy = DeidPolicyFile {
        profile: req.profile,
        date_strategy: req.date_strategy,
        keep_study_date_year: req.keep_study_date_year,
        keep_tags: req.keep_tags,
        remove_tags: req.remove_tags,
        retain_safe_private_creators: req.retain_safe_private_creators,
        scrub_overlays_and_curves: req.scrub_overlays_and_curves,
        mask_pixel_rects: req.mask_pixel_rects,
        auto_mask_burned_in_banner_pct: req.auto_mask_burned_in_banner_pct,
    };
    policy
        .apply_to_config(&mut cfg)
        .map_err(ApiError::BadRequest)?;

    let sample_json = if let Some(raw) = req.dicom_json {
        raw
    } else if let (Some(study_uid), Some(series_uid)) =
        (req.study_uid.as_deref(), req.series_uid.as_deref())
    {
        let instances = state
            .store
            .get_series_wado_metadata(study_uid, series_uid)
            .await?;
        instances.into_iter().next().ok_or_else(|| {
            ApiError::NotFound(format!("series not found: {study_uid}/{series_uid}"))
        })?
    } else {
        return Err(ApiError::BadRequest(
            "provide either dicom_json object or both study_uid and series_uid".to_string(),
        ));
    };

    let report = cfg
        .preview_dicom_json(&sample_json)
        .map_err(ApiError::BadRequest)?;
    Ok(Json(report))
}

#[derive(Debug, Deserialize)]
pub(super) struct WebhookRegisterRequest {
    url: String,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    events: Vec<String>,
    #[serde(default)]
    max_retries: Option<u32>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

pub(super) async fn list_webhooks(State(state): State<AppState>) -> impl IntoResponse {
    Json(serde_json::json!({
        "targets": state.webhooks.list_targets_public(),
        "deliveries": state.webhooks.list_deliveries(50),
        "supported_events": crate::webhooks::SUPPORTED_WEBHOOK_EVENTS,
    }))
}

pub(super) async fn create_webhook(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(req): Json<WebhookRegisterRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_outbound_http_target(&req.url, state.config.block_private_outbound)
        .map_err(ApiError::BadRequest)?;
    let target = state.webhooks.add_target(
        &req.url,
        req.secret,
        req.events,
        req.max_retries,
        req.timeout_ms,
    )?;
    state.audit.record(
        "webhook_registered",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "target_id": target.id,
            "url": target.url,
            "events": target.events,
            "has_secret": target.has_secret,
        }),
    );
    Ok((StatusCode::CREATED, Json(target)))
}

pub(super) async fn delete_webhook(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(id): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let removed = state.webhooks.remove_target(&id)?;
    state.audit.record(
        "webhook_deleted",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "target_id": removed.id,
            "url": removed.url,
        }),
    );
    Ok(Json(removed))
}

pub(super) async fn test_webhook(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(id): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let record = state.webhooks.test_target(&id, &state.metrics).await?;
    state.audit.record(
        "webhook_tested",
        if record.ok { "ok" } else { "error" },
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "target_id": record.target_id,
            "delivery_id": record.delivery_id,
            "status_code": record.status_code,
            "attempts": record.attempts,
            "ok": record.ok,
        }),
    );
    Ok(Json(record))
}

pub(super) async fn invalidate_cache(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
) -> Result<impl IntoResponse, ApiError> {
    state.store.invalidate_cache().await;
    let stats = state.store.get_stats().await?;
    let actor = auth_ext.as_ref().map(|Extension(c)| c);
    state
        .audit
        .record("cache_invalidate", "ok", actor, serde_json::json!({}));
    let role = actor.map_or(Role::Admin, |c| c.role);
    Ok(Json(build_api_stats_response(
        stats,
        &state.config,
        &state.audit,
        role,
        state.webhooks.configured_count(),
        state.worklist.open_count(),
        state.peers.list_ae_titles(),
    )))
}

pub(super) async fn delete_study(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(study): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let report = state.store.delete_study(&study).await?;
    state.metrics.record_study_deleted();
    audit_study_deleted(
        &report.study_instance_uid,
        report.series_deleted,
        report.frames_deleted,
    );
    state.audit.record(
        "study_deleted",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "study_instance_uid": report.study_instance_uid,
            "series_deleted": report.series_deleted,
            "frames_deleted": report.frames_deleted,
        }),
    );
    emit_domain_event(
        &state,
        "study.deleted",
        serde_json::json!({
            "study_instance_uid": report.study_instance_uid,
            "series_deleted": report.series_deleted,
            "frames_deleted": report.frames_deleted,
        }),
    );
    Ok(Json(report))
}

pub(super) async fn delete_series(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let report = state.store.delete_series(&study, &series).await?;
    state.metrics.record_series_deleted();
    audit_series_deleted(
        &report.study_instance_uid,
        &report.series_instance_uid,
        report.series_deleted,
        report.frames_deleted,
    );
    state.audit.record(
        "series_deleted",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "study_instance_uid": report.study_instance_uid,
            "series_instance_uid": report.series_instance_uid,
            "series_deleted": report.series_deleted,
            "frames_deleted": report.frames_deleted,
        }),
    );
    emit_domain_event(
        &state,
        "series.deleted",
        serde_json::json!({
            "study_instance_uid": report.study_instance_uid,
            "series_instance_uid": report.series_instance_uid,
            "series_deleted": report.series_deleted,
            "frames_deleted": report.frames_deleted,
        }),
    );
    Ok(Json(report))
}

fn sanitize_archive_component(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        fallback.to_string()
    } else {
        cleaned
    }
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ArchiveZipQuery {
    #[serde(default)]
    deidentify: bool,
}

pub(super) async fn download_study_zip(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(study): AxumPath<String>,
    Query(query): Query<ArchiveZipQuery>,
) -> Result<Response, ApiError> {
    download_archive_zip(state, auth_ext, study, None, query).await
}

pub(super) async fn download_series_zip(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Query(query): Query<ArchiveZipQuery>,
) -> Result<Response, ApiError> {
    download_archive_zip(state, auth_ext, study, Some(series), query).await
}

pub(super) async fn download_archive_zip(
    state: AppState,
    auth_ext: Option<Extension<AuthContext>>,
    study: String,
    series_opt: Option<String>,
    query: ArchiveZipQuery,
) -> Result<Response, ApiError> {
    let (dataset, handles) = state
        .store
        .resolve_instance_handles(&study, series_opt.as_deref(), None)
        .await?;
    if handles.is_empty() {
        return Err(match series_opt.as_deref() {
            Some(series_uid) => ApiError::NotFound(format!("series not found: {series_uid}")),
            None => ApiError::NotFound(format!("study not found: {study}")),
        });
    }

    let deid_cfg = if query.deidentify {
        let mut cfg = state.config.deid.clone();
        cfg.enabled = true;
        Some(cfg)
    } else {
        None
    };

    let mut series_dirs: BTreeMap<String, usize> = BTreeMap::new();
    let mut manifest_entries = Vec::with_capacity(handles.len());
    let mut zip_entries = Vec::with_capacity(handles.len() + 1);
    let mut effective_study_uid: Option<String> = None;
    let mut effective_series_uid: Option<String> = None;
    let total_instances = handles.len();

    for (idx, handle) in handles.iter().enumerate() {
        let input = DicomLanceStore::read_resolved_instance(&dataset, handle).await?;
        let deid_for_task = deid_cfg.clone();
        let (dcm_bytes, out_study, out_series, out_sop) = tokio::task::spawn_blocking(move || {
            encode_reconstructed_part10_with_deid(
                &input,
                Part10TransferSyntax::ExplicitVrLittleEndian,
                deid_for_task.as_ref(),
            )
        })
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .map_err(ApiError::BadRequest)?;

        let eff_study = if query.deidentify && !out_study.is_empty() {
            out_study
        } else {
            study.clone()
        };
        let eff_series = if query.deidentify && !out_series.is_empty() {
            out_series
        } else {
            handle.series_instance_uid.clone()
        };
        let eff_sop = if query.deidentify && !out_sop.is_empty() {
            out_sop
        } else {
            handle.sop_instance_uid.clone()
        };
        if effective_study_uid.is_none() {
            effective_study_uid = Some(eff_study);
        }
        if effective_series_uid.is_none() {
            effective_series_uid = Some(eff_series.clone());
        }

        let next_idx = series_dirs.len() + 1;
        let series_num = *series_dirs.entry(eff_series.clone()).or_insert(next_idx);
        let sop_name = sanitize_archive_component(&eff_sop, &format!("inst_{idx}"));
        let entry_path = format!("series_{series_num:04}/{sop_name}.dcm");

        manifest_entries.push(serde_json::json!({
            "series_instance_uid": eff_series,
            "sop_instance_uid": eff_sop,
            "sop_class_uid": handle.sop_class_uid,
            "instance_number": handle.instance_number,
            "path": entry_path,
        }));
        zip_entries.push(ZipEntryInput {
            path: entry_path,
            bytes: dcm_bytes,
        });
    }

    let manifest_study_uid = effective_study_uid.unwrap_or_else(|| study.clone());
    let mut manifest_obj = serde_json::json!({
        "study_instance_uid": manifest_study_uid,
        "deidentified": query.deidentify,
        "instance_count": total_instances,
        "series_count": series_dirs.len(),
        "instances": manifest_entries,
    });
    if series_opt.is_some() {
        if let Some(map) = manifest_obj.as_object_mut() {
            let manifest_series_uid = effective_series_uid
                .clone()
                .or_else(|| series_opt.clone())
                .unwrap_or_default();
            map.insert(
                "series_instance_uid".to_string(),
                serde_json::Value::String(manifest_series_uid),
            );
        }
    }
    let manifest_bytes = serde_json::to_vec_pretty(&manifest_obj)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    let mut ordered_entries = Vec::with_capacity(zip_entries.len() + 1);
    ordered_entries.push(ZipEntryInput {
        path: "manifest.json".to_string(),
        bytes: manifest_bytes,
    });
    ordered_entries.extend(zip_entries);

    let zip_bytes = tokio::task::spawn_blocking(move || build_zip_archive(&ordered_entries))
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .map_err(ApiError::BadRequest)?;

    let deid_suffix = if query.deidentify { "-deid" } else { "" };
    let filename = match series_opt.as_deref() {
        Some(orig_series) => {
            let label_series = effective_series_uid.as_deref().unwrap_or(orig_series);
            let safe_series = sanitize_archive_component(label_series, "series");
            format!("tomo-series-{safe_series}{deid_suffix}.zip")
        }
        None => {
            let safe_study = sanitize_archive_component(&manifest_study_uid, "study");
            format!("tomo-study-{safe_study}{deid_suffix}.zip")
        }
    };

    if let Some(orig_series) = series_opt.as_deref() {
        audit_series_archive_export(
            &study,
            orig_series,
            total_instances,
            zip_bytes.len(),
            query.deidentify,
        );
        state.audit.record(
            "series_archive_export",
            "ok",
            auth_ext.as_ref().map(|Extension(c)| c),
            serde_json::json!({
                "study_instance_uid": study,
                "series_instance_uid": orig_series,
                "instances": total_instances,
                "bytes": zip_bytes.len(),
                "deidentified": query.deidentify,
            }),
        );
    } else {
        audit_study_archive_export(&study, total_instances, zip_bytes.len(), query.deidentify);
        state.audit.record(
            "study_archive_export",
            "ok",
            auth_ext.as_ref().map(|Extension(c)| c),
            serde_json::json!({
                "study_instance_uid": study,
                "instances": total_instances,
                "bytes": zip_bytes.len(),
                "deidentified": query.deidentify,
            }),
        );
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/zip")
        .header(
            CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        .header(CACHE_CONTROL, "no-store")
        .body(Body::from(zip_bytes))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn run_retention_policy(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(req): Json<RetentionPolicy>,
) -> Result<impl IntoResponse, ApiError> {
    let report = state.store.apply_retention_policy(&req).await?;
    for _ in 0..report.deleted_studies {
        state.metrics.record_study_deleted();
    }
    if report.compacted {
        state.metrics.record_compaction();
    }
    state
        .metrics
        .record_retention_run(if report.dry_run { "dry_run" } else { "apply" });
    audit_retention_run(
        report.dry_run,
        &report.cutoff_date,
        report.matched_studies,
        report.deleted_studies,
        report.protected_by_tags,
    );
    state.audit.record(
        "retention_policy_run",
        if report.dry_run { "dry_run" } else { "ok" },
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "dry_run": report.dry_run,
            "cutoff_date": report.cutoff_date,
            "excluded_tags": report.excluded_tags,
            "matched_studies": report.matched_studies,
            "protected_by_tags": report.protected_by_tags,
            "deleted_studies": report.deleted_studies,
            "deleted_series": report.deleted_series,
            "deleted_frames": report.deleted_frames,
            "compacted": report.compacted,
        }),
    );
    if !report.dry_run {
        emit_domain_event(
            &state,
            "retention.completed",
            serde_json::json!({
                "cutoff_date": report.cutoff_date,
                "deleted_studies": report.deleted_studies,
                "deleted_series": report.deleted_series,
                "deleted_frames": report.deleted_frames,
                "compacted": report.compacted,
            }),
        );
    }
    Ok(Json(report))
}

pub(super) async fn compact_datasets(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Query(job_query): Query<AsyncJobQuery>,
    body: Option<Json<MaintenanceRequest>>,
) -> Result<Response, ApiError> {
    let defaults = MaintenanceOptions::default();
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let opts = MaintenanceOptions {
        retain_versions: req
            .retain_versions
            .unwrap_or(defaults.retain_versions)
            .max(1),
        delete_unverified: req.delete_unverified.unwrap_or(defaults.delete_unverified),
        materialize_deletions_threshold: req
            .materialize_deletions_threshold
            .unwrap_or(defaults.materialize_deletions_threshold),
    };

    if job_query.run_async == Some(true) {
        let (job, cancel) = state.jobs.create_job(JobKind::Compact, "queued");
        let job_id = job.id.clone();
        audit_job_event(
            &job_id,
            JobKind::Compact.as_str(),
            "queued",
            "compact requested",
        );
        state.audit.record(
            "async_maintenance_job",
            "queued",
            auth_ext.as_ref().map(|Extension(c)| c),
            serde_json::json!({ "job_id": job_id, "kind": JobKind::Compact.as_str() }),
        );

        let state_bg = state.clone();
        tokio::spawn(async move {
            let _active_guard = state_bg.metrics.enter_active_job();
            if cancel.load(Ordering::SeqCst) {
                state_bg.jobs.mark_cancelled(&job_id, "cancelled");
                state_bg
                    .metrics
                    .record_job_outcome(JobKind::Compact.as_str(), "cancelled");
                audit_job_event(
                    &job_id,
                    JobKind::Compact.as_str(),
                    "cancelled",
                    "cancelled while queued",
                );
                return;
            }
            state_bg.jobs.mark_running(&job_id, "compacting_series");
            let jobs_cb = Arc::clone(&state_bg.jobs);
            let cb_id = job_id.clone();
            let progress: ProgressCallback = Arc::new(move |phase, completed, total| {
                jobs_cb.update_progress(&cb_id, phase, completed, total);
            });

            match state_bg
                .store
                .compact_and_cleanup_with_progress(&opts, Some(progress), Some(cancel))
                .await
            {
                Ok(report) => {
                    state_bg.metrics.record_compaction();
                    audit_compaction(
                        report.series.version,
                        report.frames.version,
                        report.series.bytes_removed + report.frames.bytes_removed,
                    );
                    let val = serde_json::to_value(&report).unwrap_or(serde_json::Value::Null);
                    state_bg.jobs.mark_succeeded(&job_id, val);
                    state_bg
                        .metrics
                        .record_job_outcome(JobKind::Compact.as_str(), "succeeded");
                    audit_job_event(
                        &job_id,
                        JobKind::Compact.as_str(),
                        "succeeded",
                        "compaction finished",
                    );
                }
                Err(StoreError::Cancelled(msg)) => {
                    state_bg.jobs.mark_cancelled(&job_id, "cancelled");
                    state_bg
                        .metrics
                        .record_job_outcome(JobKind::Compact.as_str(), "cancelled");
                    audit_job_event(&job_id, JobKind::Compact.as_str(), "cancelled", &msg);
                }
                Err(err) => {
                    let msg = err.to_string();
                    state_bg.jobs.mark_failed(&job_id, msg.clone());
                    state_bg
                        .metrics
                        .record_job_outcome(JobKind::Compact.as_str(), "failed");
                    audit_job_event(&job_id, JobKind::Compact.as_str(), "failed", &msg);
                }
            }
        });

        let loc = format!("/api/jobs/{}", job.id);
        return Ok((StatusCode::ACCEPTED, [("location", loc)], Json(job)).into_response());
    }

    let report = state.store.compact_and_cleanup(&opts).await?;
    state.metrics.record_compaction();
    audit_compaction(
        report.series.version,
        report.frames.version,
        report.series.bytes_removed + report.frames.bytes_removed,
    );
    state.audit.record(
        "lance_compaction",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "series_version": report.series.version,
            "frames_version": report.frames.version,
            "bytes_removed": report.series.bytes_removed + report.frames.bytes_removed,
        }),
    );
    Ok(Json(report).into_response())
}

pub(super) async fn reembed_datasets(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Query(job_query): Query<AsyncJobQuery>,
    body: Option<Json<ReembedRequest>>,
) -> Result<Response, ApiError> {
    let defaults = ReembedOptions::default();
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let opts = ReembedOptions {
        study_uid: req.study_uid,
        batch_size: req.batch_size.unwrap_or(defaults.batch_size).clamp(1, 256),
        only_stale: req.only_stale.unwrap_or(defaults.only_stale),
    };

    if job_query.run_async == Some(true) {
        if let Some(raw) = opts
            .study_uid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_sql_literal(raw, "study_instance_uid")?;
        }
        let (job, cancel) = state.jobs.create_job(JobKind::Reembed, "queued");
        let job_id = job.id.clone();
        audit_job_event(
            &job_id,
            JobKind::Reembed.as_str(),
            "queued",
            "reembed requested",
        );

        let state_bg = state.clone();
        tokio::spawn(async move {
            let _active_guard = state_bg.metrics.enter_active_job();
            if cancel.load(Ordering::SeqCst) {
                state_bg.jobs.mark_cancelled(&job_id, "cancelled");
                state_bg
                    .metrics
                    .record_job_outcome(JobKind::Reembed.as_str(), "cancelled");
                audit_job_event(
                    &job_id,
                    JobKind::Reembed.as_str(),
                    "cancelled",
                    "cancelled while queued",
                );
                return;
            }
            state_bg.jobs.mark_running(&job_id, "scanning_datasets");
            let jobs_cb = Arc::clone(&state_bg.jobs);
            let cb_id = job_id.clone();
            let progress: ProgressCallback = Arc::new(move |phase, completed, total| {
                jobs_cb.update_progress(&cb_id, phase, completed, total);
            });

            match state_bg
                .store
                .reembed_datasets_with_progress(&opts, Some(progress), Some(cancel))
                .await
            {
                Ok(report) => {
                    state_bg.metrics.record_reembed();
                    audit_reembed(
                        &report.embedder,
                        report.study_uid.as_deref(),
                        report.series_reembedded,
                        report.frames_reembedded,
                        report.duration_ms,
                    );
                    let val = serde_json::to_value(&report).unwrap_or(serde_json::Value::Null);
                    state_bg.jobs.mark_succeeded(&job_id, val);
                    state_bg
                        .metrics
                        .record_job_outcome(JobKind::Reembed.as_str(), "succeeded");
                    audit_job_event(
                        &job_id,
                        JobKind::Reembed.as_str(),
                        "succeeded",
                        "reembed finished",
                    );
                }
                Err(StoreError::Cancelled(msg)) => {
                    state_bg.jobs.mark_cancelled(&job_id, "cancelled");
                    state_bg
                        .metrics
                        .record_job_outcome(JobKind::Reembed.as_str(), "cancelled");
                    audit_job_event(&job_id, JobKind::Reembed.as_str(), "cancelled", &msg);
                }
                Err(err) => {
                    let msg = err.to_string();
                    state_bg.jobs.mark_failed(&job_id, msg.clone());
                    state_bg
                        .metrics
                        .record_job_outcome(JobKind::Reembed.as_str(), "failed");
                    audit_job_event(&job_id, JobKind::Reembed.as_str(), "failed", &msg);
                }
            }
        });

        let loc = format!("/api/jobs/{}", job.id);
        return Ok((StatusCode::ACCEPTED, [("location", loc)], Json(job)).into_response());
    }

    let report = state.store.reembed_datasets(&opts).await?;
    state.metrics.record_reembed();
    audit_reembed(
        &report.embedder,
        report.study_uid.as_deref(),
        report.series_reembedded,
        report.frames_reembedded,
        report.duration_ms,
    );
    state.audit.record(
        "lance_reembed",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "embedder": report.embedder,
            "study_instance_uid": report.study_uid.as_deref().unwrap_or("*"),
            "series": report.series_reembedded,
            "frames": report.frames_reembedded,
            "duration_ms": report.duration_ms,
        }),
    );
    Ok(Json(report).into_response())
}

pub(super) async fn list_jobs(
    State(state): State<AppState>,
    Query(query): Query<ListJobsQuery>,
) -> impl IntoResponse {
    let jobs = state.jobs.list_jobs(query.limit.unwrap_or(20));
    Json(serde_json::json!({
        "jobs": jobs,
        "active_count": state.jobs.active_count(),
    }))
}

pub(super) async fn get_job(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let job = state
        .jobs
        .get_job(&id)
        .ok_or_else(|| ApiError::NotFound(format!("job not found: {id}")))?;
    Ok(Json(job))
}

pub(super) async fn cancel_job(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    match state.jobs.request_cancel(&id) {
        Ok(job) => {
            audit_job_event(
                &job.id,
                job.kind.as_str(),
                job.status.as_str(),
                "cancellation requested",
            );
            if job.status.as_str() == "cancelled" {
                state
                    .metrics
                    .record_job_outcome(job.kind.as_str(), "cancelled");
            }
            Ok(Json(job))
        }
        Err(JobCancelError::NotFound(id)) => {
            Err(ApiError::NotFound(format!("job not found: {id}")))
        }
        Err(JobCancelError::AlreadyFinished(st)) => Err(ApiError::Conflict(format!(
            "job already finished with status {}",
            st.as_str()
        ))),
    }
}
