//! Typed Protobuf/gRPC gateway control and streaming event plane (`opentomo.gateway.v1.GatewayService`).
#![allow(clippy::result_large_err)]

use std::collections::HashSet;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_stream::wrappers::{BroadcastStream, ReceiverStream};
use tokio_stream::{Stream, StreamExt};
use tonic::metadata::MetadataMap;
use tonic::transport::server::Connected;
use tonic::transport::Server;
use tonic::{Request, Response, Status};

use crate::api::{
    classify_gateway_peer, enqueue_outbound_core, run_gateway_peer_test,
    run_prefetch_for_study_params, ApiError, AppState, PrefetchStudyParams,
};
use crate::auth::{authenticate_token, token_fingerprint, AuthContext, OidcAuthError, Role};
use crate::dimse::{DimseTlsConfig, ReloadableTlsAcceptor};
use crate::egress::PeerEgressPolicy as DomainEgressPolicy;
use crate::mwl::{build_mwl_cfind_dataset, query_mwl_peer, MwlQueryRequest};
use crate::outbound_queue::{OutboundJobRecord, OutboundJobState, OutboundTransport};
use crate::peers::GatewayPeerError;
use crate::spool::{AssembledStudySummary, ZeroPhiSeriesSummary as DomainSeriesSummary};
use crate::stow_client::is_stow_destination_uri;
use crate::webhooks::validate_outbound_http_target;

pub mod pb {
    tonic::include_proto!("opentomo.gateway.v1");
}

pub mod health_pb {
    tonic::include_proto!("grpc.health.v1");
}

use health_pb::health_check_response::ServingStatus;
use health_pb::health_server::{Health, HealthServer};
use pb::gateway_service_server::{GatewayService, GatewayServiceServer};

#[derive(Clone)]
pub struct GatewayGrpcService {
    state: AppState,
}

impl GatewayGrpcService {
    pub fn new(state: AppState) -> Self {
        Self { state }
    }

    async fn authorize(
        &self,
        metadata: &MetadataMap,
        required: Role,
    ) -> Result<Option<AuthContext>, Status> {
        let cfg = &self.state.config;
        if cfg.read_only && required > Role::Read {
            self.state.metrics.record_auth_forbidden();
            self.state.audit.record(
                "read_only_rejected",
                "denied",
                None,
                serde_json::json!({
                    "transport": "grpc",
                    "required_role": required.as_str(),
                }),
            );
            return Err(Status::failed_precondition(
                "server is running in read-only replica mode",
            ));
        }
        if !cfg.auth_enabled() {
            return Ok(None);
        }
        let header = metadata
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .unwrap_or("");
        let Some(token) = header
            .strip_prefix("Bearer ")
            .or_else(|| header.strip_prefix("bearer "))
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            self.state.metrics.record_auth_failure();
            return Err(Status::unauthenticated("missing bearer token"));
        };
        let mut matched = authenticate_token(
            token,
            cfg.api_token.as_deref(),
            &cfg.read_tokens,
            &cfg.annotate_tokens,
            &cfg.admin_tokens,
        )
        .map(|role| (role, token_fingerprint(token)));

        if matched.is_none() {
            if let Some(verifier) = &self.state.oidc_verifier {
                match verifier.verify_token(token).await {
                    Ok((role, fingerprint)) => {
                        matched = Some((role, fingerprint));
                    }
                    Err(OidcAuthError::MissingRole { actor_fingerprint }) => {
                        let auth_ctx = AuthContext {
                            role: Role::Read,
                            actor_fingerprint: Some(actor_fingerprint),
                            auth_enabled: true,
                        };
                        self.state.metrics.record_auth_forbidden();
                        self.state.audit.record(
                            "auth_forbidden",
                            "denied",
                            Some(&auth_ctx),
                            serde_json::json!({
                                "transport": "grpc",
                                "reason": "oidc_missing_role",
                            }),
                        );
                        return Err(Status::permission_denied(
                            "OIDC token does not carry a recognized role",
                        ));
                    }
                    Err(OidcAuthError::TenantMismatch {
                        actor_fingerprint, ..
                    }) => {
                        let auth_ctx = AuthContext {
                            role: Role::Read,
                            actor_fingerprint: Some(actor_fingerprint),
                            auth_enabled: true,
                        };
                        self.state.metrics.record_auth_forbidden();
                        self.state.audit.record(
                            "auth_forbidden",
                            "denied",
                            Some(&auth_ctx),
                            serde_json::json!({
                                "transport": "grpc",
                                "reason": "oidc_tenant_mismatch",
                            }),
                        );
                        return Err(Status::permission_denied(
                            "OIDC token tenant claim mismatch",
                        ));
                    }
                    Err(OidcAuthError::InvalidToken(_)) => {}
                }
            }
        }

        let Some((role, fingerprint)) = matched else {
            self.state.metrics.record_auth_failure();
            return Err(Status::unauthenticated("invalid bearer token"));
        };
        if role < required {
            let auth_ctx = AuthContext {
                role,
                actor_fingerprint: Some(fingerprint),
                auth_enabled: true,
            };
            self.state.metrics.record_auth_forbidden();
            self.state.audit.record(
                "auth_forbidden",
                "denied",
                Some(&auth_ctx),
                serde_json::json!({
                    "transport": "grpc",
                    "required_role": required.as_str(),
                    "reason": "insufficient_role",
                }),
            );
            return Err(Status::permission_denied(format!(
                "insufficient role: requires {required:?}"
            )));
        }
        Ok(Some(AuthContext {
            role,
            actor_fingerprint: Some(fingerprint),
            auth_enabled: true,
        }))
    }
}

fn status_from_api_error(err: ApiError) -> Status {
    match err {
        ApiError::BadRequest(msg) => Status::invalid_argument(msg),
        ApiError::Unauthorized(msg) => Status::unauthenticated(msg),
        ApiError::Forbidden(msg) => Status::permission_denied(msg),
        ApiError::NotFound(msg) => Status::not_found(msg),
        ApiError::Conflict(msg) => Status::already_exists(msg),
        ApiError::RequestTimeout(msg) => Status::deadline_exceeded(msg),
        ApiError::BadGateway(msg) => Status::unavailable(msg),
        other => Status::internal(other.to_string()),
    }
}

fn status_from_peer_error(err: GatewayPeerError) -> Status {
    match err {
        GatewayPeerError::Invalid(msg) => Status::invalid_argument(msg),
        GatewayPeerError::Conflict(msg) => Status::already_exists(msg),
        GatewayPeerError::NotFound(msg) => Status::not_found(msg),
        GatewayPeerError::TooManyPeers => Status::resource_exhausted(err.to_string()),
    }
}

fn to_pb_peer_status(s: crate::api::GatewayPeerStatus) -> pb::PeerStatus {
    pb::PeerStatus {
        ae_title: s.ae_title,
        protocol: s.protocol,
        endpoint: s.endpoint,
        tls_enabled: s.tls_enabled,
        supports_prefetch: s.supports_prefetch,
        source: s.source,
        removable: s.removable,
        has_egress_policy: s.has_egress_policy,
    }
}

fn to_pb_policy(p: DomainEgressPolicy) -> pb::PeerEgressPolicy {
    pb::PeerEgressPolicy {
        target_transfer_syntax: p.target_transfer_syntax.unwrap_or_default(),
        tag_overrides: p.tag_overrides.into_iter().collect(),
        strip_tags: p.strip_tags.into_iter().collect(),
        strip_private_tags: p.strip_private_tags,
    }
}

fn from_pb_policy(p: pb::PeerEgressPolicy) -> DomainEgressPolicy {
    let target_transfer_syntax = {
        let trimmed = p.target_transfer_syntax.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    };
    DomainEgressPolicy {
        target_transfer_syntax,
        tag_overrides: p.tag_overrides.into_iter().collect(),
        strip_tags: p.strip_tags.into_iter().collect(),
        strip_private_tags: p.strip_private_tags,
    }
}

fn to_pb_outbound_job(j: OutboundJobRecord) -> pb::OutboundJob {
    let transport = match j.transport {
        OutboundTransport::StowRs => "stow_rs",
        OutboundTransport::DimseCStore => "dimse_c_store",
    };
    let state = match j.state {
        OutboundJobState::Pending => "pending",
        OutboundJobState::Retrying => "retrying",
        OutboundJobState::Delivered => "delivered",
        OutboundJobState::DeadLetter => "dead_letter",
    };
    pb::OutboundJob {
        job_id: j.job_id,
        idempotency_key: j.idempotency_key.unwrap_or_default(),
        study_uid_sha256: j.study_uid_sha256,
        series_uid_sha256: j.series_uid_sha256.unwrap_or_default(),
        destination_ae: j.destination_ae,
        destination_endpoint: j.destination_endpoint,
        transport: transport.to_string(),
        state: state.to_string(),
        attempts: j.attempts,
        max_attempts: j.max_attempts,
        instance_count: j.instance_count as u64,
        payload_bytes: j.payload_bytes,
        next_attempt_at_ms: j.next_attempt_at_ms,
        created_at_ms: j.created_at_ms,
        updated_at_ms: j.updated_at_ms,
        last_error: j.last_error.unwrap_or_default(),
    }
}

fn to_pb_series_summary(s: DomainSeriesSummary) -> pb::ZeroPhiSeriesSummary {
    pb::ZeroPhiSeriesSummary {
        series_uid_sha256: s.series_uid_sha256,
        modality: s.modality,
        instance_count: s.instance_count,
        frame_count: s.frame_count,
        protocol_name: s.protocol_name,
        convolution_kernel: s.convolution_kernel,
        reconstruction_method: s.reconstruction_method,
        slice_thickness_mm: s.slice_thickness_mm,
        manufacturer: s.manufacturer,
        manufacturer_model_name: s.manufacturer_model_name,
        ctdi_vol: s.ctdi_vol,
    }
}

fn to_pb_assembled_event(s: AssembledStudySummary) -> pb::AssembledStudyEvent {
    pb::AssembledStudyEvent {
        study_uid_sha256: s.study_uid_sha256,
        series_uid_set_hash: s.series_uid_set_hash,
        manifest_claim_uri: s.manifest_claim_uri,
        ingest_mode: s.ingest_mode.as_str().to_string(),
        sop_count: s.sop_count as u64,
        series_count: s.series_count as u64,
        modalities: s.modalities,
        calling_aes: s.calling_aes,
        called_aes: s.called_aes,
        receive_count: s.receive_count,
        is_duplicate_resend: s.is_duplicate_resend,
        lance_series_ingested: s.lance_series_ingested as u64,
        lance_frames_ingested: s.lance_frames_ingested as u64,
        assembled_at_micros: s.assembled_at_micros,
        series: s.series.into_iter().map(to_pb_series_summary).collect(),
    }
}

#[tonic::async_trait]
impl GatewayService for GatewayGrpcService {
    async fn get_status(
        &self,
        request: Request<pb::GetStatusRequest>,
    ) -> Result<Response<pb::GetStatusResponse>, Status> {
        let _auth = self.authorize(request.metadata(), Role::Read).await?;
        let cfg = &self.state.config;
        let global_outbound_tls = cfg.dimse_outbound_tls.is_some();
        let peers = self
            .state
            .peers
            .list_all()
            .into_iter()
            .map(|(ae, target, is_runtime)| {
                let mut status =
                    classify_gateway_peer(&ae, &target, global_outbound_tls, is_runtime);
                status.has_egress_policy = self
                    .state
                    .peer_policies
                    .get(&ae)
                    .is_some_and(|p| !p.is_empty());
                to_pb_peer_status(status)
            })
            .collect();
        let spool = match &self.state.spooler {
            Some(spooler) => spooler.status_snapshot().await,
            None => crate::spool::SpoolStatusSnapshot::disabled(cfg.ingest_mode),
        };
        let telemetry = self.state.metrics.gateway_snapshot();
        Ok(Response::new(pb::GetStatusResponse {
            dimse_enabled: cfg.dimse_port.is_some(),
            dimse_ae_title: cfg.dimse_ae_title.clone().unwrap_or_default(),
            dimse_port: u32::from(cfg.dimse_port.unwrap_or(0)),
            dimse_strict_ae: cfg.dimse_strict_ae,
            dimse_tls_enabled: cfg.dimse_tls_enabled,
            dimse_mtls_enabled: cfg.dimse_mtls_enabled,
            dimse_outbound_tls_enabled: global_outbound_tls,
            dimse_allowed_calling_aes: self.state.calling_aes.list_all(),
            ingest_mode: cfg.ingest_mode.as_str().to_string(),
            prefetch_enabled: cfg.prefetch.enabled,
            prefetch_source_ae: cfg.prefetch.source_ae.clone().unwrap_or_default(),
            prefetch_move_destination_ae: cfg
                .prefetch
                .move_destination_ae
                .clone()
                .unwrap_or_default(),
            prefetch_max_priors: cfg.prefetch.policy.max_priors as u32,
            prefetch_lookback_days: cfg.prefetch.policy.lookback_days,
            prefetch_match_modality: cfg.prefetch.policy.match_modality,
            prefetch_match_body_part: cfg.prefetch.policy.match_body_part,
            peers,
            spool: Some(pb::SpoolStatus {
                enabled: spool.enabled,
                ingest_mode: spool.ingest_mode.as_str().to_string(),
                spool_dir: spool.spool_dir.unwrap_or_default(),
                grace_ms: spool.grace_ms,
                idle_debounce_ms: spool.idle_debounce_ms,
                max_study_wait_ms: spool.max_study_wait_ms,
                inflight_bytes: spool.inflight_bytes,
                max_inflight_bytes: spool.max_inflight_bytes as u64,
                inflight_utilization_pct: spool.inflight_utilization_pct,
                inflight_studies_count: spool.inflight_studies_count as u64,
                inflight_studies: spool
                    .inflight_studies
                    .into_iter()
                    .map(|i| pb::SpoolInflightStudy {
                        study_uid_sha256: i.study_uid_sha256,
                        sop_count: i.sop_count as u64,
                        active_associations: i.active_associations as u64,
                        age_ms: i.age_ms,
                        idle_ms: i.idle_ms,
                        released: i.released,
                        calling_aes: i.calling_aes,
                    })
                    .collect(),
                assembled_history_entries: spool.assembled_history_entries as u64,
                max_history_entries: spool.max_history_entries as u64,
                recent_assemblies: spool
                    .recent_assemblies
                    .into_iter()
                    .map(|r| pb::SpoolRecentAssembly {
                        study_uid_sha256: r.study_uid_sha256,
                        ingest_mode: r.ingest_mode.as_str().to_string(),
                        sop_count: r.sop_count as u64,
                        series_count: r.series_count as u64,
                        modalities: r.modalities,
                        calling_aes: r.calling_aes,
                        receive_count: r.receive_count,
                        is_duplicate_resend: r.is_duplicate_resend,
                        lance_series_ingested: r.lance_series_ingested as u64,
                        lance_frames_ingested: r.lance_frames_ingested as u64,
                        assembled_at_micros: r.assembled_at_micros,
                    })
                    .collect(),
            }),
            telemetry: Some(pb::GatewayTelemetry {
                dimse_associations_active: telemetry.dimse_associations_active,
                dimse_associations_accepted: telemetry.dimse_associations_accepted,
                dimse_associations_rejected: telemetry.dimse_associations_rejected,
                study_routes_total: telemetry.study_routes_total,
                stow_pushes_total: telemetry.stow_pushes_total,
                prefetch_runs_total: telemetry.prefetch_runs_total,
                prefetch_priors_moved_total: telemetry.prefetch_priors_moved_total,
                outbound_retry_queue_depth: telemetry.outbound_retry_queue_depth,
            }),
        }))
    }

    async fn upsert_peer(
        &self,
        request: Request<pb::UpsertPeerRequest>,
    ) -> Result<Response<pb::UpsertPeerResponse>, Status> {
        let auth = self.authorize(request.metadata(), Role::Admin).await?;
        let req = request.into_inner();
        if is_stow_destination_uri(&req.endpoint) {
            validate_outbound_http_target(
                &req.endpoint,
                self.state.config.block_private_outbound,
            )
            .map_err(Status::invalid_argument)?;
        }
        let (clean_ae, stored_spec) = self
            .state
            .peers
            .upsert_runtime(&req.ae_title, &req.endpoint)
            .map_err(status_from_peer_error)?;
        let mut status = classify_gateway_peer(
            &clean_ae,
            &stored_spec,
            self.state.config.dimse_outbound_tls.is_some(),
            true,
        );
        status.has_egress_policy = self
            .state
            .peer_policies
            .get(&clean_ae)
            .is_some_and(|p| !p.is_empty());
        self.state.events.publish(
            "gateway.peers_updated",
            serde_json::json!({ "action": "registered", "ae_title": clean_ae }),
        );
        self.state.audit.record(
            "gateway_peer_registered",
            "ok",
            auth.as_ref(),
            serde_json::json!({
                "ae_title": clean_ae,
                "protocol": status.protocol,
                "endpoint": status.endpoint,
                "tls_enabled": status.tls_enabled,
            }),
        );
        Ok(Response::new(pb::UpsertPeerResponse {
            peer: Some(to_pb_peer_status(status)),
        }))
    }

    async fn delete_peer(
        &self,
        request: Request<pb::DeletePeerRequest>,
    ) -> Result<Response<pb::DeletePeerResponse>, Status> {
        let auth = self.authorize(request.metadata(), Role::Admin).await?;
        let req = request.into_inner();
        let clean_ae = self
            .state
            .peers
            .remove_runtime(&req.ae_title)
            .map_err(status_from_peer_error)?;
        self.state.events.publish(
            "gateway.peers_updated",
            serde_json::json!({ "action": "removed", "ae_title": clean_ae }),
        );
        self.state.audit.record(
            "gateway_peer_removed",
            "ok",
            auth.as_ref(),
            serde_json::json!({ "ae_title": clean_ae }),
        );
        Ok(Response::new(pb::DeletePeerResponse {
            deleted: true,
            ae_title: clean_ae,
        }))
    }

    async fn test_peer(
        &self,
        request: Request<pb::TestPeerRequest>,
    ) -> Result<Response<pb::TestPeerResponse>, Status> {
        let auth = self.authorize(request.metadata(), Role::Admin).await?;
        let req = request.into_inner();
        let resp = run_gateway_peer_test(&self.state, &req.ae_title, auth.as_ref())
            .await
            .map_err(status_from_api_error)?;
        Ok(Response::new(pb::TestPeerResponse {
            ae_title: resp.ae_title,
            protocol: resp.protocol,
            endpoint: resp.endpoint,
            tls_enabled: resp.tls_enabled,
            ok: resp.ok,
            latency_ms: resp.latency_ms,
            dimse_status: resp.dimse_status.map(u32::from),
            http_status: resp.http_status.map(u32::from),
            detail: resp.detail,
        }))
    }

    async fn replace_calling_aes(
        &self,
        request: Request<pb::ReplaceCallingAesRequest>,
    ) -> Result<Response<pb::ReplaceCallingAesResponse>, Status> {
        let auth = self.authorize(request.metadata(), Role::Admin).await?;
        let req = request.into_inner();
        let allowed_calling_aes = self
            .state
            .calling_aes
            .replace_runtime(&req.calling_aes)
            .map_err(status_from_peer_error)?;
        let static_calling_aes = self.state.calling_aes.list_static();
        let runtime_calling_aes = self.state.calling_aes.list_runtime();
        let enforced = self.state.calling_aes.is_enforced();
        self.state.events.publish(
            "gateway.calling_aes_updated",
            serde_json::json!({
                "static_count": static_calling_aes.len(),
                "runtime_count": runtime_calling_aes.len(),
                "enforced": enforced,
            }),
        );
        self.state.audit.record(
            "gateway_calling_aes_updated",
            "ok",
            auth.as_ref(),
            serde_json::json!({
                "static_count": static_calling_aes.len(),
                "runtime_count": runtime_calling_aes.len(),
                "enforced": enforced,
            }),
        );
        Ok(Response::new(pb::ReplaceCallingAesResponse {
            static_calling_aes,
            runtime_calling_aes,
            allowed_calling_aes,
            enforced,
        }))
    }

    async fn get_peer_policy(
        &self,
        request: Request<pb::GetPeerPolicyRequest>,
    ) -> Result<Response<pb::GetPeerPolicyResponse>, Status> {
        let _auth = self.authorize(request.metadata(), Role::Read).await?;
        let clean_ae = request.into_inner().ae_title.trim().to_string();
        let policy_opt = self.state.peer_policies.get(&clean_ae);
        Ok(Response::new(pb::GetPeerPolicyResponse {
            ae_title: clean_ae,
            configured: policy_opt.is_some(),
            policy: Some(to_pb_policy(policy_opt.unwrap_or_default())),
        }))
    }

    async fn upsert_peer_policy(
        &self,
        request: Request<pb::UpsertPeerPolicyRequest>,
    ) -> Result<Response<pb::UpsertPeerPolicyResponse>, Status> {
        let auth = self.authorize(request.metadata(), Role::Admin).await?;
        let req = request.into_inner();
        let policy = from_pb_policy(req.policy.unwrap_or_default());
        let (clean_ae, saved) = self
            .state
            .peer_policies
            .upsert(&req.ae_title, policy)
            .map_err(status_from_peer_error)?;
        self.state.events.publish(
            "gateway.peer_policy_updated",
            serde_json::json!({ "action": "updated", "ae_title": clean_ae }),
        );
        self.state.audit.record(
            "gateway_peer_policy_updated",
            "ok",
            auth.as_ref(),
            serde_json::json!({
                "ae_title": clean_ae,
                "target_transfer_syntax": saved.target_transfer_syntax,
                "tag_override_count": saved.tag_overrides.len(),
                "strip_tag_count": saved.strip_tags.len(),
                "strip_private_tags": saved.strip_private_tags,
            }),
        );
        Ok(Response::new(pb::UpsertPeerPolicyResponse {
            ae_title: clean_ae,
            configured: true,
            policy: Some(to_pb_policy(saved)),
        }))
    }

    async fn delete_peer_policy(
        &self,
        request: Request<pb::DeletePeerPolicyRequest>,
    ) -> Result<Response<pb::DeletePeerPolicyResponse>, Status> {
        let auth = self.authorize(request.metadata(), Role::Admin).await?;
        let clean_ae = self
            .state
            .peer_policies
            .remove(&request.into_inner().ae_title)
            .map_err(status_from_peer_error)?;
        self.state.events.publish(
            "gateway.peer_policy_updated",
            serde_json::json!({ "action": "deleted", "ae_title": clean_ae }),
        );
        self.state.audit.record(
            "gateway_peer_policy_deleted",
            "ok",
            auth.as_ref(),
            serde_json::json!({ "ae_title": clean_ae }),
        );
        Ok(Response::new(pb::DeletePeerPolicyResponse {
            deleted: true,
            ae_title: clean_ae,
        }))
    }

    async fn enqueue_outbound(
        &self,
        request: Request<pb::EnqueueOutboundRequest>,
    ) -> Result<Response<pb::EnqueueOutboundResponse>, Status> {
        let auth = self.authorize(request.metadata(), Role::Annotate).await?;
        let req = request.into_inner();
        let series_uid = {
            let s = req.series_uid.trim();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        };
        let dest_url = {
            let s = req.destination_url.trim();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        };
        let bearer_token = {
            let s = req.bearer_token.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        };
        let idempotency_key = {
            let s = req.idempotency_key.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        };
        let (deduplicated, job) = enqueue_outbound_core(
            &self.state,
            &req.study_uid,
            series_uid,
            &req.destination_ae,
            dest_url,
            bearer_token,
            idempotency_key,
            auth.as_ref(),
        )
        .await
        .map_err(status_from_api_error)?;
        Ok(Response::new(pb::EnqueueOutboundResponse {
            deduplicated,
            job: Some(to_pb_outbound_job(job)),
        }))
    }

    async fn get_outbound_status(
        &self,
        request: Request<pb::GetOutboundStatusRequest>,
    ) -> Result<Response<pb::GetOutboundStatusResponse>, Status> {
        let _auth = self.authorize(request.metadata(), Role::Read).await?;
        let status = match self.state.outbound_queue.as_ref() {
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
        Ok(Response::new(pb::GetOutboundStatusResponse {
            enabled: status.enabled,
            queue_dir: status.queue_dir,
            pending: status.pending as u64,
            retrying: status.retrying as u64,
            delivered: status.delivered as u64,
            dead_letter: status.dead_letter as u64,
            recent_jobs: status
                .recent_jobs
                .into_iter()
                .map(to_pb_outbound_job)
                .collect(),
        }))
    }

    async fn retry_outbound_job(
        &self,
        request: Request<pb::RetryOutboundJobRequest>,
    ) -> Result<Response<pb::RetryOutboundJobResponse>, Status> {
        let auth = self.authorize(request.metadata(), Role::Admin).await?;
        let Some(queue) = self.state.outbound_queue.as_ref() else {
            return Err(Status::invalid_argument(
                "outbound writeback queue is not configured on this server",
            ));
        };
        let job_id = request.into_inner().job_id;
        let job = queue
            .retry_job(&job_id)
            .await
            .map_err(|e| status_from_api_error(e.into()))?;
        self.state.audit.record(
            "gateway_outbound_retried",
            "ok",
            auth.as_ref(),
            serde_json::json!({
                "job_id": job.job_id,
                "study_uid_sha256": job.study_uid_sha256,
                "destination_ae": job.destination_ae,
            }),
        );
        Ok(Response::new(pb::RetryOutboundJobResponse {
            job: Some(to_pb_outbound_job(job)),
        }))
    }

    async fn trigger_prefetch(
        &self,
        request: Request<pb::TriggerPrefetchRequest>,
    ) -> Result<Response<pb::TriggerPrefetchResponse>, Status> {
        let auth = self.authorize(request.metadata(), Role::Annotate).await?;
        let req = request.into_inner();
        let study_uid = req.study_uid.trim();
        if study_uid.is_empty() {
            return Err(Status::invalid_argument("study_uid must not be empty"));
        }
        let params = PrefetchStudyParams {
            source_ae: (!req.source_ae.trim().is_empty()).then_some(req.source_ae),
            move_destination_ae: (!req.move_destination_ae.trim().is_empty())
                .then_some(req.move_destination_ae),
            max_priors: req.max_priors.map(|v| v as usize),
            lookback_days: req.lookback_days,
            match_modality: req.match_modality,
            match_body_part: req.match_body_part,
            dry_run: Some(req.dry_run),
        };
        let report =
            run_prefetch_for_study_params(&self.state, study_uid, &params, auth.as_ref())
                .await
                .map_err(status_from_api_error)?;
        let moved_ok = report.moved_priors.iter().filter(|m| m.succeeded).count() as u64;
        let failed = report.moved_priors.iter().filter(|m| !m.succeeded).count() as u64;
        Ok(Response::new(pb::TriggerPrefetchResponse {
            source_ae: report.source_ae,
            move_destination_ae: report.move_destination_ae,
            study_uid_sha256: crate::spool::sha256_hex(&report.current_study_uid),
            candidates_found: report.candidates_found as u64,
            moved_priors: moved_ok,
            already_local: report.already_local_uids.len() as u64,
            failed,
            dry_run: report.dry_run,
            selected_priors: report.selected_prior_uids.len() as u64,
            total_completed_subops: report.total_completed_subops as u64,
            total_failed_subops: report.total_failed_subops as u64,
        }))
    }

    async fn query_mwl(
        &self,
        request: Request<pb::QueryMwlRequest>,
    ) -> Result<Response<pb::QueryMwlResponse>, Status> {
        let auth = self.authorize(request.metadata(), Role::Read).await?;
        let req = request.into_inner();
        let source_ae = req.source_ae.trim().to_string();
        if source_ae.is_empty() {
            return Err(Status::invalid_argument("source_ae must not be empty"));
        }
        let Some(dest_spec) = self.state.peers.get(&source_ae) else {
            return Err(Status::invalid_argument(format!(
                "unknown or unconfigured MWL source AE: {source_ae}"
            )));
        };
        if is_stow_destination_uri(&dest_spec) {
            return Err(Status::invalid_argument(format!(
                "peer {source_ae} uses STOW-RS and does not support DIMSE MWL C-FIND"
            )));
        }
        let domain_req = MwlQueryRequest {
            source_ae: source_ae.clone(),
            scheduled_station_ae: (!req.scheduled_station_ae.trim().is_empty())
                .then_some(req.scheduled_station_ae),
            modality: (!req.modality.trim().is_empty()).then_some(req.modality),
            scheduled_date: (!req.scheduled_date.trim().is_empty()).then_some(req.scheduled_date),
            accession_number: (!req.accession_number.trim().is_empty())
                .then_some(req.accession_number),
            patient_id: (!req.patient_id.trim().is_empty()).then_some(req.patient_id),
            study_instance_uid: (!req.study_instance_uid.trim().is_empty())
                .then_some(req.study_instance_uid),
            limit: req.limit.map(|v| v as usize),
        };
        build_mwl_cfind_dataset(&domain_req).map_err(Status::invalid_argument)?;

        let local_ae = self
            .state
            .config
            .dimse_ae_title
            .as_deref()
            .unwrap_or("TOMO");
        match query_mwl_peer(
            &dest_spec,
            local_ae,
            &domain_req,
            self.state.config.dimse_outbound_tls.as_ref(),
        )
        .await
        {
            Ok(resp) => {
                self.state.metrics.record_mwl_query("success");
                self.state.audit.record(
                    "gateway_mwl_query",
                    "ok",
                    auth.as_ref(),
                    serde_json::json!({
                        "source_ae": resp.source_ae,
                        "modality": domain_req.modality,
                        "scheduled_date": domain_req.scheduled_date,
                        "count": resp.count,
                    }),
                );
                Ok(Response::new(pb::QueryMwlResponse {
                    source_ae: resp.source_ae,
                    count: resp.count as u64,
                    items: resp
                        .items
                        .into_iter()
                        .map(|i| pb::MwlWorklistItem {
                            patient_id: i.patient_id.unwrap_or_default(),
                            patient_name: i.patient_name.unwrap_or_default(),
                            patient_birth_date: i.patient_birth_date.unwrap_or_default(),
                            patient_sex: i.patient_sex.unwrap_or_default(),
                            accession_number: i.accession_number.unwrap_or_default(),
                            study_instance_uid: i.study_instance_uid.unwrap_or_default(),
                            study_uid_sha256: i.study_uid_sha256.unwrap_or_default(),
                            requested_procedure_id: i.requested_procedure_id.unwrap_or_default(),
                            requested_procedure_description: i
                                .requested_procedure_description
                                .unwrap_or_default(),
                            referring_physician_name: i
                                .referring_physician_name
                                .unwrap_or_default(),
                            scheduled_station_ae: i.scheduled_station_ae.unwrap_or_default(),
                            scheduled_start_date: i.scheduled_start_date.unwrap_or_default(),
                            scheduled_start_time: i.scheduled_start_time.unwrap_or_default(),
                            modality: i.modality.unwrap_or_default(),
                            scheduled_procedure_step_id: i
                                .scheduled_procedure_step_id
                                .unwrap_or_default(),
                            scheduled_procedure_step_description: i
                                .scheduled_procedure_step_description
                                .unwrap_or_default(),
                        })
                        .collect(),
                }))
            }
            Err(err) => {
                self.state.metrics.record_mwl_query("failure");
                self.state.audit.record(
                    "gateway_mwl_query",
                    "failure",
                    auth.as_ref(),
                    serde_json::json!({
                        "source_ae": source_ae,
                        "modality": domain_req.modality,
                        "scheduled_date": domain_req.scheduled_date,
                        "error": err,
                    }),
                );
                Err(Status::unavailable(err))
            }
        }
    }

    async fn flush_spool(
        &self,
        request: Request<pb::FlushSpoolRequest>,
    ) -> Result<Response<pb::FlushSpoolResponse>, Status> {
        let auth = self.authorize(request.metadata(), Role::Admin).await?;
        let Some(spooler) = &self.state.spooler else {
            return Err(Status::invalid_argument(
                "study spooler is not enabled (start with --spool-dir)",
            ));
        };
        let target = request.into_inner().study_uid;
        let trimmed = target.trim();
        let flushed = if trimmed.is_empty() {
            spooler
                .flush_all()
                .await
                .map_err(|e| Status::internal(format!("spool flush failed: {e}")))?
        } else {
            match spooler
                .flush_by_study_hash(trimmed)
                .await
                .map_err(|e| Status::internal(format!("spool flush failed: {e}")))?
            {
                Some(summary) => vec![summary],
                None => {
                    return Err(Status::not_found(format!(
                        "inflight study hash not found: {trimmed}"
                    )));
                }
            }
        };
        self.state.metrics.record_spool_manual_flush();
        let assembled: Vec<pb::AssembledStudyEvent> =
            flushed.into_iter().map(to_pb_assembled_event).collect();
        self.state.audit.record(
            "spool_flushed",
            "ok",
            auth.as_ref(),
            serde_json::json!({ "flushed_studies": assembled.len() }),
        );
        Ok(Response::new(pb::FlushSpoolResponse {
            flushed_count: assembled.len() as u64,
            assembled,
        }))
    }

    type WatchAssembledStudiesStream =
        Pin<Box<dyn Stream<Item = Result<pb::AssembledStudyEvent, Status>> + Send>>;

    async fn watch_assembled_studies(
        &self,
        request: Request<pb::WatchAssembledStudiesRequest>,
    ) -> Result<Response<Self::WatchAssembledStudiesStream>, Status> {
        let _auth = self.authorize(request.metadata(), Role::Read).await?;
        let since_micros = request.into_inner().since_assembled_at_micros;
        let Some(spooler) = &self.state.spooler else {
            return Err(Status::failed_precondition(
                "study spooler is not enabled (start with --spool-dir)",
            ));
        };
        // Subscribe BEFORE reading the backlog snapshot so no event emitted in between is lost.
        let rx = spooler.subscribe_assembled();
        let backlog = match since_micros {
            Some(cursor) => spooler.assembled_summaries_since(cursor).await,
            None => Vec::new(),
        };

        let (tx, stream_rx) = mpsc::channel::<Result<pb::AssembledStudyEvent, Status>>(64);
        tokio::spawn(async move {
            let mut seen: HashSet<(String, i64, u64)> = HashSet::new();
            for summary in backlog {
                let key = (
                    summary.study_uid_sha256.clone(),
                    summary.assembled_at_micros,
                    summary.receive_count,
                );
                seen.insert(key);
                if tx.send(Ok(to_pb_assembled_event(summary))).await.is_err() {
                    return;
                }
            }
            let mut live = BroadcastStream::new(rx);
            while let Some(item) = live.next().await {
                match item {
                    Ok(summary) => {
                        let key = (
                            summary.study_uid_sha256.clone(),
                            summary.assembled_at_micros,
                            summary.receive_count,
                        );
                        if !seen.insert(key) {
                            continue;
                        }
                        if seen.len() > 1024 {
                            seen.clear();
                        }
                        if tx.send(Ok(to_pb_assembled_event(summary))).await.is_err() {
                            return;
                        }
                    }
                    Err(BroadcastStreamRecvError::Lagged(n)) => {
                        tracing::warn!(
                            skipped = n,
                            "gRPC WatchAssembledStudies subscriber lagged"
                        );
                    }
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(stream_rx))))
    }
}

#[derive(Clone)]
struct GatewayHealthService {
    state: AppState,
    shutdown_rx: watch::Receiver<bool>,
}

impl GatewayHealthService {
    async fn current_serving_status(&self) -> ServingStatus {
        let store_ok = self.state.store.get_stats().await.is_ok();
        let spool_ok = match &self.state.spooler {
            Some(sp) => !sp.is_backpressure_saturated().await,
            None => true,
        };
        if store_ok && spool_ok {
            ServingStatus::Serving
        } else {
            ServingStatus::NotServing
        }
    }
}

#[tonic::async_trait]
impl Health for GatewayHealthService {
    async fn check(
        &self,
        request: Request<health_pb::HealthCheckRequest>,
    ) -> Result<Response<health_pb::HealthCheckResponse>, Status> {
        let service = request.into_inner().service;
        if !service.is_empty() && service != "opentomo.gateway.v1.GatewayService" {
            return Err(Status::not_found(format!("unknown gRPC service: {service}")));
        }
        let status = self.current_serving_status().await;
        Ok(Response::new(health_pb::HealthCheckResponse {
            status: status as i32,
        }))
    }

    type WatchStream =
        Pin<Box<dyn Stream<Item = Result<health_pb::HealthCheckResponse, Status>> + Send>>;

    async fn watch(
        &self,
        request: Request<health_pb::HealthCheckRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let service = request.into_inner().service;
        let known = service.is_empty() || service == "opentomo.gateway.v1.GatewayService";
        let initial = if known {
            self.current_serving_status().await
        } else {
            ServingStatus::ServiceUnknown
        };
        let mut shutdown_rx = self.shutdown_rx.clone();
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            if tx
                .send(Ok(health_pb::HealthCheckResponse {
                    status: initial as i32,
                }))
                .await
                .is_err()
            {
                return;
            }
            let _ = shutdown_rx.wait_for(|v| *v).await;
            let _ = tx
                .send(Ok(health_pb::HealthCheckResponse {
                    status: ServingStatus::NotServing as i32,
                }))
                .await;
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

struct TlsGrpcStream {
    inner: tokio_rustls::server::TlsStream<TcpStream>,
    remote_addr: Option<SocketAddr>,
}

impl Connected for TlsGrpcStream {
    type ConnectInfo = Option<SocketAddr>;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.remote_addr
    }
}

impl AsyncRead for TlsGrpcStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for TlsGrpcStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Serves `opentomo.gateway.v1.GatewayService` and `grpc.health.v1.Health` over plaintext HTTP/2
/// until `shutdown_rx` signals `true`.
pub async fn serve_gateway_grpc(
    addr: SocketAddr,
    state: AppState,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    serve_gateway_grpc_with_tls(addr, state, None, shutdown_rx).await
}

/// Serves `opentomo.gateway.v1.GatewayService` and `grpc.health.v1.Health` with optional
/// TLS/mTLS (ALPN `h2`) until `shutdown_rx` signals `true`.
pub async fn serve_gateway_grpc_with_tls(
    addr: SocketAddr,
    state: AppState,
    tls: Option<DimseTlsConfig>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let svc = GatewayGrpcService::new(state.clone());
    let health_svc = GatewayHealthService {
        state,
        shutdown_rx: shutdown_rx.clone(),
    };
    let builder = Server::builder()
        .add_service(GatewayServiceServer::new(svc))
        .add_service(HealthServer::new(health_svc));

    if let Some(tls_cfg) = tls {
        let reloader = Arc::new(
            ReloadableTlsAcceptor::new(tls_cfg, vec![b"h2".to_vec()])
                .map_err(|e| format!("failed configuring gRPC TLS acceptor: {e}"))?,
        );
        let listener = TcpListener::bind(addr).await?;
        let (conn_tx, conn_rx) = mpsc::channel::<Result<TlsGrpcStream, io::Error>>(128);
        let mut accept_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = accept_shutdown.changed() => {
                        if changed.is_err() || *accept_shutdown.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((tcp, remote)) => {
                                let acceptor_c = reloader.current();
                                let tx_c = conn_tx.clone();
                                tokio::spawn(async move {
                                    let handshake = tokio::time::timeout(
                                        Duration::from_secs(10),
                                        acceptor_c.accept(tcp),
                                    )
                                    .await;
                                    match handshake {
                                        Ok(Ok(tls_stream)) => {
                                            let _ = tx_c
                                                .send(Ok(TlsGrpcStream {
                                                    inner: tls_stream,
                                                    remote_addr: Some(remote),
                                                }))
                                                .await;
                                        }
                                        Ok(Err(err)) => {
                                            tracing::debug!(
                                                peer = %remote,
                                                %err,
                                                "gRPC TLS handshake rejected"
                                            );
                                        }
                                        Err(_) => {
                                            tracing::debug!(
                                                peer = %remote,
                                                "gRPC TLS handshake timed out"
                                            );
                                        }
                                    }
                                });
                            }
                            Err(err) => {
                                tracing::warn!(%err, "gRPC TCP accept error");
                            }
                        }
                    }
                }
            }
        });
        builder
            .serve_with_incoming_shutdown(ReceiverStream::new(conn_rx), async move {
                let _ = shutdown_rx.wait_for(|v| *v).await;
                tracing::info!(
                    "gRPC TLS gateway server shutdown requested; draining active connections"
                );
            })
            .await?;
    } else {
        builder
            .serve_with_shutdown(addr, async move {
                let _ = shutdown_rx.wait_for(|v| *v).await;
                tracing::info!(
                    "gRPC gateway server shutdown requested; draining active connections"
                );
            })
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_dictionary_std::tags;
    use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
    use pb::gateway_service_client::GatewayServiceClient;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::Code;

    use crate::api::{build_app_state_with_gateway_services, ServerConfig};
    use crate::audit::AuditSink;
    use crate::jobs::JobManager;
    use crate::metrics::AppMetrics;
    use crate::spool::{IngestMode, SopEnvelope, SpoolConfig, SpoolPayload, StudySpooler};
    use crate::store::DicomLanceStore;
    use crate::webhooks::WebhookDispatcher;

    fn make_part10(study_uid: &str, series_uid: &str, sop_uid: &str) -> Vec<u8> {
        let mut obj = InMemDicomObject::new_empty();
        obj.put_element(DataElement::new(
            tags::SOP_CLASS_UID,
            VR::UI,
            PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.2"),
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
            PrimitiveValue::from("CT"),
        ));
        obj.put_element(DataElement::new(
            tags::ROWS,
            VR::US,
            PrimitiveValue::from(2u16),
        ));
        obj.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(2u16),
        ));
        obj.put_element(DataElement::new(
            tags::SAMPLES_PER_PIXEL,
            VR::US,
            PrimitiveValue::from(1u16),
        ));
        obj.put_element(DataElement::new(
            tags::BITS_ALLOCATED,
            VR::US,
            PrimitiveValue::from(8u16),
        ));
        obj.put_element(DataElement::new(
            tags::BITS_STORED,
            VR::US,
            PrimitiveValue::from(8u16),
        ));
        obj.put_element(DataElement::new(
            tags::HIGH_BIT,
            VR::US,
            PrimitiveValue::from(7u16),
        ));
        obj.put_element(DataElement::new(
            tags::PIXEL_REPRESENTATION,
            VR::US,
            PrimitiveValue::from(0u16),
        ));
        obj.put_element(DataElement::new(
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            PrimitiveValue::from("MONOCHROME2"),
        ));
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OB,
            PrimitiveValue::U8(vec![0u8, 10, 20, 30].into()),
        ));
        let file_obj = obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax("1.2.840.10008.1.2.1")
                    .media_storage_sop_class_uid("1.2.840.10008.5.1.4.1.1.2")
                    .media_storage_sop_instance_uid(sop_uid)
                    .implementation_class_uid(crate::dimse::IMPL_CLASS_UID)
                    .implementation_version_name(crate::dimse::IMPL_VERSION_NAME),
            )
            .unwrap();
        let mut out = Vec::new();
        file_obj.write_all(&mut out).unwrap();
        out
    }

    fn auth_req<T>(msg: T, token: &str) -> Request<T> {
        let mut req = Request::new(msg);
        req.metadata_mut().insert(
            "authorization",
            format!("Bearer {token}").parse().unwrap(),
        );
        req
    }

    #[tokio::test]
    async fn grpc_gateway_service_round_trip_stream_and_rbac() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(DicomLanceStore::new(dir.path().join("data")));
        let metrics = Arc::new(AppMetrics::new());
        let jobs = Arc::new(JobManager::new());
        let audit = Arc::new(AuditSink::noop());
        let webhooks = Arc::new(WebhookDispatcher::new(Vec::new(), Arc::clone(&metrics)));
        let spooler = StudySpooler::open(
            SpoolConfig {
                spool_dir: dir.path().join("spool"),
                staging_uri: Some("storage://example-bucket/staging".to_string()),
                staging_storage_options: Default::default(),
                ingest_mode: IngestMode::Staging,
                grace_ms: 5_000,
                idle_debounce_ms: 10_000,
                max_study_wait_ms: 60_000,
                scan_interval_ms: 50,
                deid: None,
                max_history_entries: 16,
                max_inflight_bytes: 16 * 1024 * 1024,
            },
            None,
            None,
            Some(Arc::clone(&metrics)),
        )
        .unwrap();

        let cfg = ServerConfig {
            ingest_mode: IngestMode::Staging,
            dimse_ae_title: Some("TOMO_GW".to_string()),
            read_tokens: vec!["read-tok".to_string()],
            annotate_tokens: vec!["ann-tok".to_string()],
            admin_tokens: vec!["admin-tok".to_string()],
            ..ServerConfig::default()
        };

        let state = build_app_state_with_gateway_services(
            store,
            cfg,
            metrics,
            jobs,
            audit,
            webhooks,
            Some(Arc::clone(&spooler)),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = watch::channel(false);
        let incoming = TcpListenerStream::new(listener);
        let svc = GatewayGrpcService::new(state);
        let server = tokio::spawn(async move {
            Server::builder()
                .add_service(GatewayServiceServer::new(svc))
                .serve_with_incoming_shutdown(incoming, async move {
                    let _ = rx.wait_for(|v| *v).await;
                })
                .await
                .unwrap();
        });

        let mut client = GatewayServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap();

        // RBAC: missing token -> Unauthenticated; read token cannot mutate peers.
        let err = client
            .get_status(Request::new(pb::GetStatusRequest {}))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::Unauthenticated);

        let err = client
            .upsert_peer(auth_req(
                pb::UpsertPeerRequest {
                    ae_title: "PARTNER".to_string(),
                    endpoint: "127.0.0.1:104".to_string(),
                },
                "read-tok",
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);

        // Admin peer CRUD, calling-AE hot reload, and policy CRUD.
        let up = client
            .upsert_peer(auth_req(
                pb::UpsertPeerRequest {
                    ae_title: "PARTNER".to_string(),
                    endpoint: "127.0.0.1:104".to_string(),
                },
                "admin-tok",
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(up.peer.unwrap().ae_title, "PARTNER");

        let aes = client
            .replace_calling_aes(auth_req(
                pb::ReplaceCallingAesRequest {
                    calling_aes: vec!["CT_01".to_string()],
                },
                "admin-tok",
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(aes.allowed_calling_aes, vec!["CT_01"]);
        assert!(aes.enforced);

        client
            .upsert_peer_policy(auth_req(
                pb::UpsertPeerPolicyRequest {
                    ae_title: "PARTNER".to_string(),
                    policy: Some(pb::PeerEgressPolicy {
                        target_transfer_syntax: "1.2.840.10008.1.2".to_string(),
                        tag_overrides: [("00080080".to_string(), "TEST HOSP".to_string())]
                            .into_iter()
                            .collect(),
                        strip_tags: vec!["00081010".to_string()],
                        strip_private_tags: true,
                    }),
                },
                "admin-tok",
            ))
            .await
            .unwrap();

        // Read token can inspect peer policy (aligned with HTTP RBAC).
        let pol = client
            .get_peer_policy(auth_req(
                pb::GetPeerPolicyRequest {
                    ae_title: "PARTNER".to_string(),
                },
                "read-tok",
            ))
            .await
            .unwrap()
            .into_inner();
        assert!(pol.configured);
        assert_eq!(pol.policy.unwrap().target_transfer_syntax, "1.2.840.10008.1.2");

        // Status reflects peer + calling AE + enabled spool.
        let st = client
            .get_status(auth_req(pb::GetStatusRequest {}, "read-tok"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(st.ingest_mode, "staging");
        assert_eq!(st.peers.len(), 1);
        assert!(st.peers[0].has_egress_policy);
        assert_eq!(st.dimse_allowed_calling_aes, vec!["CT_01"]);
        assert!(st.spool.unwrap().enabled);

        // WatchAssembledStudies streams zero-PHI event on FlushSpool.
        let mut stream = client
            .watch_assembled_studies(auth_req(
                pb::WatchAssembledStudiesRequest {
                    since_assembled_at_micros: None,
                },
                "read-tok",
            ))
            .await
            .unwrap()
            .into_inner();

        let study_uid = "1.2.3.700";
        let series_uid = "1.2.3.700.1";
        let study_hash = crate::spool::sha256_hex(study_uid);
        spooler
            .accept_sop(SopEnvelope {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.700.1.1".to_string(),
                transfer_syntax_uid: "1.2.840.10008.1.2.1".to_string(),
                study_instance_uid: None,
                series_instance_uid: None,
                calling_ae: Some("CT_01".to_string()),
                called_ae: Some("TOMO_GW".to_string()),
                association_id: Some(1),
                payload: SpoolPayload::Part10Bytes(
                    make_part10(study_uid, series_uid, "1.2.3.700.1.1").into(),
                ),
            })
            .await
            .unwrap();

        let flushed = client
            .flush_spool(auth_req(pb::FlushSpoolRequest::default(), "admin-tok"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(flushed.flushed_count, 1);

        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), stream.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(ev.study_uid_sha256, study_hash);
        assert!(ev.manifest_claim_uri.starts_with("storage://example-bucket/staging/"));
        assert_eq!(ev.series.len(), 1);
        assert_eq!(
            ev.series[0].series_uid_sha256,
            crate::spool::sha256_hex(series_uid)
        );

        // Enqueue outbound with Annotate role + idempotent status check.
        let enq = client
            .enqueue_outbound(auth_req(
                pb::EnqueueOutboundRequest {
                    study_uid: study_hash.clone(),
                    destination_ae: "PARTNER".to_string(),
                    idempotency_key: "grpc-idem-1".to_string(),
                    ..Default::default()
                },
                "ann-tok",
            ))
            .await
            .unwrap()
            .into_inner();
        assert!(!enq.deduplicated);
        assert_eq!(enq.job.unwrap().study_uid_sha256, study_hash);

        let out_st = client
            .get_outbound_status(auth_req(pb::GetOutboundStatusRequest {}, "read-tok"))
            .await
            .unwrap()
            .into_inner();
        assert!(out_st.enabled);
        assert!(out_st.recent_jobs.iter().any(|j| j.idempotency_key == "grpc-idem-1"));

        // Cleanup policy and peer.
        client
            .delete_peer_policy(auth_req(
                pb::DeletePeerPolicyRequest {
                    ae_title: "PARTNER".to_string(),
                },
                "admin-tok",
            ))
            .await
            .unwrap();
        client
            .delete_peer(auth_req(
                pb::DeletePeerRequest {
                    ae_title: "PARTNER".to_string(),
                },
                "admin-tok",
            ))
            .await
            .unwrap();

        drop(stream);
        drop(client);
        let _ = tx.send(true);
        let _ = server.await;
        spooler.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn grpc_health_check_and_resumable_watch_replay() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(DicomLanceStore::new(dir.path()));
        let metrics = Arc::new(AppMetrics::new());
        let jobs = Arc::new(JobManager::new());
        let audit = Arc::new(AuditSink::noop());
        let webhooks = Arc::new(WebhookDispatcher::noop());
        let spooler = StudySpooler::open(
            SpoolConfig {
                spool_dir: dir.path().join("spool"),
                ingest_mode: IngestMode::Staging,
                grace_ms: 60_000,
                idle_debounce_ms: 60_000,
                max_study_wait_ms: 60_000,
                scan_interval_ms: 50,
                ..SpoolConfig::default()
            },
            None,
            None,
            Some(Arc::clone(&metrics)),
        )
        .unwrap();

        let state = build_app_state_with_gateway_services(
            store,
            ServerConfig::default(),
            metrics,
            jobs,
            audit,
            webhooks,
            Some(Arc::clone(&spooler)),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let (tx, rx) = watch::channel(false);
        let server = tokio::spawn(async move {
            let _ = serve_gateway_grpc(addr, state, rx).await;
        });

        let endpoint = format!("http://{addr}");
        let mut health_client = None;
        for _ in 0..40 {
            if let Ok(c) =
                health_pb::health_client::HealthClient::connect(endpoint.clone()).await
            {
                health_client = Some(c);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut health_client = health_client.expect("connect to health service");

        let overall = health_client
            .check(health_pb::HealthCheckRequest {
                service: String::new(),
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(overall.status, ServingStatus::Serving as i32);

        let gw_health = health_client
            .check(health_pb::HealthCheckRequest {
                service: "opentomo.gateway.v1.GatewayService".to_string(),
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(gw_health.status, ServingStatus::Serving as i32);

        let unknown = health_client
            .check(health_pb::HealthCheckRequest {
                service: "unknown.Service".to_string(),
            })
            .await
            .unwrap_err();
        assert_eq!(unknown.code(), Code::NotFound);

        // Emit study 1 and study 2 BEFORE subscribing to WatchAssembledStudies.
        let s1 = "1.2.3.801";
        let s2 = "1.2.3.802";
        let s3 = "1.2.3.803";
        for (study, idx) in [(s1, 1), (s2, 2)] {
            spooler
                .accept_sop(SopEnvelope {
                    sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                    sop_instance_uid: format!("{study}.1.{idx}"),
                    transfer_syntax_uid: "1.2.840.10008.1.2.1".to_string(),
                    study_instance_uid: None,
                    series_instance_uid: None,
                    calling_ae: Some("CT_01".to_string()),
                    called_ae: Some("TOMO".to_string()),
                    association_id: Some(idx as u64),
                    payload: SpoolPayload::Part10Bytes(
                        make_part10(study, &format!("{study}.1"), &format!("{study}.1.{idx}"))
                            .into(),
                    ),
                })
                .await
                .unwrap();
        }
        let flushed = spooler.flush_all().await.unwrap();
        assert_eq!(flushed.len(), 2);
        let first_ts = flushed
            .iter()
            .map(|s| s.assembled_at_micros)
            .min()
            .unwrap();
        let first_hash = flushed
            .iter()
            .find(|s| s.assembled_at_micros == first_ts)
            .unwrap()
            .study_uid_sha256
            .clone();

        // Replay strictly after first_ts (should yield study 2 immediately, skipping study 1).
        let mut client = GatewayServiceClient::connect(endpoint).await.unwrap();
        let mut stream = client
            .watch_assembled_studies(pb::WatchAssembledStudiesRequest {
                since_assembled_at_micros: Some(first_ts),
            })
            .await
            .unwrap()
            .into_inner();

        let replayed = tokio::time::timeout(Duration::from_secs(5), stream.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_ne!(replayed.study_uid_sha256, first_hash);

        // Emit study 3 live and verify it streams next.
        spooler
            .accept_sop(SopEnvelope {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: format!("{s3}.1.1"),
                transfer_syntax_uid: "1.2.840.10008.1.2.1".to_string(),
                study_instance_uid: None,
                series_instance_uid: None,
                calling_ae: Some("CT_01".to_string()),
                called_ae: Some("TOMO".to_string()),
                association_id: Some(3),
                payload: SpoolPayload::Part10Bytes(
                    make_part10(s3, &format!("{s3}.1"), &format!("{s3}.1.1")).into(),
                ),
            })
            .await
            .unwrap();
        let _ = spooler.flush_all().await.unwrap();

        let live = tokio::time::timeout(Duration::from_secs(5), stream.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(live.study_uid_sha256, crate::spool::sha256_hex(s3));

        drop(stream);
        drop(client);
        drop(health_client);
        let _ = tx.send(true);
        let _ = server.await;
        spooler.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn grpc_tls_mtls_negotiates_h2_and_enforces_client_cert() {
        let dir = tempfile::TempDir::new().unwrap();
        let openssl = |args: &[&str]| {
            let out = std::process::Command::new("openssl")
                .current_dir(dir.path())
                .args(args)
                .output()
                .expect("openssl CLI available");
            assert!(
                out.status.success(),
                "openssl {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        std::fs::write(
            dir.path().join("server_ext.cnf"),
            "subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("client_ext.cnf"),
            "extendedKeyUsage=clientAuth\n",
        )
        .unwrap();

        openssl(&[
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
            "-subj", "/CN=tomo-test-ca",
            "-keyout", "ca.key", "-out", "ca.crt",
        ]);
        openssl(&[
            "req", "-newkey", "rsa:2048", "-nodes",
            "-subj", "/CN=localhost",
            "-keyout", "server.key", "-out", "server.csr",
        ]);
        openssl(&[
            "x509", "-req", "-in", "server.csr",
            "-CA", "ca.crt", "-CAkey", "ca.key", "-CAcreateserial",
            "-days", "2", "-extfile", "server_ext.cnf",
            "-out", "server.crt",
        ]);
        openssl(&[
            "req", "-newkey", "rsa:2048", "-nodes",
            "-subj", "/CN=grpc-client",
            "-keyout", "client.key", "-out", "client.csr",
        ]);
        openssl(&[
            "x509", "-req", "-in", "client.csr",
            "-CA", "ca.crt", "-CAkey", "ca.key", "-CAcreateserial",
            "-days", "2", "-extfile", "client_ext.cnf",
            "-out", "client.crt",
        ]);

        let store = Arc::new(DicomLanceStore::new(dir.path().join("data")));
        let state = build_app_state_with_gateway_services(
            store,
            ServerConfig::default(),
            Arc::new(AppMetrics::new()),
            Arc::new(JobManager::new()),
            Arc::new(AuditSink::noop()),
            Arc::new(WebhookDispatcher::noop()),
            None,
        );
        let tls_cfg = DimseTlsConfig {
            cert_path: dir.path().join("server.crt"),
            key_path: dir.path().join("server.key"),
            client_ca_path: Some(dir.path().join("ca.crt")),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let (tx, rx) = watch::channel(false);
        let server = tokio::spawn(async move {
            let _ = serve_gateway_grpc_with_tls(addr, state, Some(tls_cfg), rx).await;
        });

        // Wait until TCP socket is listening.
        for _ in 0..40 {
            if TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Load CA and build two rustls connectors: one without client cert, one with valid client cert.
        let ca_bytes = std::fs::read(dir.path().join("ca.crt")).unwrap();
        let ca_certs: Vec<rustls_pki_types::CertificateDer<'static>> =
            rustls_pki_types::pem::PemObject::pem_slice_iter(&ca_bytes)
                .map(|r| r.unwrap())
                .collect();
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        for c in ca_certs {
            roots.add(c).unwrap();
        }
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let server_name = rustls_pki_types::ServerName::try_from("localhost").unwrap();

        // 1. Without client cert -> mTLS must reject handshake or subsequent record.
        let mut no_auth_cfg = tokio_rustls::rustls::ClientConfig::builder_with_provider(
            Arc::clone(&provider),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
        no_auth_cfg.alpn_protocols = vec![b"h2".to_vec()];
        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut no_auth_stream = tokio_rustls::TlsConnector::from(Arc::new(no_auth_cfg))
            .connect(server_name.clone(), tcp)
            .await
            .expect("TLS 1.3 handshake completes before server post-handshake alert");
        let mut probe_buf = [0u8; 16];
        use tokio::io::AsyncReadExt;
        let read_res =
            tokio::time::timeout(Duration::from_secs(3), no_auth_stream.read(&mut probe_buf))
                .await
                .unwrap();
        assert!(
            read_res.is_err() || matches!(read_res, Ok(0)),
            "expected mTLS server to reject client without certificate"
        );

        // 2. With valid client cert -> succeeds and negotiates ALPN h2.
        let client_cert_bytes = std::fs::read(dir.path().join("client.crt")).unwrap();
        let client_certs: Vec<rustls_pki_types::CertificateDer<'static>> =
            rustls_pki_types::pem::PemObject::pem_slice_iter(&client_cert_bytes)
                .map(|r| r.unwrap())
                .collect();
        let client_key_bytes = std::fs::read(dir.path().join("client.key")).unwrap();
        let client_key: rustls_pki_types::PrivateKeyDer<'static> =
            rustls_pki_types::pem::PemObject::from_pem_slice(&client_key_bytes).unwrap();
        let mut mtls_cfg =
            tokio_rustls::rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_client_auth_cert(client_certs, client_key)
                .unwrap();
        mtls_cfg.alpn_protocols = vec![b"h2".to_vec()];
        let tcp2 = TcpStream::connect(addr).await.unwrap();
        let mtls_stream = tokio_rustls::TlsConnector::from(Arc::new(mtls_cfg))
            .connect(server_name, tcp2)
            .await
            .expect("mTLS handshake with valid client cert");
        assert_eq!(mtls_stream.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));

        let _ = tx.send(true);
        let _ = server.await;
    }
}
