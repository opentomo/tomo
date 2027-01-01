use std::net::SocketAddr;

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Extension;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::metrics::audit_study_routed;
use crate::part10::{encode_reconstructed_part10, Part10TransferSyntax};
use crate::prefetch::{
    execute_prior_prefetch_with_guard, study_candidate_from_series, PrefetchExecutionReport,
    PrefetchPolicy,
};
use crate::spool::sha256_hex;
use crate::store::{validate_sql_literal, DicomLanceStore, StoreError};
use crate::stow_client::{
    is_stow_destination_uri, parse_stow_destination_uri, send_stow_rs_part10_batch,
};
use crate::webhooks::validate_outbound_http_target;

use super::*;

#[derive(Debug, Clone, Serialize)]
pub struct GatewayPeerStatus {
    pub ae_title: String,
    pub protocol: String,
    pub endpoint: String,
    pub tls_enabled: bool,
    pub supports_prefetch: bool,
    pub source: String,
    pub removable: bool,
    pub has_egress_policy: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct GatewayStatusResponse {
    pub dimse_enabled: bool,
    pub dimse_ae_title: Option<String>,
    pub dimse_port: Option<u16>,
    pub dimse_strict_ae: bool,
    pub dimse_tls_enabled: bool,
    pub dimse_mtls_enabled: bool,
    pub dimse_outbound_tls_enabled: bool,
    pub dimse_allowed_calling_aes: Vec<String>,
    pub ingest_mode: crate::spool::IngestMode,
    pub prefetch_enabled: bool,
    pub prefetch_source_ae: Option<String>,
    pub prefetch_move_destination_ae: Option<String>,
    pub prefetch_max_priors: usize,
    pub prefetch_lookback_days: u32,
    pub prefetch_match_modality: bool,
    pub prefetch_match_body_part: bool,
    pub peers: Vec<GatewayPeerStatus>,
    pub spool: crate::spool::SpoolStatusSnapshot,
    pub telemetry: crate::metrics::GatewayMetricsSnapshot,
}

pub(crate) fn classify_gateway_peer(
    ae_title: &str,
    target: &str,
    global_outbound_tls: bool,
    is_runtime: bool,
) -> GatewayPeerStatus {
    let trimmed = target.trim();
    let (source, removable) = if is_runtime {
        ("runtime".to_string(), true)
    } else {
        ("config".to_string(), false)
    };
    if crate::stow_client::is_stow_destination_uri(trimmed) {
        if let Ok(parsed_target) = crate::stow_client::parse_stow_destination_uri(trimmed) {
            let mut sanitized = parsed_target.http_url.clone();
            let mut tls_enabled = sanitized.to_ascii_lowercase().starts_with("https://");
            if let Ok(mut url) = reqwest::Url::parse(&parsed_target.http_url) {
                tls_enabled = url.scheme() == "https";
                let _ = url.set_username("");
                let _ = url.set_password(None);
                sanitized = url.to_string();
            }
            return GatewayPeerStatus {
                ae_title: ae_title.to_string(),
                protocol: if tls_enabled {
                    "stow_rs_tls".to_string()
                } else {
                    "stow_rs".to_string()
                },
                endpoint: sanitized,
                tls_enabled,
                supports_prefetch: false,
                source,
                removable,
                has_egress_policy: false,
            };
        }
    }

    let tls_enabled = trimmed.to_ascii_lowercase().starts_with("tls://") || global_outbound_tls;
    GatewayPeerStatus {
        ae_title: ae_title.to_string(),
        protocol: if tls_enabled {
            "dimse_tls".to_string()
        } else {
            "dimse".to_string()
        },
        endpoint: trimmed.to_string(),
        tls_enabled,
        supports_prefetch: true,
        source,
        removable,
        has_egress_policy: false,
    }
}

pub(super) async fn get_gateway_status(
    State(state): State<AppState>,
) -> Json<GatewayStatusResponse> {
    let cfg = &state.config;
    let global_outbound_tls = cfg.dimse_outbound_tls.is_some();
    let peers: Vec<GatewayPeerStatus> = state
        .peers
        .list_all()
        .into_iter()
        .map(|(ae, target, is_runtime)| {
            let mut status = classify_gateway_peer(&ae, &target, global_outbound_tls, is_runtime);
            status.has_egress_policy = state.peer_policies.get(&ae).is_some_and(|p| !p.is_empty());
            status
        })
        .collect();
    let spool = match &state.spooler {
        Some(spooler) => spooler.status_snapshot().await,
        None => crate::spool::SpoolStatusSnapshot::disabled(cfg.ingest_mode),
    };
    let telemetry = state.metrics.gateway_snapshot();
    Json(GatewayStatusResponse {
        dimse_enabled: cfg.dimse_port.is_some(),
        dimse_ae_title: cfg.dimse_ae_title.clone(),
        dimse_port: cfg.dimse_port,
        dimse_strict_ae: cfg.dimse_strict_ae,
        dimse_tls_enabled: cfg.dimse_tls_enabled,
        dimse_mtls_enabled: cfg.dimse_mtls_enabled,
        dimse_outbound_tls_enabled: global_outbound_tls,
        dimse_allowed_calling_aes: state.calling_aes.list_all(),
        ingest_mode: cfg.ingest_mode,
        prefetch_enabled: cfg.prefetch.enabled,
        prefetch_source_ae: cfg.prefetch.source_ae.clone(),
        prefetch_move_destination_ae: cfg.prefetch.move_destination_ae.clone(),
        prefetch_max_priors: cfg.prefetch.policy.max_priors,
        prefetch_lookback_days: cfg.prefetch.policy.lookback_days,
        prefetch_match_modality: cfg.prefetch.policy.match_modality,
        prefetch_match_body_part: cfg.prefetch.policy.match_body_part,
        peers,
        spool,
        telemetry,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayPeerTestResponse {
    pub ae_title: String,
    pub protocol: String,
    pub endpoint: String,
    pub tls_enabled: bool,
    pub ok: bool,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimse_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    pub detail: String,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct GatewaySpoolFlushRequest {
    #[serde(default)]
    study_uid_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewaySpoolFlushResponse {
    pub flushed_studies: usize,
    pub total_sops: usize,
    pub assembled: Vec<crate::spool::SpoolRecentAssembly>,
}

#[derive(Debug, Serialize)]
pub(super) struct PeerEgressPolicyResponse {
    ae_title: String,
    configured: bool,
    policy: crate::egress::PeerEgressPolicy,
}

pub(super) async fn get_gateway_peer_policy(
    State(state): State<AppState>,
    AxumPath(ae): AxumPath<String>,
) -> Json<PeerEgressPolicyResponse> {
    let clean_ae = ae.trim().to_string();
    let policy_opt = state.peer_policies.get(&clean_ae);
    Json(PeerEgressPolicyResponse {
        ae_title: clean_ae,
        configured: policy_opt.is_some(),
        policy: policy_opt.unwrap_or_default(),
    })
}

pub(super) async fn put_gateway_peer_policy(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(ae): AxumPath<String>,
    Json(policy): Json<crate::egress::PeerEgressPolicy>,
) -> Result<Json<PeerEgressPolicyResponse>, ApiError> {
    let (clean_ae, saved) = state.peer_policies.upsert(&ae, policy)?;
    state.events.publish(
        "gateway.peer_policy_updated",
        serde_json::json!({
            "action": "updated",
            "ae_title": clean_ae,
        }),
    );
    state.audit.record(
        "gateway_peer_policy_updated",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "ae_title": clean_ae,
            "target_transfer_syntax": saved.target_transfer_syntax,
            "tag_override_count": saved.tag_overrides.len(),
            "strip_tag_count": saved.strip_tags.len(),
            "strip_private_tags": saved.strip_private_tags,
        }),
    );
    Ok(Json(PeerEgressPolicyResponse {
        ae_title: clean_ae,
        configured: true,
        policy: saved,
    }))
}

pub(super) async fn delete_gateway_peer_policy(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(ae): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let clean_ae = state.peer_policies.remove(&ae)?;
    state.events.publish(
        "gateway.peer_policy_updated",
        serde_json::json!({
            "action": "deleted",
            "ae_title": clean_ae,
        }),
    );
    state.audit.record(
        "gateway_peer_policy_deleted",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "ae_title": clean_ae,
        }),
    );
    Ok(Json(serde_json::json!({
        "deleted": true,
        "ae_title": clean_ae,
    })))
}

pub(super) async fn query_gateway_mwl(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(req): Json<crate::mwl::MwlQueryRequest>,
) -> Result<Json<crate::mwl::MwlQueryResponse>, ApiError> {
    let source_ae = req.source_ae.trim().to_string();
    if source_ae.is_empty() {
        return Err(ApiError::BadRequest(
            "source_ae must not be empty".to_string(),
        ));
    }
    let Some(dest_spec) = state.peers.get(&source_ae) else {
        return Err(ApiError::BadRequest(format!(
            "unknown or unconfigured MWL source AE: {source_ae}"
        )));
    };
    if is_stow_destination_uri(&dest_spec) {
        return Err(ApiError::BadRequest(format!(
            "peer {source_ae} uses STOW-RS and does not support DIMSE MWL C-FIND"
        )));
    }
    // Validate MWL filter syntax before opening a network association.
    crate::mwl::build_mwl_cfind_dataset(&req).map_err(ApiError::BadRequest)?;

    let local_ae = state.config.dimse_ae_title.as_deref().unwrap_or("TOMO");
    match crate::mwl::query_mwl_peer(
        &dest_spec,
        local_ae,
        &req,
        state.config.dimse_outbound_tls.as_ref(),
    )
    .await
    {
        Ok(resp) => {
            state.metrics.record_mwl_query("success");
            state.audit.record(
                "gateway_mwl_query",
                "ok",
                auth_ext.as_ref().map(|Extension(c)| c),
                serde_json::json!({
                    "source_ae": resp.source_ae,
                    "modality": req.modality,
                    "scheduled_date": req.scheduled_date,
                    "count": resp.count,
                }),
            );
            Ok(Json(resp))
        }
        Err(err) => {
            state.metrics.record_mwl_query("failure");
            state.audit.record(
                "gateway_mwl_query",
                "failure",
                auth_ext.as_ref().map(|Extension(c)| c),
                serde_json::json!({
                    "source_ae": source_ae,
                    "modality": req.modality,
                    "scheduled_date": req.scheduled_date,
                    "error": err,
                }),
            );
            Err(ApiError::BadGateway(err))
        }
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct RegisterGatewayPeerRequest {
    ae_title: String,
    endpoint: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct ReplaceCallingAesRequest {
    calling_aes: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct ReplaceCallingAesResponse {
    static_calling_aes: Vec<String>,
    runtime_calling_aes: Vec<String>,
    allowed_calling_aes: Vec<String>,
    enforced: bool,
}

pub(super) async fn replace_gateway_calling_aes(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(req): Json<ReplaceCallingAesRequest>,
) -> Result<Json<ReplaceCallingAesResponse>, ApiError> {
    let allowed_calling_aes = state.calling_aes.replace_runtime(&req.calling_aes)?;
    let static_calling_aes = state.calling_aes.list_static();
    let runtime_calling_aes = state.calling_aes.list_runtime();
    let enforced = state.calling_aes.is_enforced();
    state.events.publish(
        "gateway.calling_aes_updated",
        serde_json::json!({
            "static_count": static_calling_aes.len(),
            "runtime_count": runtime_calling_aes.len(),
            "enforced": enforced,
        }),
    );
    state.audit.record(
        "gateway_calling_aes_updated",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "static_count": static_calling_aes.len(),
            "runtime_count": runtime_calling_aes.len(),
            "enforced": enforced,
        }),
    );
    Ok(Json(ReplaceCallingAesResponse {
        static_calling_aes,
        runtime_calling_aes,
        allowed_calling_aes,
        enforced,
    }))
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct EnqueueOutboundRequest {
    study_uid: String,
    #[serde(default)]
    series_uid: Option<String>,
    #[serde(default)]
    destination_ae: String,
    #[serde(default)]
    destination_url: Option<String>,
    #[serde(default)]
    bearer_token: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

#[derive(Debug, Serialize)]
struct EnqueueOutboundResponse {
    deduplicated: bool,
    job: crate::outbound_queue::OutboundJobRecord,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn enqueue_outbound_core(
    state: &AppState,
    study_uid: &str,
    series_uid: Option<&str>,
    destination_ae: &str,
    destination_url: Option<&str>,
    bearer_token: Option<String>,
    idempotency_key: Option<String>,
    auth_ctx: Option<&AuthContext>,
) -> Result<(bool, crate::outbound_queue::OutboundJobRecord), ApiError> {
    let Some(queue) = state.outbound_queue.as_ref() else {
        return Err(ApiError::BadRequest(
            "outbound writeback queue is not configured on this server".to_string(),
        ));
    };

    let raw_study = study_uid.trim();
    if raw_study.is_empty() {
        return Err(ApiError::BadRequest(
            "study_uid must not be empty".to_string(),
        ));
    }
    let mut clean_study = raw_study.to_string();
    validate_sql_literal(&clean_study, "study_instance_uid")?;
    if let Some(spooler) = &state.spooler {
        if let Some(resolved) = spooler.resolve_study_uid(&clean_study).await {
            clean_study = resolved;
        }
    }
    let clean_series = series_uid
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    if let Some(ref s_uid) = clean_series {
        validate_sql_literal(s_uid, "series_instance_uid")?;
    }

    let explicit_url = destination_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let dest_ae_raw = destination_ae.trim().to_string();

    let (dest_label, destination_endpoint, transport) = if let Some(url_str) = explicit_url {
        validate_outbound_http_target(&url_str, state.config.block_private_outbound)
            .map_err(ApiError::BadRequest)?;
        let parsed = parse_stow_destination_uri(&url_str).map_err(ApiError::BadRequest)?;
        let label = if dest_ae_raw.is_empty() {
            parsed.original.clone()
        } else {
            dest_ae_raw.clone()
        };
        (
            label,
            parsed.http_url,
            crate::outbound_queue::OutboundTransport::StowRs,
        )
    } else if !dest_ae_raw.is_empty() {
        let Some(target) = state.peers.get(&dest_ae_raw) else {
            return Err(ApiError::BadRequest(format!(
                "unknown or unconfigured move destination AE: {dest_ae_raw}"
            )));
        };
        if is_stow_destination_uri(&target) {
            let parsed = parse_stow_destination_uri(&target).map_err(ApiError::BadRequest)?;
            (
                dest_ae_raw.clone(),
                parsed.http_url,
                crate::outbound_queue::OutboundTransport::StowRs,
            )
        } else {
            crate::dimse::parse_move_destination_uri(&target).map_err(|e| {
                ApiError::BadRequest(format!("invalid move destination {dest_ae_raw}: {e}"))
            })?;
            (
                dest_ae_raw.clone(),
                target,
                crate::outbound_queue::OutboundTransport::DimseCStore,
            )
        }
    } else {
        return Err(ApiError::BadRequest(
            "either destination_ae or destination_url must be provided".to_string(),
        ));
    };

    if let Some(key) = idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(job) = queue.find_idempotent(key).await {
            state.audit.record(
                "gateway_outbound_enqueued",
                "ok",
                auth_ctx,
                serde_json::json!({
                    "job_id": job.job_id,
                    "study_uid_sha256": job.study_uid_sha256,
                    "destination_ae": job.destination_ae,
                    "deduplicated": true,
                    "instance_count": job.instance_count,
                }),
            );
            return Ok((true, job));
        }
    }

    let lance_result = match state
        .store
        .resolve_instance_handles(&clean_study, clean_series.as_deref(), None)
        .await
    {
        Ok(res) => Some(res),
        Err(StoreError::NotFound(_)) if state.spooler.is_some() => None,
        Err(err) => return Err(err.into()),
    };
    let part10_files: Vec<Vec<u8>> = if let Some((dataset, handles)) =
        lance_result.filter(|(_, h)| !h.is_empty())
    {
        let mut files = Vec::with_capacity(handles.len());
        for handle in &handles {
            let input = DicomLanceStore::read_resolved_instance(&dataset, handle).await?;
            let dcm_bytes = tokio::task::spawn_blocking(move || {
                encode_reconstructed_part10(&input, Part10TransferSyntax::ExplicitVrLittleEndian)
            })
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?
            .map_err(ApiError::BadRequest)?;
            files.push(dcm_bytes);
        }
        files
    } else if let Some(spooler) = &state.spooler {
        match spooler
            .read_staged_part10_files(raw_study, clean_series.as_deref())
            .await
            .map_err(|e| {
                ApiError::Io(std::io::Error::other(format!(
                    "failed reading staged study files: {e}"
                )))
            })? {
            Some((staged_study_uid, files)) if !files.is_empty() => {
                clean_study = staged_study_uid;
                files
            }
            _ => {
                return Err(ApiError::NotFound(format!(
                    "no instances found for study {clean_study}"
                )));
            }
        }
    } else {
        return Err(ApiError::NotFound(format!(
            "no instances found for study {clean_study}"
        )));
    };

    let part10_files = if let Some(policy) = state
        .peer_policies
        .get(&dest_label)
        .filter(|p| !p.is_empty())
    {
        tokio::task::spawn_blocking(move || {
            crate::egress::apply_egress_policy_batch(part10_files, &policy)
        })
        .await
        .map_err(|e| ApiError::Io(std::io::Error::other(e.to_string())))?
        .map_err(ApiError::BadRequest)?
    } else {
        part10_files
    };

    let (job, deduplicated) = queue
        .enqueue(crate::outbound_queue::EnqueueOutboundParams {
            idempotency_key,
            study_instance_uid: clean_study,
            series_instance_uid: clean_series,
            destination_ae: dest_label,
            destination_endpoint,
            transport,
            bearer_token,
            part10_files,
        })
        .await?;

    state.audit.record(
        "gateway_outbound_enqueued",
        "ok",
        auth_ctx,
        serde_json::json!({
            "job_id": job.job_id,
            "study_uid_sha256": job.study_uid_sha256,
            "destination_ae": job.destination_ae,
            "deduplicated": deduplicated,
            "instance_count": job.instance_count,
        }),
    );
    Ok((deduplicated, job))
}

pub(super) async fn enqueue_gateway_outbound(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(req): Json<EnqueueOutboundRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let (deduplicated, job) = enqueue_outbound_core(
        &state,
        &req.study_uid,
        req.series_uid.as_deref(),
        &req.destination_ae,
        req.destination_url.as_deref(),
        req.bearer_token,
        req.idempotency_key,
        auth_ext.as_ref().map(|Extension(c)| c),
    )
    .await?;
    let status = if deduplicated {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(EnqueueOutboundResponse { deduplicated, job })))
}

pub(super) async fn get_gateway_outbound_status(
    State(state): State<AppState>,
) -> Json<crate::outbound_queue::OutboundQueueStatus> {
    let status = match state.outbound_queue.as_ref() {
        Some(q) => q.status_snapshot().await,
        None => crate::outbound_queue::OutboundQueueStatus {
            enabled: false,
            queue_dir: String::new(),
            pending: 0,
            retrying: 0,
            delivered: 0,
            dead_letter: 0,
            recent_jobs: Vec::new(),
        },
    };
    Json(status)
}

pub(super) async fn retry_gateway_outbound_job(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(job_id): AxumPath<String>,
) -> Result<Json<crate::outbound_queue::OutboundJobRecord>, ApiError> {
    let Some(queue) = state.outbound_queue.as_ref() else {
        return Err(ApiError::BadRequest(
            "outbound writeback queue is not configured on this server".to_string(),
        ));
    };
    let job = queue.retry_job(&job_id).await?;
    state.audit.record(
        "gateway_outbound_retried",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "job_id": job.job_id,
            "study_uid_sha256": job.study_uid_sha256,
            "destination_ae": job.destination_ae,
        }),
    );
    Ok(Json(job))
}

pub(super) async fn register_gateway_peer(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(req): Json<RegisterGatewayPeerRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if is_stow_destination_uri(&req.endpoint) {
        validate_outbound_http_target(&req.endpoint, state.config.block_private_outbound)
            .map_err(ApiError::BadRequest)?;
    }
    let (clean_ae, stored_spec) = state.peers.upsert_runtime(&req.ae_title, &req.endpoint)?;
    let mut status = classify_gateway_peer(
        &clean_ae,
        &stored_spec,
        state.config.dimse_outbound_tls.is_some(),
        true,
    );
    status.has_egress_policy = state
        .peer_policies
        .get(&clean_ae)
        .is_some_and(|p| !p.is_empty());
    state.events.publish(
        "gateway.peers_updated",
        serde_json::json!({
            "action": "registered",
            "ae_title": status.ae_title,
            "protocol": status.protocol,
        }),
    );
    state.audit.record(
        "gateway_peer_registered",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "ae_title": status.ae_title,
            "protocol": status.protocol,
            "endpoint": status.endpoint,
            "tls_enabled": status.tls_enabled,
        }),
    );
    Ok((StatusCode::CREATED, Json(status)))
}

pub(super) async fn delete_gateway_peer(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(ae): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let clean_ae = state.peers.remove_runtime(&ae)?;
    state.events.publish(
        "gateway.peers_updated",
        serde_json::json!({
            "action": "deleted",
            "ae_title": clean_ae,
        }),
    );
    state.audit.record(
        "gateway_peer_deleted",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "ae_title": clean_ae,
        }),
    );
    Ok(Json(serde_json::json!({
        "deleted": true,
        "ae_title": clean_ae,
    })))
}

pub(crate) async fn run_gateway_peer_test(
    state: &AppState,
    ae: &str,
    auth_ctx: Option<&AuthContext>,
) -> Result<GatewayPeerTestResponse, ApiError> {
    const PEER_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    let ae_clean = ae.trim().to_string();
    let Some(target_spec) = state.peers.get(&ae_clean) else {
        return Err(ApiError::NotFound(format!(
            "unknown gateway peer AE: {ae_clean}"
        )));
    };

    let mut peer = classify_gateway_peer(
        &ae_clean,
        &target_spec,
        state.config.dimse_outbound_tls.is_some(),
        false,
    );
    peer.has_egress_policy = state
        .peer_policies
        .get(&ae_clean)
        .is_some_and(|p| !p.is_empty());
    let started = std::time::Instant::now();
    let (ok, dimse_status, http_status, detail) = if is_stow_destination_uri(&target_spec) {
        match parse_stow_destination_uri(&target_spec) {
            Ok(parsed) => match reqwest::Client::builder()
                .timeout(PEER_PROBE_TIMEOUT)
                .build()
            {
                Ok(client) => match client
                    .request(reqwest::Method::OPTIONS, &parsed.http_url)
                    .send()
                    .await
                {
                    Ok(resp) => {
                        let code = resp.status().as_u16();
                        (
                            code < 500,
                            None,
                            Some(code),
                            format!("HTTP {code} from {}", peer.endpoint),
                        )
                    }
                    Err(err) => {
                        let sanitized_err = err.without_url();
                        (
                            false,
                            None,
                            None,
                            format!("STOW-RS probe to {} failed: {sanitized_err}", peer.endpoint),
                        )
                    }
                },
                Err(err) => (
                    false,
                    None,
                    None,
                    format!("failed building HTTP probe client: {err}"),
                ),
            },
            Err(err) => (false, None, None, format!("invalid STOW-RS URI: {err}")),
        }
    } else {
        match crate::dimse::parse_move_destination_uri(&target_spec) {
            Ok(parsed) => match tokio::time::timeout(
                PEER_PROBE_TIMEOUT,
                tokio::net::lookup_host(parsed.address.as_str()),
            )
            .await
            {
                Ok(Ok(mut addrs)) => {
                    if let Some(addr) = addrs.next() {
                        let local_ae = state.config.dimse_ae_title.as_deref().unwrap_or("TOMO");
                        match tokio::time::timeout(
                            PEER_PROBE_TIMEOUT,
                            crate::dimse::send_c_echo_to_resolved_target(
                                addr,
                                &parsed,
                                local_ae,
                                &ae_clean,
                                state.config.dimse_outbound_tls.as_ref(),
                            ),
                        )
                        .await
                        {
                            Ok(Ok(status)) => {
                                let is_ok = status == crate::dimse::DIMSE_STATUS_SUCCESS;
                                let msg = if is_ok {
                                    format!("C-ECHO success (0x{status:04X})")
                                } else {
                                    format!("C-ECHO returned status 0x{status:04X}")
                                };
                                (is_ok, Some(status), None, msg)
                            }
                            Ok(Err(err)) => (false, None, None, format!("C-ECHO failed: {err}")),
                            Err(_) => (false, None, None, "C-ECHO timed out after 5s".to_string()),
                        }
                    } else {
                        (
                            false,
                            None,
                            None,
                            format!("no socket addresses resolved for {}", parsed.address),
                        )
                    }
                }
                Ok(Err(err)) => (false, None, None, format!("DNS lookup failed: {err}")),
                Err(_) => (
                    false,
                    None,
                    None,
                    "DNS lookup timed out after 5s".to_string(),
                ),
            },
            Err(err) => (
                false,
                None,
                None,
                format!("invalid DIMSE destination: {err}"),
            ),
        }
    };

    let latency_ms = started.elapsed().as_millis() as u64;
    let outcome = if ok { "success" } else { "failure" };
    state
        .metrics
        .record_gateway_peer_test(&peer.protocol, outcome);
    state.audit.record(
        "gateway_peer_tested",
        outcome,
        auth_ctx,
        serde_json::json!({
            "ae_title": peer.ae_title,
            "protocol": peer.protocol,
            "endpoint": peer.endpoint,
            "tls_enabled": peer.tls_enabled,
            "ok": ok,
            "latency_ms": latency_ms,
            "dimse_status": dimse_status,
            "http_status": http_status,
        }),
    );

    Ok(GatewayPeerTestResponse {
        ae_title: peer.ae_title,
        protocol: peer.protocol,
        endpoint: peer.endpoint,
        tls_enabled: peer.tls_enabled,
        ok,
        latency_ms,
        dimse_status,
        http_status,
        detail,
    })
}

pub(super) async fn test_gateway_peer(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(ae): AxumPath<String>,
) -> Result<Json<GatewayPeerTestResponse>, ApiError> {
    let resp = run_gateway_peer_test(&state, &ae, auth_ext.as_ref().map(|Extension(c)| c)).await?;
    Ok(Json(resp))
}

pub(super) async fn flush_gateway_spool(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    payload: Option<Json<GatewaySpoolFlushRequest>>,
) -> Result<Json<GatewaySpoolFlushResponse>, ApiError> {
    let Some(spooler) = &state.spooler else {
        return Err(ApiError::BadRequest(
            "study spooler is not enabled (start with --spool-dir)".to_string(),
        ));
    };

    let target_hash = payload
        .and_then(|Json(req)| req.study_uid_hash)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let flushed = if let Some(ref hash) = target_hash {
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ApiError::BadRequest(
                "study_uid_hash must be a 64-character hex SHA-256 digest".to_string(),
            ));
        }
        match spooler
            .flush_by_study_hash(hash)
            .await
            .map_err(|e| ApiError::BadGateway(format!("spool flush failed: {e}")))?
        {
            Some(summary) => vec![summary],
            None => {
                return Err(ApiError::NotFound(format!(
                    "inflight study hash not found: {hash}"
                )));
            }
        }
    } else {
        spooler
            .flush_all()
            .await
            .map_err(|e| ApiError::BadGateway(format!("spool flush failed: {e}")))?
    };

    let assembled: Vec<crate::spool::SpoolRecentAssembly> = flushed
        .iter()
        .map(crate::spool::SpoolRecentAssembly::from)
        .collect();
    let flushed_studies = assembled.len();
    let total_sops = assembled.iter().map(|a| a.sop_count).sum();
    let study_uid_hashes: Vec<&str> = assembled
        .iter()
        .map(|a| a.study_uid_sha256.as_str())
        .collect();

    state.metrics.record_spool_manual_flush();
    state.audit.record(
        "spool_flushed",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "flushed_studies": flushed_studies,
            "total_sops": total_sops,
            "study_uid_hashes": study_uid_hashes,
        }),
    );

    Ok(Json(GatewaySpoolFlushResponse {
        flushed_studies,
        total_sops,
        assembled,
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct RouteStudyRequest {
    #[serde(default)]
    pub destination_ae: String,
    #[serde(default)]
    pub destination_url: Option<String>,
    #[serde(default)]
    pub bearer_token: Option<String>,
    #[serde(default)]
    pub series_uid: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RouteStudyResponse {
    pub study_instance_uid: String,
    pub series_instance_uid: Option<String>,
    pub destination_ae: String,
    pub instances_total: usize,
    pub instances_sent: usize,
    pub instances_failed: usize,
    pub status: String,
}

pub(super) async fn route_study_to_pacs(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(study): AxumPath<String>,
    Json(req): Json<RouteStudyRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let mut clean_study = study.trim().to_string();
    validate_sql_literal(&clean_study, "study_instance_uid")?;
    if let Some(spooler) = &state.spooler {
        if let Some(resolved) = spooler.resolve_study_uid(&clean_study).await {
            clean_study = resolved;
        }
    }
    let clean_series = req
        .series_uid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    if let Some(ref s_uid) = clean_series {
        validate_sql_literal(s_uid, "series_instance_uid")?;
    }

    let explicit_url = req
        .destination_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let dest_ae_raw = req.destination_ae.trim().to_string();

    enum RouteTarget {
        Dimse {
            label: String,
            parsed: crate::dimse::MoveDestinationTarget,
            addr: SocketAddr,
        },
        Stow {
            label: String,
            http_url: String,
        },
    }

    let route_target = if let Some(ref url_str) = explicit_url {
        let parsed_stow = parse_stow_destination_uri(url_str).map_err(ApiError::BadRequest)?;
        let label = if dest_ae_raw.is_empty() {
            parsed_stow.original.clone()
        } else {
            dest_ae_raw.clone()
        };
        RouteTarget::Stow {
            label,
            http_url: parsed_stow.http_url,
        }
    } else if !dest_ae_raw.is_empty() {
        let Some(dest_target_str) = state.peers.get(&dest_ae_raw) else {
            return Err(ApiError::BadRequest(format!(
                "unknown or unconfigured move destination AE: {dest_ae_raw}"
            )));
        };
        if is_stow_destination_uri(&dest_target_str) {
            let parsed_stow =
                parse_stow_destination_uri(&dest_target_str).map_err(ApiError::BadRequest)?;
            RouteTarget::Stow {
                label: dest_ae_raw.clone(),
                http_url: parsed_stow.http_url,
            }
        } else {
            let parsed_dest =
                crate::dimse::parse_move_destination_uri(&dest_target_str).map_err(|e| {
                    ApiError::BadRequest(format!("invalid move destination {dest_ae_raw}: {e}"))
                })?;
            let mut resolved_addrs = tokio::net::lookup_host(parsed_dest.address.clone())
                .await
                .map_err(|e| {
                    state.metrics.record_study_route("failure");
                    audit_study_routed(
                        &clean_study,
                        clean_series.as_deref(),
                        &dest_ae_raw,
                        0,
                        0,
                        "failure",
                    );
                    state.audit.record(
                        "study_routed",
                        "failure",
                        auth_ext.as_ref().map(|Extension(c)| c),
                        serde_json::json!({
                            "study_instance_uid": clean_study,
                            "series_instance_uid": clean_series,
                            "destination_ae": dest_ae_raw,
                            "error": format!("DNS lookup failed: {e}"),
                        }),
                    );
                    ApiError::BadGateway(format!(
                        "failed resolving DIMSE destination {dest_ae_raw}: {e}"
                    ))
                })?;
            let Some(dest_addr) = resolved_addrs.next() else {
                return Err(ApiError::BadGateway(format!(
                    "no socket addresses resolved for DIMSE destination {dest_ae_raw}"
                )));
            };
            drop(resolved_addrs);
            RouteTarget::Dimse {
                label: dest_ae_raw.clone(),
                parsed: parsed_dest,
                addr: dest_addr,
            }
        }
    } else {
        return Err(ApiError::BadRequest(
            "either destination_ae or destination_url must be provided".to_string(),
        ));
    };

    let lance_result = match state
        .store
        .resolve_instance_handles(&clean_study, clean_series.as_deref(), None)
        .await
    {
        Ok(res) => Some(res),
        Err(StoreError::NotFound(_)) if state.spooler.is_some() => None,
        Err(err) => return Err(err.into()),
    };
    let part10_files: Vec<Vec<u8>> = if let Some((dataset, handles)) =
        lance_result.filter(|(_, h)| !h.is_empty())
    {
        let mut files = Vec::with_capacity(handles.len());
        for handle in &handles {
            let input = DicomLanceStore::read_resolved_instance(&dataset, handle).await?;
            let dcm_bytes = tokio::task::spawn_blocking(move || {
                encode_reconstructed_part10(&input, Part10TransferSyntax::ExplicitVrLittleEndian)
            })
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?
            .map_err(ApiError::BadRequest)?;
            files.push(dcm_bytes);
        }
        files
    } else if let Some(spooler) = &state.spooler {
        match spooler
            .read_staged_part10_files(study.trim(), clean_series.as_deref())
            .await
            .map_err(|e| {
                ApiError::Io(std::io::Error::other(format!(
                    "failed reading staged study files: {e}"
                )))
            })? {
            Some((staged_study_uid, files)) if !files.is_empty() => {
                clean_study = staged_study_uid;
                files
            }
            _ => {
                return Err(ApiError::NotFound(format!(
                    "no instances found for study {clean_study}"
                )));
            }
        }
    } else {
        return Err(ApiError::NotFound(format!(
            "no instances found for study {clean_study}"
        )));
    };
    let total = part10_files.len();

    let dest_label_for_policy = match &route_target {
        RouteTarget::Stow { label, .. } | RouteTarget::Dimse { label, .. } => label.clone(),
    };
    let part10_files = if let Some(policy) = state
        .peer_policies
        .get(&dest_label_for_policy)
        .filter(|p| !p.is_empty())
    {
        tokio::task::spawn_blocking(move || {
            crate::egress::apply_egress_policy_batch(part10_files, &policy)
        })
        .await
        .map_err(|e| ApiError::Io(std::io::Error::other(e.to_string())))?
        .map_err(ApiError::BadRequest)?
    } else {
        part10_files
    };

    let slices: Vec<&[u8]> = part10_files.iter().map(Vec::as_slice).collect();
    let (dest_label, sent, failed) = match route_target {
        RouteTarget::Stow { label, http_url } => {
            match send_stow_rs_part10_batch(
                &http_url,
                &slices,
                req.bearer_token.as_deref(),
                std::time::Duration::from_secs(30),
            )
            .await
            {
                Ok(push_res) => {
                    state.metrics.record_stow_push("success");
                    (label, push_res.instances_sent, 0usize)
                }
                Err(err) => {
                    state.metrics.record_stow_push("failure");
                    state.metrics.record_study_route("failure");
                    audit_study_routed(
                        &clean_study,
                        clean_series.as_deref(),
                        &label,
                        0,
                        total,
                        "failure",
                    );
                    state.audit.record(
                        "study_routed",
                        "failure",
                        auth_ext.as_ref().map(|Extension(c)| c),
                        serde_json::json!({
                            "study_instance_uid": clean_study,
                            "series_instance_uid": clean_series,
                            "destination_ae": label,
                            "transport": "stow_rs",
                            "instances_total": total,
                            "instances_sent": 0,
                            "instances_failed": total,
                            "error": err,
                        }),
                    );
                    return Err(ApiError::BadGateway(format!(
                        "STOW-RS forwarding to {label} failed: {err}"
                    )));
                }
            }
        }
        RouteTarget::Dimse {
            label,
            parsed,
            addr,
        } => {
            let local_ae = state.config.dimse_ae_title.as_deref().unwrap_or("TOMO");
            let statuses = crate::dimse::send_c_store_part10_batch_to_resolved_target(
                addr,
                &parsed,
                local_ae,
                &label,
                &slices,
                state.config.dimse_outbound_tls.as_ref(),
            )
            .await
            .map_err(|e| {
                state.metrics.record_study_route("failure");
                audit_study_routed(
                    &clean_study,
                    clean_series.as_deref(),
                    &label,
                    0,
                    total,
                    "failure",
                );
                state.audit.record(
                    "study_routed",
                    "failure",
                    auth_ext.as_ref().map(|Extension(c)| c),
                    serde_json::json!({
                        "study_instance_uid": clean_study,
                        "series_instance_uid": clean_series,
                        "destination_ae": label,
                        "instances_total": total,
                        "instances_sent": 0,
                        "instances_failed": total,
                    }),
                );
                ApiError::BadGateway(format!("DIMSE C-STORE forwarding to {label} failed: {e}"))
            })?;

            let mut s = 0usize;
            let mut f = 0usize;
            for st in statuses {
                if st == crate::dimse::DIMSE_STATUS_SUCCESS {
                    s += 1;
                    state.metrics.record_dimse_c_move_instance_sent();
                } else {
                    f += 1;
                }
            }
            (label, s, f)
        }
    };

    let (outcome, status_str) = if failed > 0 && sent == 0 {
        ("failure", "failed")
    } else if failed > 0 {
        ("warning", "partial")
    } else {
        ("success", "ok")
    };
    state.metrics.record_study_route(outcome);
    audit_study_routed(
        &clean_study,
        clean_series.as_deref(),
        &dest_label,
        sent,
        failed,
        outcome,
    );
    state.audit.record(
        "study_routed",
        outcome,
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "study_instance_uid": clean_study,
            "series_instance_uid": clean_series,
            "destination_ae": dest_label,
            "instances_total": total,
            "instances_sent": sent,
            "instances_failed": failed,
        }),
    );

    Ok(Json(RouteStudyResponse {
        study_instance_uid: clean_study,
        series_instance_uid: clean_series,
        destination_ae: dest_label,
        instances_total: total,
        instances_sent: sent,
        instances_failed: failed,
        status: status_str.to_string(),
    }))
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct PrefetchStudyRequest {
    #[serde(default)]
    source_ae: Option<String>,
    #[serde(default)]
    move_destination_ae: Option<String>,
    #[serde(default)]
    max_priors: Option<usize>,
    #[serde(default)]
    lookback_days: Option<u32>,
    #[serde(default)]
    match_modality: Option<bool>,
    #[serde(default)]
    match_body_part: Option<bool>,
    #[serde(default)]
    dry_run: Option<bool>,
}

pub(crate) struct PrefetchStudyParams {
    pub source_ae: Option<String>,
    pub move_destination_ae: Option<String>,
    pub max_priors: Option<usize>,
    pub lookback_days: Option<u32>,
    pub match_modality: Option<bool>,
    pub match_body_part: Option<bool>,
    pub dry_run: Option<bool>,
}

pub(crate) async fn run_prefetch_for_study_params(
    state: &AppState,
    study_uid: &str,
    params: &PrefetchStudyParams,
    auth_ctx: Option<&AuthContext>,
) -> Result<PrefetchExecutionReport, ApiError> {
    let req = PrefetchStudyRequest {
        source_ae: params.source_ae.clone(),
        move_destination_ae: params.move_destination_ae.clone(),
        max_priors: params.max_priors,
        lookback_days: params.lookback_days,
        match_modality: params.match_modality,
        match_body_part: params.match_body_part,
        dry_run: params.dry_run,
    };
    run_prefetch_for_study(state, study_uid, &req, auth_ctx).await
}

async fn run_prefetch_for_study(
    state: &AppState,
    study_uid: &str,
    req: &PrefetchStudyRequest,
    auth_ctx: Option<&AuthContext>,
) -> Result<PrefetchExecutionReport, ApiError> {
    let source_ae = req
        .source_ae
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            state
                .config
                .prefetch
                .source_ae
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| {
            ApiError::BadRequest(
                "source_ae must be provided in request or via --prefetch-source-ae".to_string(),
            )
        })?
        .to_string();

    let Some(source_dest_spec) = state.peers.get(&source_ae) else {
        return Err(ApiError::BadRequest(format!(
            "unknown or unconfigured prefetch source AE: {source_ae}"
        )));
    };
    if is_stow_destination_uri(&source_dest_spec) {
        return Err(ApiError::BadRequest(format!(
            "prefetch source AE {source_ae} is configured as a STOW-RS URL; prior-study prefetch requires a DIMSE C-FIND/C-MOVE peer"
        )));
    }

    let local_ae = state.config.dimse_ae_title.as_deref().unwrap_or("TOMO");
    let move_dest_ae = req
        .move_destination_ae
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            state
                .config
                .prefetch
                .move_destination_ae
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(local_ae)
        .to_string();

    let policy = PrefetchPolicy {
        max_priors: req
            .max_priors
            .unwrap_or(state.config.prefetch.policy.max_priors),
        lookback_days: req
            .lookback_days
            .unwrap_or(state.config.prefetch.policy.lookback_days),
        match_modality: req
            .match_modality
            .unwrap_or(state.config.prefetch.policy.match_modality),
        match_body_part: req
            .match_body_part
            .unwrap_or(state.config.prefetch.policy.match_body_part),
    };
    let dry_run = req.dry_run.unwrap_or(false);

    let resolved_study = if let Some(spooler) = &state.spooler {
        spooler
            .resolve_study_uid(study_uid)
            .await
            .unwrap_or_else(|| study_uid.to_string())
    } else {
        study_uid.to_string()
    };

    let rows = match state
        .store
        .query_series_rows(Some(&resolved_study), None, None)
        .await
    {
        Ok(r) => r,
        Err(StoreError::NotFound(_)) if state.spooler.is_some() => Vec::new(),
        Err(err) => return Err(err.into()),
    };
    let current = match study_candidate_from_series(&rows) {
        Some(cand) => cand,
        None => {
            if let Some(spooler) = &state.spooler {
                match spooler
                    .first_staged_part10_path(study_uid)
                    .await
                    .map_err(|e| {
                        ApiError::Io(std::io::Error::other(format!(
                            "failed reading staged manifest for prefetch: {e}"
                        )))
                    })? {
                    Some((manifest, path)) => {
                        let fallback_uid = manifest.study_instance_uid.clone();
                        let fallback_modality = manifest
                            .series
                            .first()
                            .map(|s| s.modality.clone())
                            .unwrap_or_default();
                        tokio::task::spawn_blocking(move || {
                            let obj = dicom_object::OpenFileOptions::new()
                                .read_until(dicom_dictionary_std::tags::PIXEL_DATA)
                                .open_file(&path)
                                .map_err(|e| {
                                    ApiError::Io(std::io::Error::other(format!(
                                        "failed reading staged DICOM header for prefetch: {e}"
                                    )))
                                })?;
                            let get_str = |tag| {
                                obj.element_opt(tag)
                                    .ok()
                                    .flatten()
                                    .and_then(|el| el.to_str().ok())
                                    .map(|s| s.trim().trim_end_matches('\0').trim().to_string())
                                    .unwrap_or_default()
                            };
                            let uid = get_str(dicom_dictionary_std::tags::STUDY_INSTANCE_UID);
                            let modality = get_str(dicom_dictionary_std::tags::MODALITY);
                            Ok::<_, ApiError>(crate::prefetch::StudyCandidate {
                                study_instance_uid: if uid.is_empty() { fallback_uid } else { uid },
                                patient_id: get_str(dicom_dictionary_std::tags::PATIENT_ID),
                                study_date: get_str(dicom_dictionary_std::tags::STUDY_DATE),
                                modality: if modality.is_empty() {
                                    fallback_modality
                                } else {
                                    modality
                                },
                                body_part: get_str(dicom_dictionary_std::tags::BODY_PART_EXAMINED),
                            })
                        })
                        .await
                        .map_err(|e| ApiError::Io(std::io::Error::other(e.to_string())))??
                    }
                    None => {
                        return Err(ApiError::NotFound(format!(
                            "no series found for study {study_uid}"
                        )));
                    }
                }
            } else {
                return Err(ApiError::NotFound(format!(
                    "no series found for study {study_uid}"
                )));
            }
        }
    };

    let study_uid_sha256 = sha256_hex(&current.study_instance_uid);
    let report = match execute_prior_prefetch_with_guard(
        &state.store,
        &current,
        &source_ae,
        &source_dest_spec,
        local_ae,
        &move_dest_ae,
        state.config.dimse_outbound_tls.as_ref(),
        &policy,
        dry_run,
        Some(&state.prefetched_study_uids),
    )
    .await
    {
        Ok(rep) => rep,
        Err(err) => {
            state.metrics.record_prefetch_run("failure", 0);
            state.audit.record(
                "study_prefetched",
                "failure",
                auth_ctx,
                serde_json::json!({
                    "study_uid_sha256": study_uid_sha256,
                    "source_ae": source_ae,
                    "move_destination_ae": move_dest_ae,
                    "dry_run": dry_run,
                }),
            );
            return Err(ApiError::BadGateway(err));
        }
    };

    let priors_moved = report.moved_priors.iter().filter(|p| p.succeeded).count() as u64;
    let priors_failed = report.moved_priors.iter().filter(|p| !p.succeeded).count();
    let outcome = if dry_run {
        "dry_run"
    } else if priors_failed > 0 && priors_moved == 0 {
        "failure"
    } else if priors_failed > 0 {
        "warning"
    } else {
        "success"
    };
    state.metrics.record_prefetch_run(outcome, priors_moved);
    state.audit.record(
        "study_prefetched",
        outcome,
        auth_ctx,
        serde_json::json!({
            "study_uid_sha256": study_uid_sha256,
            "source_ae": report.source_ae,
            "move_destination_ae": report.move_destination_ae,
            "dry_run": report.dry_run,
            "candidates_found": report.candidates_found,
            "selected_count": report.selected_prior_uids.len(),
            "already_local_count": report.already_local_uids.len(),
            "priors_moved": priors_moved,
            "priors_failed": priors_failed,
            "total_completed_subops": report.total_completed_subops,
            "total_failed_subops": report.total_failed_subops,
        }),
    );

    if !dry_run {
        emit_domain_event(
            state,
            "prefetch.completed",
            serde_json::json!({
                "study_uid_sha256": study_uid_sha256,
                "source_ae": report.source_ae,
                "move_destination_ae": report.move_destination_ae,
                "selected_count": report.selected_prior_uids.len(),
                "priors_moved": priors_moved,
                "total_completed_subops": report.total_completed_subops,
            }),
        );
    }

    Ok(report)
}

pub(super) async fn prefetch_study_priors(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(study): AxumPath<String>,
    body: Option<Json<PrefetchStudyRequest>>,
) -> Result<impl IntoResponse, ApiError> {
    let clean_study = study.trim().to_string();
    validate_sql_literal(&clean_study, "study_instance_uid")?;
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let report = run_prefetch_for_study(
        &state,
        &clean_study,
        &req,
        auth_ext.as_ref().map(|Extension(c)| c),
    )
    .await?;
    Ok(Json(report))
}

pub(super) fn maybe_spawn_auto_prefetch(state: &AppState, study_uids: &[String]) {
    if !state.config.prefetch.enabled || study_uids.is_empty() {
        return;
    }
    let mut to_prefetch = Vec::new();
    if let Ok(mut seen) = state.prefetched_study_uids.write() {
        for uid in study_uids {
            if seen.insert(uid.clone()) {
                to_prefetch.push(uid.clone());
            }
        }
    }
    if to_prefetch.is_empty() {
        return;
    }
    let state_clone = state.clone();
    tokio::spawn(async move {
        let req = PrefetchStudyRequest::default();
        for uid in to_prefetch {
            if let Err(err) = run_prefetch_for_study(&state_clone, &uid, &req, None).await {
                tracing::warn!(error = %err, "auto prior-study prefetch failed");
            }
        }
    });
}
