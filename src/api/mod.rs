mod admin;
mod clinical;
mod dicomweb;
mod etag;
mod fhir_ups;
mod gateway;
mod search_export;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH, RANGE,
    WWW_AUTHENTICATE,
};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::set_header::SetResponseHeaderLayer;

pub use crate::audit::{AuditEntry, AuditSink, AuditTailReport};
use crate::auth::{authenticate_token, required_role_for_request, token_fingerprint};
pub use crate::auth::{
    constant_time_token_eq, AuthContext, OidcAuthError, OidcConfig, OidcVerifier, Role,
};

use crate::codecs::SUPPORTED_WADO_TRANSFER_SYNTAXES;
use crate::deid::DeidConfig;
use crate::dicom_ingest::IngestError;
use crate::events::EventHub;
use crate::inference::{InferenceConfig, InferenceError};
use crate::jobs::JobManager;
use crate::metrics::{
    audit_auth_failure, audit_auth_forbidden, audit_ingest, classify_http_route, AppMetrics,
    PROMETHEUS_CONTENT_TYPE,
};
use crate::nifti::NiftiError;
use crate::phantom::PhantomError;
use crate::prefetch::PrefetchConfig;
use crate::sql::SavedSqlStore;
use crate::store::{DicomLanceStore, SearchMode, SeriesKey, StoreError, StoreStats, StudySummary};
use crate::ups::{UpsError, UpsWorklist};
use crate::webhooks::{WebhookDispatcher, WebhookError, WebhookTargetConfig};

pub use dicomweb::{
    encode_multipart_related, extract_boundary, parse_frame_numbers, parse_range_header,
    split_multipart_related,
};
pub(crate) use gateway::{
    classify_gateway_peer, enqueue_outbound_core, run_gateway_peer_test,
    run_prefetch_for_study_params, PrefetchStudyParams,
};
pub use gateway::{
    GatewayPeerStatus, GatewayPeerTestResponse, GatewaySpoolFlushResponse, GatewayStatusResponse,
    RouteStudyRequest, RouteStudyResponse,
};
pub use search_export::{
    seed_phantoms_into_store, seed_phantoms_into_store_with_deid, FramesExportQuery,
    SeriesExportQuery,
};

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub api_token: Option<String>,
    pub read_tokens: Vec<String>,
    pub annotate_tokens: Vec<String>,
    pub admin_tokens: Vec<String>,
    pub oidc: Option<OidcConfig>,
    pub cors_origins: Vec<String>,
    pub allow_directory_ingest: bool,
    pub deid: DeidConfig,
    pub dimse_ae_title: Option<String>,
    pub dimse_port: Option<u16>,
    pub dimse_strict_ae: bool,
    pub dimse_tls_enabled: bool,
    pub dimse_mtls_enabled: bool,
    pub dimse_outbound_tls: Option<crate::dimse::DimseOutboundTlsConfig>,
    pub gateway_grpc_tls: Option<crate::dimse::DimseTlsConfig>,
    pub block_private_outbound: bool,
    pub read_only: bool,
    pub dimse_allowed_calling_aes: Vec<String>,
    pub calling_ae_registry: Option<Arc<crate::peers::CallingAeRegistry>>,
    pub dimse_move_destinations: BTreeMap<String, String>,
    pub peer_registry: Option<Arc<crate::peers::GatewayPeerRegistry>>,
    pub peer_policy_registry: Option<Arc<crate::egress::PeerEgressPolicyRegistry>>,
    pub outbound_queue: Option<Arc<crate::outbound_queue::OutboundQueue>>,
    pub ingest_mode: crate::spool::IngestMode,
    pub audit_log_path: Option<PathBuf>,
    pub webhooks: Vec<WebhookTargetConfig>,
    pub ups_auto_enqueue: bool,
    pub ups_auto_label: String,
    pub ups_worklist_path: Option<PathBuf>,
    pub worklist: Option<Arc<UpsWorklist>>,
    pub inference: InferenceConfig,
    pub prefetch: PrefetchConfig,
}

impl ServerConfig {
    pub fn auth_enabled(&self) -> bool {
        self.api_token
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
            || self.read_tokens.iter().any(|t| !t.trim().is_empty())
            || self.annotate_tokens.iter().any(|t| !t.trim().is_empty())
            || self.admin_tokens.iter().any(|t| !t.trim().is_empty())
            || self.oidc.is_some()
    }

    pub fn rbac_enabled(&self) -> bool {
        self.read_tokens.iter().any(|t| !t.trim().is_empty())
            || self.annotate_tokens.iter().any(|t| !t.trim().is_empty())
            || self.admin_tokens.iter().any(|t| !t.trim().is_empty())
            || self.oidc.is_some()
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            api_token: None,
            read_tokens: Vec::new(),
            annotate_tokens: Vec::new(),
            admin_tokens: Vec::new(),
            oidc: None,
            cors_origins: Vec::new(),
            allow_directory_ingest: true,
            deid: DeidConfig::default(),
            dimse_ae_title: None,
            dimse_port: None,
            dimse_strict_ae: false,
            dimse_tls_enabled: false,
            dimse_mtls_enabled: false,
            dimse_outbound_tls: None,
            gateway_grpc_tls: None,
            block_private_outbound: false,
            read_only: false,
            dimse_allowed_calling_aes: Vec::new(),
            calling_ae_registry: None,
            dimse_move_destinations: BTreeMap::new(),
            peer_registry: None,
            peer_policy_registry: None,
            outbound_queue: None,
            ingest_mode: crate::spool::IngestMode::Lance,
            audit_log_path: None,
            webhooks: Vec::new(),
            ups_auto_enqueue: false,
            ups_auto_label: "AI_TRIAGE".to_string(),
            ups_worklist_path: None,
            worklist: None,
            inference: InferenceConfig::default(),
            prefetch: PrefetchConfig::default(),
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<DicomLanceStore>,
    pub config: Arc<ServerConfig>,
    pub oidc_verifier: Option<Arc<OidcVerifier>>,
    pub metrics: Arc<AppMetrics>,
    pub jobs: Arc<JobManager>,
    pub audit: Arc<AuditSink>,
    pub webhooks: Arc<WebhookDispatcher>,
    pub worklist: Arc<UpsWorklist>,
    pub events: Arc<EventHub>,
    pub saved_sql: Arc<SavedSqlStore>,
    pub prefetched_study_uids: Arc<std::sync::RwLock<BTreeSet<String>>>,
    pub spooler: Option<Arc<crate::spool::StudySpooler>>,
    pub peers: Arc<crate::peers::GatewayPeerRegistry>,
    pub peer_policies: Arc<crate::egress::PeerEgressPolicyRegistry>,
    pub calling_aes: Arc<crate::peers::CallingAeRegistry>,
    pub outbound_queue: Option<Arc<crate::outbound_queue::OutboundQueue>>,
    _outbound_shutdown: Option<Arc<tokio::sync::watch::Sender<bool>>>,
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    NotAcceptable(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    RequestTimeout(String),
    #[error("{0}")]
    BadGateway(String),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("ingest error: {0}")]
    Ingest(#[from] IngestError),
    #[error("phantom error: {0}")]
    Phantom(Box<PhantomError>),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<PhantomError> for ApiError {
    fn from(err: PhantomError) -> Self {
        Self::Phantom(Box::new(err))
    }
}

impl From<WebhookError> for ApiError {
    fn from(err: WebhookError) -> Self {
        match err {
            WebhookError::InvalidConfig(msg) => Self::BadRequest(msg),
            WebhookError::NotFound(msg) => Self::NotFound(msg),
            WebhookError::TooManyTargets => Self::BadRequest(err.to_string()),
        }
    }
}

impl From<crate::peers::GatewayPeerError> for ApiError {
    fn from(err: crate::peers::GatewayPeerError) -> Self {
        match err {
            crate::peers::GatewayPeerError::Invalid(msg) => Self::BadRequest(msg),
            crate::peers::GatewayPeerError::Conflict(msg) => Self::Conflict(msg),
            crate::peers::GatewayPeerError::NotFound(msg) => Self::NotFound(msg),
            crate::peers::GatewayPeerError::TooManyPeers => Self::BadRequest(err.to_string()),
        }
    }
}

impl From<crate::outbound_queue::OutboundQueueError> for ApiError {
    fn from(err: crate::outbound_queue::OutboundQueueError) -> Self {
        match err {
            crate::outbound_queue::OutboundQueueError::Invalid(msg) => Self::BadRequest(msg),
            crate::outbound_queue::OutboundQueueError::Conflict(msg) => Self::Conflict(msg),
            crate::outbound_queue::OutboundQueueError::NotFound(msg) => Self::NotFound(msg),
            crate::outbound_queue::OutboundQueueError::Io(e) => Self::Io(e),
            crate::outbound_queue::OutboundQueueError::Json(e) => {
                Self::Io(std::io::Error::other(e.to_string()))
            }
        }
    }
}

impl From<NiftiError> for ApiError {
    fn from(err: NiftiError) -> Self {
        match err {
            NiftiError::Invalid(msg) => Self::BadRequest(msg),
            other => Self::BadRequest(other.to_string()),
        }
    }
}

impl From<UpsError> for ApiError {
    fn from(err: UpsError) -> Self {
        match err {
            UpsError::BadRequest(msg) => Self::BadRequest(msg),
            UpsError::NotFound(msg) => Self::NotFound(msg),
            UpsError::Conflict(msg) => Self::Conflict(msg),
        }
    }
}

impl From<InferenceError> for ApiError {
    fn from(err: InferenceError) -> Self {
        match err {
            InferenceError::BadRequest(msg) | InferenceError::UnknownModel(msg) => {
                Self::BadRequest(msg)
            }
            InferenceError::RemoteFailed(msg) => Self::BadGateway(msg),
            InferenceError::Volume(e) => Self::from(*e),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let ApiError::Unauthorized(msg) = self {
            return (
                StatusCode::UNAUTHORIZED,
                [(
                    WWW_AUTHENTICATE,
                    HeaderValue::from_static("Bearer realm=\"tomo\""),
                )],
                Json(serde_json::json!({ "error": msg })),
            )
                .into_response();
        }
        if let ApiError::NotAcceptable(msg) = self {
            return (
                StatusCode::NOT_ACCEPTABLE,
                Json(serde_json::json!({
                    "error": msg,
                    "supported_transfer_syntaxes": SUPPORTED_WADO_TRANSFER_SYNTAXES,
                })),
            )
                .into_response();
        }
        let (status, msg) = match self {
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            ApiError::Unauthorized(m) => (StatusCode::UNAUTHORIZED, m),
            ApiError::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            ApiError::NotFound(m) => (StatusCode::NOT_FOUND, m),
            ApiError::NotAcceptable(m) => (StatusCode::NOT_ACCEPTABLE, m),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, m),
            ApiError::RequestTimeout(m) => (StatusCode::REQUEST_TIMEOUT, m),
            ApiError::BadGateway(m) => (StatusCode::BAD_GATEWAY, m),
            ApiError::Store(StoreError::NotFound(m)) => (StatusCode::NOT_FOUND, m),
            ApiError::Store(StoreError::InvalidInput(m)) => (StatusCode::BAD_REQUEST, m),
            ApiError::Store(StoreError::Cancelled(m)) => (StatusCode::CONFLICT, m),
            ApiError::Ingest(IngestError::Invalid(m)) => (StatusCode::BAD_REQUEST, m),
            ApiError::Ingest(IngestError::Parse(e)) => (StatusCode::BAD_REQUEST, e.to_string()),
            ApiError::Ingest(IngestError::PixelDecode(e)) => {
                (StatusCode::BAD_REQUEST, e.to_string())
            }
            other => (StatusCode::INTERNAL_SERVER_ERROR, other.to_string()),
        };
        (status, Json(serde_json::json!({ "error": msg }))).into_response()
    }
}

/// Validates explicit HTTP/HTTPS origin strings (`scheme://host[:port]`) for CORS allowlists.
pub fn parse_cors_origins(origins: &[String]) -> Result<Vec<HeaderValue>, String> {
    let mut out = Vec::with_capacity(origins.len());
    for raw in origins {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(format!("invalid CORS origin: {raw:?}"));
        }
        let authority = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .ok_or_else(|| format!("CORS origin must use http:// or https://: {trimmed}"))?;
        if authority.is_empty()
            || authority.contains(['/', '?', '#', '@'])
            || authority.starts_with(':')
            || authority.ends_with(':')
        {
            return Err(format!("invalid CORS origin authority: {trimmed}"));
        }
        let hv = HeaderValue::from_str(trimmed)
            .map_err(|e| format!("invalid CORS header value {trimmed}: {e}"))?;
        out.push(hv);
    }
    Ok(out)
}

async fn observe_http_metrics(
    State(metrics): State<Arc<AppMetrics>>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let method = req.method().as_str().to_string();
    let route = classify_http_route(req.uri().path());
    let started = Instant::now();
    let response = next.run(req).await;
    metrics.record_http_request(
        &method,
        route,
        response.status().as_u16(),
        started.elapsed(),
    );
    response
}

async fn require_bearer_auth(
    State(state): State<AppState>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    if req.method() == Method::OPTIONS {
        return next.run(req).await;
    }

    let required = required_role_for_request(req.method(), req.uri().path());
    if state.config.read_only && required > Role::Read {
        let method = req.method().as_str().to_string();
        let route = classify_http_route(req.uri().path());
        state.metrics.record_auth_forbidden();
        state.audit.record(
            "read_only_rejected",
            "denied",
            None,
            serde_json::json!({
                "method": method,
                "route": route,
            }),
        );
        return ApiError::Forbidden("server is running in read-only replica mode".to_string())
            .into_response();
    }

    if !state.config.auth_enabled() {
        req.extensions_mut().insert(AuthContext {
            role: Role::Admin,
            actor_fingerprint: None,
            auth_enabled: false,
        });
        return next.run(req).await;
    }

    let method = req.method().as_str().to_string();
    let route = classify_http_route(req.uri().path());
    let provided = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
                Some(trimmed[7..].trim())
            } else {
                None
            }
        });

    let mut matched = provided.and_then(|tok| {
        authenticate_token(
            tok,
            state.config.api_token.as_deref(),
            &state.config.read_tokens,
            &state.config.annotate_tokens,
            &state.config.admin_tokens,
        )
        .map(|role| (role, token_fingerprint(tok)))
    });

    if matched.is_none() {
        if let (Some(verifier), Some(tok)) = (&state.oidc_verifier, provided) {
            match verifier.verify_token(tok).await {
                Ok((role, fingerprint)) => {
                    matched = Some((role, fingerprint));
                }
                Err(OidcAuthError::MissingRole { actor_fingerprint }) => {
                    let auth_ctx = AuthContext {
                        role: Role::Read,
                        actor_fingerprint: Some(actor_fingerprint),
                        auth_enabled: true,
                    };
                    state.metrics.record_auth_forbidden();
                    audit_auth_forbidden(&method, route, "none", "role_claim");
                    state.audit.record(
                        "auth_forbidden",
                        "denied",
                        Some(&auth_ctx),
                        serde_json::json!({
                            "method": method,
                            "route": route,
                            "reason": "oidc_missing_role",
                        }),
                    );
                    return ApiError::Forbidden(
                        "forbidden: OIDC token does not carry a recognized role".to_string(),
                    )
                    .into_response();
                }
                Err(OidcAuthError::TenantMismatch {
                    actor_fingerprint, ..
                }) => {
                    let auth_ctx = AuthContext {
                        role: Role::Read,
                        actor_fingerprint: Some(actor_fingerprint),
                        auth_enabled: true,
                    };
                    state.metrics.record_auth_forbidden();
                    audit_auth_forbidden(&method, route, "none", "tenant_claim");
                    state.audit.record(
                        "auth_forbidden",
                        "denied",
                        Some(&auth_ctx),
                        serde_json::json!({
                            "method": method,
                            "route": route,
                            "reason": "oidc_tenant_mismatch",
                        }),
                    );
                    return ApiError::Forbidden(
                        "forbidden: OIDC token tenant claim mismatch".to_string(),
                    )
                    .into_response();
                }
                Err(OidcAuthError::InvalidToken(_)) => {}
            }
        }
    }

    let Some((role, fingerprint)) = matched else {
        state.metrics.record_auth_failure();
        audit_auth_failure(&method, route);
        state.audit.record(
            "auth_failure",
            "denied",
            None,
            serde_json::json!({ "method": method, "route": route }),
        );
        return ApiError::Unauthorized("missing or invalid bearer token".to_string())
            .into_response();
    };

    let auth_ctx = AuthContext {
        role,
        actor_fingerprint: Some(fingerprint),
        auth_enabled: true,
    };
    if !role.satisfies(required) {
        state.metrics.record_auth_forbidden();
        audit_auth_forbidden(&method, route, role.as_str(), required.as_str());
        state.audit.record(
            "auth_forbidden",
            "denied",
            Some(&auth_ctx),
            serde_json::json!({
                "method": method,
                "route": route,
                "required_role": required.as_str(),
            }),
        );
        return ApiError::Forbidden(format!(
            "forbidden: requires {} role (authenticated as {})",
            required.as_str(),
            role.as_str()
        ))
        .into_response();
    }

    req.extensions_mut().insert(auth_ctx);
    next.run(req).await
}

fn effective_deid(base: &DeidConfig, override_flag: Option<bool>) -> Option<DeidConfig> {
    if base.enabled || override_flag.unwrap_or(false) {
        let mut cfg = base.clone();
        cfg.enabled = true;
        Some(cfg)
    } else {
        None
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct SearchParams {
    pub q: Option<String>,
    pub modality: Option<String>,
    pub patient_id: Option<String>,
    pub body_part: Option<String>,
    pub study_date_from: Option<String>,
    pub study_date_to: Option<String>,
    pub tag: Option<String>,
    pub manufacturer: Option<String>,
    pub institution: Option<String>,
    pub protocol: Option<String>,
    pub kernel: Option<String>,
    pub max_slice_thickness_mm: Option<f64>,
    pub max_ctdi_vol: Option<f64>,
    pub limit: Option<usize>,
    pub mode: Option<SearchMode>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateSeriesTagsRequest {
    pub tags: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct UpdateSeriesTagsResponse {
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub cohort_tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct BulkUpdateTagsRequest {
    pub series: Vec<SeriesKey>,
    #[serde(default)]
    pub add_tags: Vec<String>,
    #[serde(default)]
    pub remove_tags: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct SimilarParams {
    pub limit: Option<usize>,
    pub exclude_self: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct IngestQuery {
    pub deidentify: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct RenderedQuery {
    pub window: Option<String>,
    pub viewport: Option<String>,
    pub quality: Option<u8>,
    pub iccprofile: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub mode: SearchMode,
    pub studies: Vec<StudySummary>,
}

#[derive(Debug, Deserialize)]
pub struct DirectoryIngestRequest {
    pub path: String,
    #[serde(default)]
    pub deidentify: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct MaintenanceRequest {
    pub retain_versions: Option<usize>,
    pub delete_unverified: Option<bool>,
    pub materialize_deletions_threshold: Option<f32>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ReembedRequest {
    pub study_uid: Option<String>,
    pub batch_size: Option<usize>,
    pub only_stale: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct AsyncJobQuery {
    #[serde(rename = "async")]
    pub run_async: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListJobsQuery {
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
pub struct AuditQuery {
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ApiStatsResponse {
    #[serde(flatten)]
    pub stats: StoreStats,
    pub deidentify_enabled: bool,
    pub deid_profile: String,
    pub auth_enabled: bool,
    pub oidc_enabled: bool,
    pub rbac_enabled: bool,
    pub current_role: Role,
    pub audit_sink_enabled: bool,
    pub allow_directory_ingest: bool,
    pub read_only: bool,
    pub dimse_enabled: bool,
    pub dimse_ae_title: Option<String>,
    pub dimse_port: Option<u16>,
    pub dimse_tls_enabled: bool,
    pub dimse_outbound_tls_enabled: bool,
    pub dimse_move_destinations: Vec<String>,
    pub webhooks_configured: usize,
    pub ups_auto_enqueue: bool,
    pub ups_open_workitems: usize,
    pub prefetch_enabled: bool,
    pub prefetch_source_ae: Option<String>,
}

pub fn build_router(store: Arc<DicomLanceStore>, static_dir: Option<PathBuf>) -> Router {
    build_router_with_config(store, static_dir, ServerConfig::default())
}

pub fn build_router_with_config(
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    config: ServerConfig,
) -> Router {
    build_router_with_metrics(store, static_dir, config, Arc::new(AppMetrics::new()))
}

pub fn build_router_with_metrics(
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
) -> Router {
    build_router_with_metrics_and_jobs(
        store,
        static_dir,
        config,
        metrics,
        Arc::new(JobManager::new()),
    )
}

pub fn build_router_with_metrics_and_jobs(
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
    jobs: Arc<JobManager>,
) -> Router {
    let audit = match &config.audit_log_path {
        Some(path) => AuditSink::open(path)
            .unwrap_or_else(|e| panic!("failed to open durable audit log {}: {e}", path.display())),
        None => AuditSink::noop(),
    };
    build_router_with_metrics_jobs_and_audit(
        store,
        static_dir,
        config,
        metrics,
        jobs,
        Arc::new(audit),
    )
}

pub fn build_router_with_metrics_jobs_and_audit(
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
    jobs: Arc<JobManager>,
    audit: Arc<AuditSink>,
) -> Router {
    let webhooks = Arc::new(WebhookDispatcher::new(
        config.webhooks.clone(),
        Arc::clone(&metrics),
    ));
    build_router_with_metrics_jobs_audit_and_webhooks(
        store, static_dir, config, metrics, jobs, audit, webhooks,
    )
}

pub fn build_router_with_metrics_jobs_audit_and_webhooks(
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
    jobs: Arc<JobManager>,
    audit: Arc<AuditSink>,
    webhooks: Arc<WebhookDispatcher>,
) -> Router {
    build_router_with_gateway_services(
        store, static_dir, config, metrics, jobs, audit, webhooks, None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_app_state_with_gateway_services(
    store: Arc<DicomLanceStore>,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
    jobs: Arc<JobManager>,
    audit: Arc<AuditSink>,
    webhooks: Arc<WebhookDispatcher>,
    spooler: Option<Arc<crate::spool::StudySpooler>>,
) -> AppState {
    let config_arc = Arc::new(config);
    let oidc_verifier = config_arc
        .oidc
        .clone()
        .map(|cfg| Arc::new(OidcVerifier::new(cfg)));
    let worklist = match config_arc.worklist.clone() {
        Some(wl) => wl,
        None => Arc::new(
            UpsWorklist::new(
                config_arc.ups_worklist_path.clone(),
                config_arc.ups_auto_enqueue,
                config_arc.ups_auto_label.clone(),
                Arc::clone(&metrics),
            )
            .unwrap_or_else(|e| panic!("failed to initialize UPS-RS worklist: {e}")),
        ),
    };
    let events = Arc::new(EventHub::new(Arc::clone(&metrics)));
    let saved_sql_path = store
        .local_root_dir()
        .map(|p| p.join("saved_sql_queries.json"));
    let saved_sql = Arc::new(
        SavedSqlStore::new(saved_sql_path)
            .unwrap_or_else(|e| panic!("failed to initialize saved SQL store: {e}")),
    );
    let peers = config_arc.peer_registry.clone().unwrap_or_else(|| {
        Arc::new(
            crate::peers::GatewayPeerRegistry::new(
                config_arc.dimse_move_destinations.clone(),
                None,
            )
            .expect("in-memory GatewayPeerRegistry never fails initialization"),
        )
    });
    let peer_policies = config_arc.peer_policy_registry.clone().unwrap_or_else(|| {
        Arc::new(
            crate::egress::PeerEgressPolicyRegistry::new(None)
                .expect("in-memory PeerEgressPolicyRegistry never fails initialization"),
        )
    });
    let calling_aes = config_arc.calling_ae_registry.clone().unwrap_or_else(|| {
        let static_set: BTreeSet<String> = config_arc
            .dimse_allowed_calling_aes
            .iter()
            .cloned()
            .collect();
        Arc::new(
            crate::peers::CallingAeRegistry::new(static_set, None)
                .unwrap_or_else(|e| panic!("failed to initialize CallingAeRegistry: {e}")),
        )
    });
    let (outbound_queue, outbound_shutdown) =
        if let Some(existing) = config_arc.outbound_queue.clone() {
            (Some(existing), None)
        } else if let Some(queue_dir) = spooler
            .as_ref()
            .map(|s| s.spool_dir().join("outbound"))
            .or_else(|| store.local_root_dir().map(|p| p.join("outbound")))
        {
            let (tx, rx) = tokio::sync::watch::channel(false);
            let local_ae = config_arc
                .dimse_ae_title
                .as_deref()
                .unwrap_or("TOMO")
                .to_string();
            let q = crate::outbound_queue::OutboundQueue::open(
                crate::outbound_queue::OutboundQueueConfig {
                    queue_dir,
                    ..crate::outbound_queue::OutboundQueueConfig::default()
                },
                local_ae,
                config_arc.dimse_outbound_tls.clone(),
                Some(Arc::clone(&metrics)),
                rx,
            )
            .unwrap_or_else(|e| panic!("failed to initialize outbound writeback queue: {e}"));
            (Some(q), Some(Arc::new(tx)))
        } else {
            (None, None)
        };
    AppState {
        store,
        config: config_arc,
        oidc_verifier,
        metrics,
        jobs,
        audit,
        webhooks,
        worklist,
        events,
        saved_sql,
        prefetched_study_uids: Arc::new(std::sync::RwLock::new(BTreeSet::new())),
        spooler,
        peers,
        peer_policies,
        calling_aes,
        outbound_queue,
        _outbound_shutdown: outbound_shutdown,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_router_with_gateway_services(
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
    jobs: Arc<JobManager>,
    audit: Arc<AuditSink>,
    webhooks: Arc<WebhookDispatcher>,
    spooler: Option<Arc<crate::spool::StudySpooler>>,
) -> Router {
    let state = build_app_state_with_gateway_services(
        store, config, metrics, jobs, audit, webhooks, spooler,
    );
    build_router_from_state(state, static_dir)
}

pub fn build_router_from_state(state: AppState, static_dir: Option<PathBuf>) -> Router {
    let parsed_origins = parse_cors_origins(&state.config.cors_origins)
        .expect("CORS origins should be validated at server startup");
    let has_cors_allowlist = !parsed_origins.is_empty();
    let metrics = Arc::clone(&state.metrics);

    let standard_routes = Router::new()
        .route("/metrics", get(get_metrics))
        .route("/api/events", get(stream_server_events))
        .route("/api/openapi.json", get(get_openapi))
        .route("/api/stats", get(admin::get_stats))
        .route("/api/gateway/status", get(gateway::get_gateway_status))
        .route(
            "/api/gateway/calling-aes",
            axum::routing::put(gateway::replace_gateway_calling_aes),
        )
        .route("/api/gateway/peers", post(gateway::register_gateway_peer))
        .route(
            "/api/gateway/peers/{ae}",
            delete(gateway::delete_gateway_peer),
        )
        .route(
            "/api/gateway/peers/{ae}/test",
            post(gateway::test_gateway_peer),
        )
        .route(
            "/api/gateway/peers/{ae}/policy",
            get(gateway::get_gateway_peer_policy)
                .put(gateway::put_gateway_peer_policy)
                .delete(gateway::delete_gateway_peer_policy),
        )
        .route("/api/gateway/mwl/query", post(gateway::query_gateway_mwl))
        .route(
            "/api/gateway/outbound",
            post(gateway::enqueue_gateway_outbound),
        )
        .route(
            "/api/gateway/outbound/status",
            get(gateway::get_gateway_outbound_status),
        )
        .route(
            "/api/gateway/outbound/{id}/retry",
            post(gateway::retry_gateway_outbound_job),
        )
        .route(
            "/api/gateway/spool/flush",
            post(gateway::flush_gateway_spool),
        )
        .route("/api/audit", get(admin::get_audit))
        .route(
            "/api/webhooks",
            get(admin::list_webhooks).post(admin::create_webhook),
        )
        .route("/api/webhooks/{id}", delete(admin::delete_webhook))
        .route("/api/webhooks/{id}/test", post(admin::test_webhook))
        .route(
            "/api/datasets/versions",
            get(search_export::get_dataset_versions),
        )
        .route(
            "/api/export/series",
            get(search_export::export_series_cohort),
        )
        .route(
            "/api/export/frames",
            get(search_export::export_frames_cohort),
        )
        .route("/api/cache/invalidate", post(admin::invalidate_cache))
        .route(
            "/api/search",
            get(search_export::search_get).post(search_export::search_post),
        )
        .route("/api/sql", post(search_export::run_sql_query))
        .route(
            "/api/sql/saved",
            get(search_export::list_saved_sql_queries).post(search_export::create_saved_sql_query),
        )
        .route(
            "/api/sql/saved/{id}",
            delete(search_export::delete_saved_sql_query),
        )
        .route("/api/studies/{study}", delete(admin::delete_study))
        .route(
            "/api/studies/{study}/series/{series}",
            delete(admin::delete_series),
        )
        .route(
            "/api/studies/{study}/archive.zip",
            get(admin::download_study_zip),
        )
        .route(
            "/api/studies/{study}/series/{series}/archive.zip",
            get(admin::download_series_zip),
        )
        .route(
            "/api/studies/{study}/route",
            post(gateway::route_study_to_pacs),
        )
        .route(
            "/api/studies/{study}/prefetch",
            post(gateway::prefetch_study_priors),
        )
        .route("/api/maintenance/compact", post(admin::compact_datasets))
        .route("/api/maintenance/reembed", post(admin::reembed_datasets))
        .route(
            "/api/maintenance/retention",
            post(admin::run_retention_policy),
        )
        .route("/api/jobs", get(admin::list_jobs))
        .route("/api/jobs/{id}", get(admin::get_job))
        .route("/api/jobs/{id}/cancel", post(admin::cancel_job))
        .route(
            "/api/studies/{study}/series/{series}/frames-manifest",
            get(search_export::get_frames_manifest),
        )
        .route(
            "/api/studies/{study}/series/{series}/segmentations",
            get(clinical::get_series_segmentations),
        )
        .route(
            "/api/studies/{study}/series/{series}/presentation-states",
            get(clinical::get_series_presentation_states)
                .post(clinical::create_series_presentation_state),
        )
        .route(
            "/api/studies/{study}/series/{series}/rtstructs",
            get(clinical::get_series_rtstructs).post(clinical::create_series_rtstruct),
        )
        .route(
            "/api/studies/{study}/documents",
            get(clinical::get_study_documents),
        )
        .route(
            "/api/studies/{study}/key-objects",
            get(clinical::get_study_key_objects).post(clinical::create_study_key_object),
        )
        .route(
            "/api/studies/{study}/key-objects/{series}/{sop}/dicom",
            get(clinical::download_study_key_object_dicom),
        )
        .route(
            "/api/studies/{study}/series/{series}/instances/{sop}/pdf",
            get(clinical::get_encapsulated_pdf),
        )
        .route(
            "/api/studies/{study}/series/{series}/wsi/pyramid",
            get(clinical::get_wsi_pyramid),
        )
        .route(
            "/api/studies/{study}/series/{series}/wsi/tiles/{level}/{col}/{row}",
            get(clinical::get_wsi_tile),
        )
        .route(
            "/api/studies/{study}/series/{series}/secondary-capture",
            post(clinical::create_series_secondary_capture),
        )
        .route(
            "/api/studies/{study}/series/{series}/nifti",
            get(clinical::export_series_nifti),
        )
        .route(
            "/api/inference/models",
            get(clinical::list_inference_models),
        )
        .route(
            "/api/studies/{study}/series/{series}/inference",
            post(clinical::run_series_inference),
        )
        .route(
            "/api/studies/{study}/series/{series}/measurements/sr",
            post(clinical::create_measurement_sr),
        )
        .route(
            "/api/studies/{study}/series/{series}/tags",
            put(search_export::update_series_tags),
        )
        .route(
            "/api/tags/bulk",
            post(search_export::bulk_update_series_tags),
        )
        .route(
            "/api/studies/{study}/series/{series}/instances/{sop}/frames/{frame}/similar",
            get(search_export::similar_frames),
        )
        .route(
            "/api/series/{study}/{series}/thumbnail",
            get(search_export::get_series_thumbnail),
        )
        .route(
            "/api/ingest/seed-phantoms",
            post(search_export::seed_phantoms),
        )
        .route(
            "/api/ingest/directory",
            post(search_export::ingest_directory),
        )
        .route(
            "/dicomweb/studies/{study}/metadata",
            get(dicomweb::wado_study_metadata),
        )
        .route(
            "/dicomweb/studies/{study}/rendered",
            get(dicomweb::wado_study_rendered),
        )
        .route(
            "/dicomweb/studies/{study}/thumbnail",
            get(dicomweb::wado_study_thumbnail),
        )
        .route("/dicomweb/series", get(dicomweb::qido_all_series))
        .route(
            "/dicomweb/studies/{study}/series",
            get(dicomweb::qido_study_series),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}",
            get(dicomweb::wado_retrieve_series),
        )
        .route("/dicomweb/instances", get(dicomweb::qido_all_instances))
        .route(
            "/dicomweb/studies/{study}/instances",
            get(dicomweb::qido_study_instances),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances",
            get(dicomweb::qido_series_instances),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}",
            get(dicomweb::wado_retrieve_instance),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/metadata",
            get(dicomweb::wado_instance_metadata),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/bulkdata/{tag}",
            get(dicomweb::wado_instance_bulkdata),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/metadata",
            get(dicomweb::wado_series_metadata),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/rendered",
            get(dicomweb::wado_series_rendered),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/thumbnail",
            get(dicomweb::wado_series_thumbnail),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/rendered",
            get(dicomweb::wado_instance_rendered),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/thumbnail",
            get(dicomweb::wado_instance_thumbnail),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/frames/{frames}",
            get(dicomweb::wado_instance_frames),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/frames/{frames}/rendered",
            get(dicomweb::wado_frames_rendered),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/frames/{frames}/thumbnail",
            get(dicomweb::wado_frames_thumbnail),
        )
        .route("/fhir/metadata", get(fhir_ups::fhir_metadata))
        .route("/fhir/Patient", get(fhir_ups::fhir_search_patients))
        .route("/fhir/Patient/{id}", get(fhir_ups::fhir_get_patient))
        .route(
            "/fhir/Patient/{id}/$everything",
            get(fhir_ups::fhir_patient_everything),
        )
        .route(
            "/fhir/ImagingStudy",
            get(fhir_ups::fhir_search_imaging_studies),
        )
        .route(
            "/fhir/ImagingStudy/{id}",
            get(fhir_ups::fhir_get_imaging_study),
        )
        .route(
            "/fhir/DiagnosticReport",
            get(fhir_ups::fhir_search_diagnostic_reports),
        )
        .route(
            "/fhir/DiagnosticReport/{id}",
            get(fhir_ups::fhir_get_diagnostic_report),
        )
        .route(
            "/fhir/DocumentReference",
            get(fhir_ups::fhir_search_document_references),
        )
        .route(
            "/fhir/DocumentReference/{id}",
            get(fhir_ups::fhir_get_document_reference),
        )
        .route(
            "/fhir/Task",
            get(fhir_ups::fhir_search_tasks).post(fhir_ups::fhir_create_task),
        )
        .route(
            "/fhir/Task/{id}",
            get(fhir_ups::fhir_get_task).put(fhir_ups::fhir_update_task),
        )
        .route(
            "/dicomweb/workitems",
            get(fhir_ups::ups_search_workitems).post(fhir_ups::ups_create_workitem),
        )
        .route("/dicomweb/workitems/{uid}", get(fhir_ups::ups_get_workitem))
        .route(
            "/dicomweb/workitems/{uid}/state",
            put(fhir_ups::ups_change_state_dicomweb),
        )
        .route(
            "/dicomweb/workitems/{uid}/cancelrequest",
            post(fhir_ups::ups_cancel_request),
        )
        .route("/api/gateway/mpps", get(fhir_ups::api_list_mpps))
        .route(
            "/api/workitems",
            get(fhir_ups::api_list_workitems).post(fhir_ups::api_create_workitem),
        )
        .route(
            "/api/workitems/{uid}",
            delete(fhir_ups::api_delete_workitem),
        )
        .route(
            "/api/workitems/{uid}/state",
            put(fhir_ups::api_change_workitem_state),
        )
        .route(
            "/api/workitems/{uid}/cancel",
            post(fhir_ups::ups_cancel_request),
        )
        .route("/wado", get(dicomweb::wado_uri_retrieve))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024));

    let large_body_routes = Router::new()
        .route("/api/ingest/upload", post(search_export::ingest_upload))
        .route("/api/search/by-image", post(search_export::search_by_image))
        .route("/api/deid/preview", post(admin::preview_deid))
        .route(
            "/api/studies/{study}/series/{series}/segmentations/nifti",
            post(clinical::import_nifti_segmentation),
        )
        .route(
            "/api/studies/{study}/series/{series}/documents/pdf",
            post(clinical::create_series_encapsulated_pdf),
        )
        .route(
            "/dicomweb/studies",
            get(dicomweb::qido_studies).post(dicomweb::stow_studies),
        )
        .route(
            "/dicomweb/studies/{study}",
            get(dicomweb::wado_retrieve_study).post(dicomweb::stow_study_instances),
        )
        .layer(DefaultBodyLimit::max(512 * 1024 * 1024));

    let protected_router = Router::new()
        .merge(standard_routes)
        .merge(large_body_routes)
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ))
        .with_state(state.clone());

    let base_router = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz).with_state(state))
        .route("/api/docs", get(get_api_docs))
        .merge(protected_router);

    let router = if let Some(dir) = static_dir.filter(|p| p.exists()) {
        let index_path = dir.join("index.html");
        let serve = ServeDir::new(&dir).not_found_service(ServeFile::new(index_path));
        base_router.fallback_service(serve)
    } else {
        base_router
    };

    let cors = if has_cors_allowlist {
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(parsed_origins))
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::DELETE,
                Method::OPTIONS,
            ])
            .allow_headers([AUTHORIZATION, CONTENT_TYPE, ACCEPT, RANGE, IF_NONE_MATCH])
            .expose_headers([ETAG])
    } else {
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any)
            .expose_headers([ETAG])
    };

    let corp_value = if has_cors_allowlist {
        HeaderValue::from_static("cross-origin")
    } else {
        HeaderValue::from_static("same-origin")
    };

    router
        .layer(middleware::from_fn_with_state(
            metrics,
            observe_http_metrics,
        ))
        .layer(cors)
        .layer(SetResponseHeaderLayer::overriding(
            axum::http::header::HeaderName::from_static("cross-origin-opener-policy"),
            HeaderValue::from_static("same-origin"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            axum::http::header::HeaderName::from_static("cross-origin-embedder-policy"),
            HeaderValue::from_static("require-corp"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            axum::http::header::HeaderName::from_static("cross-origin-resource-policy"),
            corp_value,
        ))
}

#[derive(Debug, Deserialize, Default)]
struct EventsQuery {
    topics: Option<String>,
}

fn emit_domain_event(state: &AppState, event: &str, payload: serde_json::Value) {
    state.events.publish(event, payload.clone());
    state.webhooks.dispatch_event(event, payload);
}

async fn stream_server_events(
    State(state): State<AppState>,
    Query(query): Query<EventsQuery>,
) -> Response {
    let topics: Option<HashSet<String>> = query
        .topics
        .as_deref()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect::<HashSet<_>>()
        })
        .filter(|set| !set.is_empty());
    let topics_list: Vec<String> = topics
        .as_ref()
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();

    let rx = state.events.subscribe();
    let guard = state.metrics.enter_sse_client();

    let event_stream = futures::stream::unfold(
        (rx, guard, topics, topics_list, false),
        |(mut rx, guard, topics, topics_list, mut sent_connected)| async move {
            if !sent_connected {
                sent_connected = true;
                let init_payload = serde_json::json!({
                    "ok": true,
                    "version": env!("CARGO_PKG_VERSION"),
                    "topics": topics_list,
                })
                .to_string();
                let ev = Event::default().event("connected").data(init_payload);
                return Some((
                    Ok::<Event, Infallible>(ev),
                    (rx, guard, topics, topics_list, sent_connected),
                ));
            }

            loop {
                match rx.recv().await {
                    Ok(server_ev) => {
                        if let Some(allowed) = &topics {
                            if !allowed.contains(&server_ev.event.to_ascii_lowercase()) {
                                continue;
                            }
                        }
                        let data =
                            serde_json::to_string(&server_ev).unwrap_or_else(|_| "{}".to_string());
                        let ev = Event::default()
                            .id(server_ev.id.to_string())
                            .event(server_ev.event)
                            .data(data);
                        return Some((Ok(ev), (rx, guard, topics, topics_list, sent_connected)));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        let ev = Event::default()
                            .event("lagged")
                            .data(serde_json::json!({ "skipped": skipped }).to_string());
                        return Some((Ok(ev), (rx, guard, topics, topics_list, sent_connected)));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        drop(guard);
                        return None;
                    }
                }
            }
        },
    );

    let sse = Sse::new(event_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    );
    let mut resp = sse.into_response();
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp.headers_mut().insert(
        axum::http::header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}

async fn healthz() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok" }))
}

async fn readyz(State(state): State<AppState>) -> impl IntoResponse {
    let store_ok = state.store.get_stats().await.is_ok();
    let spool_ok = match &state.spooler {
        Some(sp) => !sp.is_backpressure_saturated().await,
        None => true,
    };
    let ready = store_ok && spool_ok;
    let status_code = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status_code,
        Json(serde_json::json!({
            "status": if ready { "ready" } else { "not_ready" },
            "store_ok": store_ok,
            "spool_ok": spool_ok,
            "dimse_enabled": state.config.dimse_port.is_some(),
            "outbound_queue_enabled": state.outbound_queue.is_some(),
        })),
    )
}

async fn get_metrics(State(state): State<AppState>) -> Result<Response, ApiError> {
    let stats = state.store.get_stats().await.ok();
    let body = state.metrics.render_prometheus(stats.as_ref());
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)
        .body(Body::from(body))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

fn build_api_stats_response(
    stats: StoreStats,
    cfg: &ServerConfig,
    audit: &AuditSink,
    role: Role,
    webhooks_configured: usize,
    ups_open_workitems: usize,
    move_destination_aes: Vec<String>,
) -> ApiStatsResponse {
    ApiStatsResponse {
        stats,
        deidentify_enabled: cfg.deid.enabled,
        deid_profile: cfg.deid.profile.as_str().to_string(),
        auth_enabled: cfg.auth_enabled(),
        oidc_enabled: cfg.oidc.is_some(),
        rbac_enabled: cfg.rbac_enabled(),
        current_role: role,
        audit_sink_enabled: audit.is_enabled(),
        allow_directory_ingest: cfg.allow_directory_ingest,
        read_only: cfg.read_only,
        dimse_enabled: cfg.dimse_port.is_some(),
        dimse_ae_title: cfg.dimse_ae_title.clone(),
        dimse_port: cfg.dimse_port,
        dimse_tls_enabled: cfg.dimse_tls_enabled,
        dimse_outbound_tls_enabled: cfg.dimse_outbound_tls.is_some(),
        dimse_move_destinations: move_destination_aes,
        webhooks_configured,
        ups_auto_enqueue: cfg.ups_auto_enqueue,
        ups_open_workitems,
        prefetch_enabled: cfg.prefetch.enabled,
        prefetch_source_ae: cfg.prefetch.source_ae.clone(),
    }
}

async fn get_openapi() -> impl IntoResponse {
    Json(crate::openapi::build_openapi_spec())
}

async fn get_api_docs() -> impl IntoResponse {
    axum::response::Html(crate::openapi::render_openapi_docs_html())
}

pub async fn serve(
    addr: SocketAddr,
    data_dir: PathBuf,
    static_dir: Option<PathBuf>,
    seed_on_start: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let store = Arc::new(DicomLanceStore::new(data_dir));
    serve_with_store(addr, store, static_dir, seed_on_start).await
}

pub async fn serve_with_store(
    addr: SocketAddr,
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    seed_on_start: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    serve_with_config(
        addr,
        store,
        static_dir,
        seed_on_start,
        ServerConfig::default(),
    )
    .await
}

pub async fn serve_with_config(
    addr: SocketAddr,
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    seed_on_start: bool,
    config: ServerConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    serve_with_config_and_metrics(
        addr,
        store,
        static_dir,
        seed_on_start,
        config,
        Arc::new(AppMetrics::new()),
    )
    .await
}

pub async fn serve_with_config_and_metrics(
    addr: SocketAddr,
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    seed_on_start: bool,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    serve_with_config_metrics_and_shutdown(
        addr,
        store,
        static_dir,
        seed_on_start,
        config,
        metrics,
        Arc::new(JobManager::new()),
        rx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn serve_with_config_metrics_and_shutdown(
    addr: SocketAddr,
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    seed_on_start: bool,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
    jobs: Arc<JobManager>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    let audit = match &config.audit_log_path {
        Some(path) => Arc::new(AuditSink::open(path)?),
        None => Arc::new(AuditSink::noop()),
    };
    serve_with_config_metrics_audit_and_shutdown(
        addr,
        store,
        static_dir,
        seed_on_start,
        config,
        metrics,
        jobs,
        audit,
        shutdown,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn serve_with_config_metrics_audit_and_shutdown(
    addr: SocketAddr,
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    seed_on_start: bool,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
    jobs: Arc<JobManager>,
    audit: Arc<AuditSink>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    let webhooks = Arc::new(WebhookDispatcher::new(
        config.webhooks.clone(),
        Arc::clone(&metrics),
    ));
    serve_with_config_metrics_audit_webhooks_and_shutdown(
        addr,
        store,
        static_dir,
        seed_on_start,
        config,
        metrics,
        jobs,
        audit,
        webhooks,
        shutdown,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn serve_with_config_metrics_audit_webhooks_and_shutdown(
    addr: SocketAddr,
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    seed_on_start: bool,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
    jobs: Arc<JobManager>,
    audit: Arc<AuditSink>,
    webhooks: Arc<WebhookDispatcher>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    serve_with_gateway_services(
        addr,
        store,
        static_dir,
        seed_on_start,
        config,
        metrics,
        jobs,
        audit,
        webhooks,
        None,
        shutdown,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn serve_with_gateway_services(
    addr: SocketAddr,
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    seed_on_start: bool,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
    jobs: Arc<JobManager>,
    audit: Arc<AuditSink>,
    webhooks: Arc<WebhookDispatcher>,
    spooler: Option<Arc<crate::spool::StudySpooler>>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    serve_with_gateway_services_and_grpc(
        addr,
        None,
        store,
        static_dir,
        seed_on_start,
        config,
        metrics,
        jobs,
        audit,
        webhooks,
        spooler,
        shutdown,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn serve_with_gateway_services_and_grpc(
    addr: SocketAddr,
    grpc_addr: Option<SocketAddr>,
    store: Arc<DicomLanceStore>,
    static_dir: Option<PathBuf>,
    seed_on_start: bool,
    config: ServerConfig,
    metrics: Arc<AppMetrics>,
    jobs: Arc<JobManager>,
    audit: Arc<AuditSink>,
    webhooks: Arc<WebhookDispatcher>,
    spooler: Option<Arc<crate::spool::StudySpooler>>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    parse_cors_origins(&config.cors_origins)?;
    if seed_on_start {
        let stats = store.get_stats().await?;
        if stats.series_dataset.row_count == 0 {
            let deid = config.deid.enabled.then(|| config.deid.clone());
            let deid_enabled = deid.is_some();
            let report = seed_phantoms_into_store_with_deid(&store, deid).await?;
            metrics.record_ingest(report.series_ingested, report.frames_ingested);
            audit_ingest(
                "seed_on_start",
                deid_enabled,
                report.series_ingested,
                report.frames_ingested,
            );
            audit.record(
                "ingest",
                "ok",
                None,
                serde_json::json!({
                    "source": "seed_on_start",
                    "deidentify": deid_enabled,
                    "series": report.series_ingested,
                    "frames": report.frames_ingested,
                }),
            );
            webhooks.dispatch_event(
                "study.ingested",
                serde_json::json!({
                    "source": "seed_on_start",
                    "deidentify": deid_enabled,
                    "study_uids": report.study_uids,
                    "series_ingested": report.series_ingested,
                    "frames_ingested": report.frames_ingested,
                }),
            );
            tracing::info!(
                series = report.series_ingested,
                frames = report.frames_ingested,
                "seeded initial 3D DICOM phantoms into Lance v2.2"
            );
        }
    }

    let state = build_app_state_with_gateway_services(
        store,
        config,
        metrics,
        Arc::clone(&jobs),
        audit,
        webhooks,
        spooler,
    );
    let grpc_handle = grpc_addr.map(|g_addr| {
        let g_state = state.clone();
        let g_tls = state.config.gateway_grpc_tls.clone();
        let g_shutdown = shutdown.clone();
        tracing::info!(
            addr = %g_addr,
            tls_enabled = g_tls.is_some(),
            mtls_enabled = g_tls.as_ref().is_some_and(|t| t.client_ca_path.is_some()),
            "gateway gRPC server listening"
        );
        tokio::spawn(async move {
            if let Err(err) =
                crate::grpc::serve_gateway_grpc_with_tls(g_addr, g_state, g_tls, g_shutdown).await
            {
                tracing::error!(%err, "gateway gRPC server stopped with error");
            }
        })
    });
    let router = build_router_from_state(state, static_dir);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "tomo server listening");
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = shutdown.wait_for(|v| *v).await;
            tracing::info!("HTTP server shutdown requested; draining active connections");
        })
        .await?;

    if let Some(handle) = grpc_handle {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), handle).await;
    }

    let remaining = jobs.active_count();
    if remaining > 0 {
        tracing::info!(
            active_jobs = remaining,
            "waiting for background maintenance jobs to finish before exit"
        );
        let drained = jobs.wait_idle(std::time::Duration::from_secs(15)).await;
        if !drained {
            tracing::warn!(
                active_jobs = jobs.active_count(),
                "timed out waiting for background maintenance jobs to drain"
            );
        }
    }
    Ok(())
}

pub fn collect_study_map(studies: &[StudySummary]) -> BTreeMap<&str, usize> {
    studies
        .iter()
        .map(|s| (s.study_instance_uid.as_str(), s.series.len()))
        .collect()
}
