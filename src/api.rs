use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path as AxumPath, Query, State};
use axum::http::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, LOCATION, RANGE, VARY,
    WWW_AUTHENTICATE,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::Extension;
use axum::{Json, Router};
use bytes::Bytes;
use futures::stream;
use serde::{Deserialize, Serialize};
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::set_header::SetResponseHeaderLayer;

pub use crate::audit::{AuditEntry, AuditSink, AuditTailReport};
use crate::auth::{authenticate_token, required_role_for_request, token_fingerprint};
pub use crate::auth::{
    constant_time_token_eq, AuthContext, OidcAuthError, OidcConfig, OidcVerifier, Role,
};

use crate::codecs::{
    negotiate_wado_accept, transcode_frame_bytes_for_wado_with_rep, validate_wado_transcode_params,
    NegotiatedTransferSyntax, SUPPORTED_WADO_TRANSFER_SYNTAXES,
};
use crate::deid::{DeidConfig, DeidDateStrategy, DeidPolicyFile, DeidProfile, PixelMaskRect};
use crate::dicom_ingest::{
    decode_query_image_to_frame, parse_dicom_instances, parse_dicom_instances_with_deid,
    IngestError, MAX_QUERY_IMAGE_BYTES,
};
use crate::events::EventHub;
use crate::encapsulated_pdf::{build_encapsulated_pdf_part10, sanitize_pdf_filename};
use crate::export::{
    format_cohort_ndjson, format_frames_cohort_arrow_ipc, format_frames_cohort_csv,
    format_frames_cohort_parquet, format_series_cohort_arrow_ipc, format_series_cohort_csv,
    format_series_cohort_parquet, negotiate_cohort_format, CohortFormat,
};
use crate::fhir::{
    build_capability_statement, build_diagnostic_report, build_fhir_task, build_imaging_study,
    build_searchset_bundle, fhir_operation_outcome, fhir_priority_to_ups, fhir_task_status_to_ups,
    match_fhir_date_param, parse_fhir_task_create, parse_fhir_task_update,
    FHIR_JSON_CONTENT_TYPE,
};
use crate::gsps::{build_gsps_part10, CreateGspsRequest};
use crate::rtstruct::{build_rtstruct_part10, CreateRtStructRequest};
use crate::wsi::{parse_wsi_pyramid_from_wado_metadata, resolve_wsi_tile_frame_number};
use crate::inference::{
    available_models, execute_inference, mask_u8_to_decoded_nifti, InferenceConfig,
    InferenceError, InferenceRequest, MODEL_RADIOMICS_QC,
};
use crate::jobs::{JobCancelError, JobKind, JobManager};
use crate::metrics::{
    audit_auth_failure, audit_auth_forbidden, audit_bulk_tags_updated, audit_cohort_export,
    audit_compaction, audit_directory_ingest_blocked, audit_ingest, audit_job_event, audit_reembed,
    audit_retention_run, audit_series_archive_export, audit_series_deleted,
    audit_series_tags_updated, audit_study_archive_export, audit_study_deleted, audit_study_routed,
    classify_http_route, AppMetrics, PROMETHEUS_CONTENT_TYPE,
};
use crate::nifti::{
    build_dicom_seg_from_nifti_mask, decode_nifti_volume, encode_nifti_volume, NiftiError,
    NiftiSegImportOptions,
};
use crate::part10::{
    build_zip_archive, encode_reconstructed_part10, encode_reconstructed_part10_with_deid,
    negotiate_wado_instance_accept, Part10TransferSyntax, ZipEntryInput,
};
use crate::phantom::{generate_phantom_dicom_files, PhantomError};
use crate::prefetch::{
    execute_prior_prefetch_with_guard, study_candidate_from_series, PrefetchConfig,
    PrefetchExecutionReport, PrefetchPolicy,
};
use crate::qido::{
    filter_instances, filter_series, filter_studies, format_instance_qido_json,
    format_series_qido_json, format_study_qido_json, match_dicom_date_range, QidoQuery,
};
use crate::render::{
    negotiate_rendered_accept, parse_iccprofile_param, parse_quality_param, parse_viewport_param,
    parse_window_param, render_frame_image, RenderFrameInput, RenderOptions, RenderedImageFormat,
};
use crate::sc::{build_secondary_capture_part10, CreateSecondaryCaptureRequest};
use crate::spool::sha256_hex;
use crate::sql::{
    execute_store_sql, format_sql_result_csv, CreateSavedSqlRequest, SavedSqlError, SavedSqlStore,
    SqlQueryError, StoreSqlOptions, DEFAULT_SQL_MAX_ROWS, DEFAULT_SQL_TIMEOUT_MS,
};
use crate::sr::{
    build_tid1500_measurement_sr, MeasurementInput, MeasurementSrRequest, MeasurementToolKind,
};
use crate::store::{
    validate_cohort_tag, validate_sql_literal, DicomLanceStore, IngestReport, MaintenanceOptions,
    ProgressCallback, ReembedOptions, RenderedFrameBlob, ResolvedFrameHandle,
    ResolvedInstanceHandle, RetentionPolicy, SearchFilters, SearchMode, SeriesKey, SeriesSummary,
    StoreError, StoreStats, StudySummary,
};
use crate::stow_client::{
    is_stow_destination_uri, parse_stow_destination_uri, send_stow_rs_part10_batch,
};
use crate::ups::{
    parse_create_ups_payload, parse_ups_state_change_payload, workitem_to_dicom_json,
    ChangeUpsStateRequest, CreateUpsWorkitemRequest, UpsError, UpsFilter, UpsPriority, UpsState,
    UpsWorkitem, UpsWorklist,
};
use crate::wado_uri::{parse_wado_uri_request, WadoUriError, WadoUriQuery, WadoUriTarget};
use crate::webhooks::{
    validate_outbound_http_target, WebhookDispatcher, WebhookError, WebhookTargetConfig,
};

const WADO_BOUNDARY: &str = "tomo-boundary";
const WADO_STREAM_CHUNK_FRAMES: usize = 8;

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
    let saved_sql_path = store.local_root_dir().map(|p| p.join("saved_sql_queries.json"));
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
    let (outbound_queue, outbound_shutdown) = if let Some(existing) =
        config_arc.outbound_queue.clone()
    {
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
        .route("/api/stats", get(get_stats))
        .route("/api/gateway/status", get(get_gateway_status))
        .route("/api/gateway/calling-aes", axum::routing::put(replace_gateway_calling_aes))
        .route("/api/gateway/peers", post(register_gateway_peer))
        .route("/api/gateway/peers/{ae}", delete(delete_gateway_peer))
        .route("/api/gateway/peers/{ae}/test", post(test_gateway_peer))
        .route(
            "/api/gateway/peers/{ae}/policy",
            get(get_gateway_peer_policy)
                .put(put_gateway_peer_policy)
                .delete(delete_gateway_peer_policy),
        )
        .route("/api/gateway/mwl/query", post(query_gateway_mwl))
        .route("/api/gateway/outbound", post(enqueue_gateway_outbound))
        .route("/api/gateway/outbound/status", get(get_gateway_outbound_status))
        .route("/api/gateway/outbound/{id}/retry", post(retry_gateway_outbound_job))
        .route("/api/gateway/spool/flush", post(flush_gateway_spool))
        .route("/api/audit", get(get_audit))
        .route("/api/webhooks", get(list_webhooks).post(create_webhook))
        .route("/api/webhooks/{id}", delete(delete_webhook))
        .route("/api/webhooks/{id}/test", post(test_webhook))
        .route("/api/datasets/versions", get(get_dataset_versions))
        .route("/api/export/series", get(export_series_cohort))
        .route("/api/export/frames", get(export_frames_cohort))
        .route("/api/cache/invalidate", post(invalidate_cache))
        .route("/api/search", get(search_get).post(search_post))
        .route("/api/sql", post(run_sql_query))
        .route(
            "/api/sql/saved",
            get(list_saved_sql_queries).post(create_saved_sql_query),
        )
        .route("/api/sql/saved/{id}", delete(delete_saved_sql_query))
        .route("/api/studies/{study}", delete(delete_study))
        .route(
            "/api/studies/{study}/series/{series}",
            delete(delete_series),
        )
        .route("/api/studies/{study}/archive.zip", get(download_study_zip))
        .route(
            "/api/studies/{study}/series/{series}/archive.zip",
            get(download_series_zip),
        )
        .route("/api/studies/{study}/route", post(route_study_to_pacs))
        .route("/api/studies/{study}/prefetch", post(prefetch_study_priors))
        .route("/api/maintenance/compact", post(compact_datasets))
        .route("/api/maintenance/reembed", post(reembed_datasets))
        .route("/api/maintenance/retention", post(run_retention_policy))
        .route("/api/jobs", get(list_jobs))
        .route("/api/jobs/{id}", get(get_job))
        .route("/api/jobs/{id}/cancel", post(cancel_job))
        .route(
            "/api/studies/{study}/series/{series}/frames-manifest",
            get(get_frames_manifest),
        )
        .route(
            "/api/studies/{study}/series/{series}/segmentations",
            get(get_series_segmentations),
        )
        .route(
            "/api/studies/{study}/series/{series}/presentation-states",
            get(get_series_presentation_states).post(create_series_presentation_state),
        )
        .route(
            "/api/studies/{study}/series/{series}/rtstructs",
            get(get_series_rtstructs).post(create_series_rtstruct),
        )
        .route("/api/studies/{study}/documents", get(get_study_documents))
        .route(
            "/api/studies/{study}/series/{series}/instances/{sop}/pdf",
            get(get_encapsulated_pdf),
        )
        .route(
            "/api/studies/{study}/series/{series}/wsi/pyramid",
            get(get_wsi_pyramid),
        )
        .route(
            "/api/studies/{study}/series/{series}/wsi/tiles/{level}/{col}/{row}",
            get(get_wsi_tile),
        )
        .route(
            "/api/studies/{study}/series/{series}/secondary-capture",
            post(create_series_secondary_capture),
        )
        .route(
            "/api/studies/{study}/series/{series}/nifti",
            get(export_series_nifti),
        )
        .route("/api/inference/models", get(list_inference_models))
        .route(
            "/api/studies/{study}/series/{series}/inference",
            post(run_series_inference),
        )
        .route(
            "/api/studies/{study}/series/{series}/measurements/sr",
            post(create_measurement_sr),
        )
        .route(
            "/api/studies/{study}/series/{series}/tags",
            put(update_series_tags),
        )
        .route("/api/tags/bulk", post(bulk_update_series_tags))
        .route(
            "/api/studies/{study}/series/{series}/instances/{sop}/frames/{frame}/similar",
            get(similar_frames),
        )
        .route(
            "/api/series/{study}/{series}/thumbnail",
            get(get_series_thumbnail),
        )
        .route("/api/ingest/seed-phantoms", post(seed_phantoms))
        .route("/api/ingest/directory", post(ingest_directory))
        .route("/dicomweb/studies/{study}", get(wado_retrieve_study))
        .route(
            "/dicomweb/studies/{study}/metadata",
            get(wado_study_metadata),
        )
        .route(
            "/dicomweb/studies/{study}/thumbnail",
            get(wado_study_thumbnail),
        )
        .route("/dicomweb/series", get(qido_all_series))
        .route("/dicomweb/studies/{study}/series", get(qido_study_series))
        .route(
            "/dicomweb/studies/{study}/series/{series}",
            get(wado_retrieve_series),
        )
        .route("/dicomweb/instances", get(qido_all_instances))
        .route(
            "/dicomweb/studies/{study}/instances",
            get(qido_study_instances),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances",
            get(qido_series_instances),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}",
            get(wado_retrieve_instance),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/metadata",
            get(wado_instance_metadata),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/bulkdata/{tag}",
            get(wado_instance_bulkdata),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/metadata",
            get(wado_series_metadata),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/rendered",
            get(wado_series_rendered),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/thumbnail",
            get(wado_series_thumbnail),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/rendered",
            get(wado_instance_rendered),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/thumbnail",
            get(wado_instance_thumbnail),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/frames/{frames}",
            get(wado_instance_frames),
        )
        .route(
            "/dicomweb/studies/{study}/series/{series}/instances/{sop}/frames/{frames}/rendered",
            get(wado_frames_rendered),
        )
        .route("/fhir/metadata", get(fhir_metadata))
        .route("/fhir/ImagingStudy", get(fhir_search_imaging_studies))
        .route("/fhir/ImagingStudy/{id}", get(fhir_get_imaging_study))
        .route("/fhir/DiagnosticReport", get(fhir_search_diagnostic_reports))
        .route("/fhir/DiagnosticReport/{id}", get(fhir_get_diagnostic_report))
        .route("/fhir/Task", get(fhir_search_tasks).post(fhir_create_task))
        .route("/fhir/Task/{id}", get(fhir_get_task).put(fhir_update_task))
        .route(
            "/dicomweb/workitems",
            get(ups_search_workitems).post(ups_create_workitem),
        )
        .route("/dicomweb/workitems/{uid}", get(ups_get_workitem))
        .route(
            "/dicomweb/workitems/{uid}/state",
            put(ups_change_state_dicomweb),
        )
        .route(
            "/dicomweb/workitems/{uid}/cancelrequest",
            post(ups_cancel_request),
        )
        .route("/api/gateway/mpps", get(api_list_mpps))
        .route("/api/workitems",
            get(api_list_workitems).post(api_create_workitem),
        )
        .route("/api/workitems/{uid}", delete(api_delete_workitem))
        .route(
            "/api/workitems/{uid}/state",
            put(api_change_workitem_state),
        )
        .route("/api/workitems/{uid}/cancel", post(ups_cancel_request))
        .route("/wado", get(wado_uri_retrieve))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024));

    let large_body_routes = Router::new()
        .route("/api/ingest/upload", post(ingest_upload))
        .route("/api/search/by-image", post(search_by_image))
        .route("/api/deid/preview", post(preview_deid))
        .route(
            "/api/studies/{study}/series/{series}/segmentations/nifti",
            post(import_nifti_segmentation),
        )
        .route(
            "/api/studies/{study}/series/{series}/documents/pdf",
            post(create_series_encapsulated_pdf),
        )
        .route("/dicomweb/studies", get(qido_studies).post(stow_studies))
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
            .allow_headers([AUTHORIZATION, CONTENT_TYPE, ACCEPT, RANGE])
    } else {
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any)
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
                return Some((Ok::<Event, Infallible>(ev), (rx, guard, topics, topics_list, sent_connected)));
            }

            loop {
                match rx.recv().await {
                    Ok(server_ev) => {
                        if let Some(allowed) = &topics {
                            if !allowed.contains(&server_ev.event.to_ascii_lowercase()) {
                                continue;
                            }
                        }
                        let data = serde_json::to_string(&server_ev).unwrap_or_else(|_| "{}".to_string());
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

    let tls_enabled =
        trimmed.to_ascii_lowercase().starts_with("tls://") || global_outbound_tls;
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

async fn get_gateway_status(State(state): State<AppState>) -> Json<GatewayStatusResponse> {
    let cfg = &state.config;
    let global_outbound_tls = cfg.dimse_outbound_tls.is_some();
    let peers: Vec<GatewayPeerStatus> = state
        .peers
        .list_all()
        .into_iter()
        .map(|(ae, target, is_runtime)| {
            let mut status =
                classify_gateway_peer(&ae, &target, global_outbound_tls, is_runtime);
            status.has_egress_policy = state
                .peer_policies
                .get(&ae)
                .is_some_and(|p| !p.is_empty());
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
struct GatewaySpoolFlushRequest {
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
struct PeerEgressPolicyResponse {
    ae_title: String,
    configured: bool,
    policy: crate::egress::PeerEgressPolicy,
}

async fn get_gateway_peer_policy(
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

async fn put_gateway_peer_policy(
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

async fn delete_gateway_peer_policy(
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

async fn query_gateway_mwl(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(req): Json<crate::mwl::MwlQueryRequest>,
) -> Result<Json<crate::mwl::MwlQueryResponse>, ApiError> {
    let source_ae = req.source_ae.trim().to_string();
    if source_ae.is_empty() {
        return Err(ApiError::BadRequest("source_ae must not be empty".to_string()));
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

    let local_ae = state
        .config
        .dimse_ae_title
        .as_deref()
        .unwrap_or("TOMO");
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
struct RegisterGatewayPeerRequest {
    ae_title: String,
    endpoint: String,
}

#[derive(Debug, Deserialize)]
struct ReplaceCallingAesRequest {
    calling_aes: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ReplaceCallingAesResponse {
    static_calling_aes: Vec<String>,
    runtime_calling_aes: Vec<String>,
    allowed_calling_aes: Vec<String>,
    enforced: bool,
}

async fn replace_gateway_calling_aes(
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
struct EnqueueOutboundRequest {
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
        return Err(ApiError::BadRequest("study_uid must not be empty".to_string()));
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

async fn enqueue_gateway_outbound(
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

async fn get_gateway_outbound_status(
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

async fn retry_gateway_outbound_job(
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

async fn register_gateway_peer(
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

async fn delete_gateway_peer(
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
    let (ok, dimse_status, http_status, detail) =
        if is_stow_destination_uri(&target_spec) {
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
                            let local_ae = state
                                .config
                                .dimse_ae_title
                                .as_deref()
                                .unwrap_or("TOMO");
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
                                Ok(Err(err)) => {
                                    (false, None, None, format!("C-ECHO failed: {err}"))
                                }
                                Err(_) => (
                                    false,
                                    None,
                                    None,
                                    "C-ECHO timed out after 5s".to_string(),
                                ),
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
                Err(err) => (false, None, None, format!("invalid DIMSE destination: {err}")),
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

async fn test_gateway_peer(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(ae): AxumPath<String>,
) -> Result<Json<GatewayPeerTestResponse>, ApiError> {
    let resp = run_gateway_peer_test(&state, &ae, auth_ext.as_ref().map(|Extension(c)| c)).await?;
    Ok(Json(resp))
}

async fn flush_gateway_spool(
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

async fn get_stats(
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

async fn get_audit(
    State(state): State<AppState>,
    Query(query): Query<AuditQuery>,
) -> impl IntoResponse {
    let report = state.audit.read_tail_and_verify(query.limit.unwrap_or(100));
    Json(report)
}

#[derive(Debug, Deserialize)]
struct DeidPreviewRequest {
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

async fn preview_deid(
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
    policy.apply_to_config(&mut cfg).map_err(ApiError::BadRequest)?;

    let sample_json = if let Some(raw) = req.dicom_json {
        raw
    } else if let (Some(study_uid), Some(series_uid)) = (req.study_uid.as_deref(), req.series_uid.as_deref()) {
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
struct WebhookRegisterRequest {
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

async fn list_webhooks(State(state): State<AppState>) -> impl IntoResponse {
    Json(serde_json::json!({
        "targets": state.webhooks.list_targets_public(),
        "deliveries": state.webhooks.list_deliveries(50),
        "supported_events": crate::webhooks::SUPPORTED_WEBHOOK_EVENTS,
    }))
}

async fn create_webhook(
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

async fn delete_webhook(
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

async fn test_webhook(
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

async fn get_dataset_versions(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    let versions = state.store.list_dataset_versions().await?;
    Ok(Json(versions))
}

async fn export_series_cohort(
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
        CohortFormat::Json => serde_json::to_vec(&rows)
            .map_err(|e| ApiError::BadRequest(e.to_string()))?,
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

async fn export_frames_cohort(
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
        CohortFormat::Json => serde_json::to_vec(&rows)
            .map_err(|e| ApiError::BadRequest(e.to_string()))?,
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

async fn invalidate_cache(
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

async fn delete_study(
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
    emit_domain_event(&state, 
        "study.deleted",
        serde_json::json!({
            "study_instance_uid": report.study_instance_uid,
            "series_deleted": report.series_deleted,
            "frames_deleted": report.frames_deleted,
        }),
    );
    Ok(Json(report))
}

async fn delete_series(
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
    emit_domain_event(&state, 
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
struct ArchiveZipQuery {
    #[serde(default)]
    deidentify: bool,
}

async fn download_study_zip(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(study): AxumPath<String>,
    Query(query): Query<ArchiveZipQuery>,
) -> Result<Response, ApiError> {
    download_archive_zip(state, auth_ext, study, None, query).await
}

async fn download_series_zip(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Query(query): Query<ArchiveZipQuery>,
) -> Result<Response, ApiError> {
    download_archive_zip(state, auth_ext, study, Some(series), query).await
}

async fn download_archive_zip(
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

async fn route_study_to_pacs(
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
            let parsed_dest = crate::dimse::parse_move_destination_uri(&dest_target_str)
                .map_err(|e| ApiError::BadRequest(format!("invalid move destination {dest_ae_raw}: {e}")))?;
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
            })?
        {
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
            let local_ae = state
                .config
                .dimse_ae_title
                .as_deref()
                .unwrap_or("TOMO");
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
struct PrefetchStudyRequest {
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

    let local_ae = state
        .config
        .dimse_ae_title
        .as_deref()
        .unwrap_or("TOMO");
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
        max_priors: req.max_priors.unwrap_or(state.config.prefetch.policy.max_priors),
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

async fn prefetch_study_priors(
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

async fn run_retention_policy(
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
        emit_domain_event(&state, 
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

async fn compact_datasets(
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

async fn reembed_datasets(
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

async fn list_jobs(
    State(state): State<AppState>,
    Query(query): Query<ListJobsQuery>,
) -> impl IntoResponse {
    let jobs = state.jobs.list_jobs(query.limit.unwrap_or(20));
    Json(serde_json::json!({
        "jobs": jobs,
        "active_count": state.jobs.active_count(),
    }))
}

async fn get_job(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let job = state
        .jobs
        .get_job(&id)
        .ok_or_else(|| ApiError::NotFound(format!("job not found: {id}")))?;
    Ok(Json(job))
}

async fn cancel_job(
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

async fn update_series_tags(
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

async fn bulk_update_series_tags(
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

async fn search_get(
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

async fn search_post(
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

async fn search_by_image(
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

async fn similar_frames(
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

async fn get_frames_manifest(
    State(state): State<AppState>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let frames = state
        .store
        .get_series_frame_descriptors(&study, &series)
        .await?;
    Ok(Json(serde_json::json!({ "frames": frames })))
}

async fn get_series_segmentations(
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

async fn get_series_presentation_states(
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

async fn create_series_presentation_state(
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

async fn get_series_rtstructs(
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

async fn create_series_rtstruct(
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
struct UploadPdfQuery {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    deidentify: Option<bool>,
}

async fn get_study_documents(
    State(state): State<AppState>,
    AxumPath(study): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let documents = state.store.get_study_documents(&study).await?;
    Ok(Json(serde_json::json!({
        "study_instance_uid": study,
        "documents": documents,
    })))
}

async fn get_encapsulated_pdf(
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

async fn create_series_encapsulated_pdf(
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
    let generated = build_encapsulated_pdf_part10(
        &parent,
        title,
        &body,
        query.description.as_deref(),
    )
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
struct WsiTileQuery {
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    quality: Option<u8>,
}

async fn get_wsi_pyramid(
    State(state): State<AppState>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let meta_list = state.store.get_series_wado_metadata(&study, &series).await?;
    let Some(pyramid) = parse_wsi_pyramid_from_wado_metadata(&study, &series, &meta_list) else {
        return Err(ApiError::NotFound(format!(
            "WSI pyramid not found for series: {study}/{series}"
        )));
    };
    Ok(Json(pyramid))
}

async fn get_wsi_tile(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((study, series, level, col, row)): AxumPath<(String, String, usize, u32, u32)>,
    Query(query): Query<WsiTileQuery>,
) -> Result<Response, ApiError> {
    let meta_list = state.store.get_series_wado_metadata(&study, &series).await?;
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
    let quality = parse_quality_param(Some(query.quality.unwrap_or(85)))
        .map_err(ApiError::BadRequest)?;
    let opts = RenderOptions {
        window: None,
        viewport: None,
        quality,
    };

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
        .header(
            axum::http::header::CACHE_CONTROL,
            "private, max-age=300",
        )
        .header(axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(encoded))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn create_series_secondary_capture(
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
            ApiError::NotFound(format!("missing frame blob for index {idx} in {study}/{series}"))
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
        let parsed = parse_dicom_instances_with_deid(
            &[Bytes::from(sc.dcm_bytes.clone())],
            deid.as_ref(),
        )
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
struct NiftiExportQuery {
    gzip: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
struct NiftiSegImportQuery {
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

async fn export_series_nifti(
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

async fn import_nifti_segmentation(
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
                    let text = field
                        .text()
                        .await
                        .map_err(|e| ApiError::BadRequest(format!("invalid series_description: {e}")))?;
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
                    let bytes = field
                        .bytes()
                        .await
                        .map_err(|e| ApiError::BadRequest(format!("failed reading NIfTI file: {e}")))?;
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
    emit_domain_event(&state, 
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

async fn list_inference_models(State(state): State<AppState>) -> impl IntoResponse {
    Json(serde_json::json!({
        "models": available_models(&state.config.inference),
    }))
}

async fn run_series_inference(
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
            let generated =
                build_tid1500_measurement_sr(&parent_for_sr, &sr_req).map_err(ApiError::BadRequest)?;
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

async fn create_measurement_sr(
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
    emit_domain_event(&state, 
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

async fn get_series_thumbnail(
    State(state): State<AppState>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    let bytes = state
        .store
        .get_series_thumbnail(&study, &series)
        .await?
        .ok_or_else(|| ApiError::NotFound("thumbnail not found".to_string()))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "image/png")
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

async fn seed_phantoms(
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
    emit_domain_event(&state, 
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

async fn ingest_upload(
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
    emit_domain_event(&state, 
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

async fn ingest_directory(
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
    emit_domain_event(&state, 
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

async fn stow_studies(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Query(query): Query<IngestQuery>,
    headers: HeaderMap,
    body: Bytes,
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
    emit_domain_event(&state, 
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

    let resp_json = serde_json::json!({
        "00081190": { "vr": "UR", "Value": report.study_uids.iter().map(|u| format!("/dicomweb/studies/{u}")).collect::<Vec<_>>() },
        "series_ingested": report.series_ingested,
        "frames_ingested": report.frames_ingested,
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(
            serde_json::to_vec(&resp_json).unwrap_or_default(),
        ))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn qido_studies(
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

async fn qido_all_series(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    handle_qido_series(&state, None, pairs).await
}

async fn qido_study_series(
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

async fn qido_all_instances(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    handle_qido_instances(&state, None, None, pairs).await
}

async fn qido_study_instances(
    State(state): State<AppState>,
    AxumPath(study): AxumPath<String>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    handle_qido_instances(&state, Some(study), None, pairs).await
}

async fn qido_series_instances(
    State(state): State<AppState>,
    AxumPath((study, series)): AxumPath<(String, String)>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    handle_qido_instances(&state, Some(study), Some(series), pairs).await
}

fn extract_request_origin(headers: &HeaderMap) -> Option<String> {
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
        if let Some(uri_val) = obj
            .get_mut("7FE00010")
            .and_then(|tag| tag.as_object_mut())
            .and_then(|tag_obj| tag_obj.get_mut("BulkDataURI"))
        {
            if let Some(rel) = uri_val.as_str().filter(|s| s.starts_with('/')) {
                *uri_val = serde_json::Value::String(format!("{origin}{rel}"));
            }
        }
    }
}

async fn wado_study_metadata(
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
    apply_request_origin_to_bulkdata_uris(&mut meta, &headers);
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(serde_json::to_vec(&meta).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn wado_series_metadata(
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
    apply_request_origin_to_bulkdata_uris(&mut meta, &headers);
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(serde_json::to_vec(&meta).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn wado_instance_metadata(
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
    apply_request_origin_to_bulkdata_uris(&mut meta, &headers);
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(serde_json::to_vec(&meta).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn wado_instance_bulkdata(
    State(state): State<AppState>,
    AxumPath((study, series, sop, tag)): AxumPath<(String, String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let clean_tag = tag.trim().to_ascii_uppercase();
    if clean_tag != "7FE00010" {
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
    if handle.rows <= 0 {
        return Err(ApiError::NotFound(format!(
            "instance {sop} does not contain pixel bulkdata"
        )));
    }

    let input = DicomLanceStore::read_resolved_instance(&dataset, handle).await?;
    if input.frames.is_empty() {
        return Err(ApiError::NotFound(format!(
            "instance {sop} has empty pixel bulkdata"
        )));
    }

    let total_bytes: usize = input.frames.iter().map(Vec::len).sum();
    let mut pixel_bytes = Vec::with_capacity(total_bytes);
    for frame in &input.frames {
        pixel_bytes.extend_from_slice(frame);
    }

    let accept_raw = headers
        .get(ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let wants_raw_octet = accept_raw.contains("application/octet-stream")
        && !accept_raw.contains("multipart/related");

    let (content_type, body_bytes) = if wants_raw_octet {
        ("application/octet-stream".to_string(), pixel_bytes)
    } else {
        let body = encode_multipart_related(
            WADO_BOUNDARY,
            &[("application/octet-stream", pixel_bytes.as_slice())],
        );
        (
            format!(
                "multipart/related; type=\"application/octet-stream\"; boundary=\"{WADO_BOUNDARY}\""
            ),
            body,
        )
    };
    state
        .metrics
        .record_wado_frames_bytes(body_bytes.len() as u64);

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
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
        .header(VARY, "Accept")
        .body(Body::from_stream(body_stream))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn wado_retrieve_study(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(study): AxumPath<String>,
) -> Result<Response, ApiError> {
    wado_retrieve_instances(state, headers, study, None, None, true).await
}

async fn wado_retrieve_series(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    wado_retrieve_instances(state, headers, study, Some(series), None, true).await
}

async fn wado_retrieve_instance(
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

async fn wado_instance_frames(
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

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, ct_header)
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

fn render_frame_blob(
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
    blobs: Vec<RenderedFrameBlob>,
    headers: &HeaderMap,
    query: &RenderedQuery,
    force_multipart: bool,
) -> Result<Response, ApiError> {
    let opts = parse_rendered_options(query)?;
    let negotiated = negotiate_rendered_accept(
        headers.get(ACCEPT).and_then(|v| v.to_str().ok()),
        force_multipart,
    )
    .map_err(ApiError::NotAcceptable)?;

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
            .header(CACHE_CONTROL, "public, max-age=300")
            .header(VARY, "Accept")
            .body(Body::from(body))
            .map_err(|e| ApiError::BadRequest(e.to_string()))
    } else {
        let payload = rendered_parts.into_iter().next().unwrap_or_default();
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, part_ct)
            .header(CACHE_CONTROL, "public, max-age=300")
            .header(VARY, "Accept")
            .body(Body::from(payload))
            .map_err(|e| ApiError::BadRequest(e.to_string()))
    }
}

async fn wado_series_rendered(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RenderedQuery>,
    AxumPath((study, series)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    let mid = state
        .store
        .read_series_middle_frame_for_render(&study, &series)
        .await?;
    render_blobs_to_response(vec![mid], &headers, &query, false).await
}

async fn wado_instance_rendered(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RenderedQuery>,
    AxumPath((study, series, sop)): AxumPath<(String, String, String)>,
) -> Result<Response, ApiError> {
    let blobs = state
        .store
        .read_frames_for_render(&study, &series, &sop, &[1])
        .await?;
    render_blobs_to_response(blobs, &headers, &query, false).await
}

async fn wado_frames_rendered(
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
    render_blobs_to_response(blobs, &headers, &query, force_multipart).await
}

#[derive(Debug, Deserialize)]
struct SqlApiRequest {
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

async fn run_sql_query(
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

async fn list_saved_sql_queries(State(state): State<AppState>) -> impl IntoResponse {
    Json(serde_json::json!({
        "queries": state.saved_sql.list(),
    }))
}

async fn create_saved_sql_query(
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

async fn delete_saved_sql_query(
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

#[derive(Debug, Deserialize, Default)]
struct FhirImagingStudyQuery {
    patient: Option<String>,
    modality: Option<String>,
    started: Option<String>,
    identifier: Option<String>,
    _count: Option<usize>,
    _offset: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
struct FhirDiagnosticReportQuery {
    patient: Option<String>,
    imaging_study: Option<String>,
    study: Option<String>,
    date: Option<String>,
    _count: Option<usize>,
    _offset: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
struct FhirTaskQuery {
    status: Option<String>,
    priority: Option<String>,
    patient: Option<String>,
    focus: Option<String>,
    code: Option<String>,
    _count: Option<usize>,
    _offset: Option<usize>,
}

fn is_fhir_diagnostic_report_series(ser: &SeriesSummary) -> bool {
    ser.modality.eq_ignore_ascii_case("SR")
        || (!ser.modality.eq_ignore_ascii_case("PR")
            && !ser.modality.eq_ignore_ascii_case("SEG")
            && !ser.sr_text.trim().is_empty())
}

fn fhir_json_response(status: StatusCode, payload: serde_json::Value) -> Result<Response, ApiError> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, FHIR_JSON_CONTENT_TYPE)
        .body(Body::from(serde_json::to_vec(&payload).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

fn matches_fhir_patient_filter(patient_id: &str, patient_name: &str, filter: Option<&str>) -> bool {
    let Some(raw) = filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let clean = raw
        .strip_prefix("Patient/")
        .unwrap_or(raw)
        .to_ascii_lowercase();
    patient_id.to_ascii_lowercase().contains(&clean)
        || patient_name.to_ascii_lowercase().contains(&clean)
}

fn matches_fhir_identifier_filter(study: &StudySummary, filter: Option<&str>) -> bool {
    let Some(raw) = filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let clean = raw
        .split('|')
        .next_back()
        .unwrap_or(raw)
        .trim();
    let stripped = clean.strip_prefix("urn:oid:").unwrap_or(clean);
    study.study_instance_uid == stripped
        || (!study.accession_number.is_empty()
            && study.accession_number.eq_ignore_ascii_case(stripped))
}

async fn fhir_metadata(State(state): State<AppState>) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    fhir_json_response(
        StatusCode::OK,
        build_capability_statement(env!("CARGO_PKG_VERSION")),
    )
}

async fn fhir_search_imaging_studies(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FhirImagingStudyQuery>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();
    let rows = state.store.query_series_rows(None, None, None).await?;
    let mut studies = DicomLanceStore::group_studies(rows);
    studies.sort_by(|a, b| a.study_instance_uid.cmp(&b.study_instance_uid));

    let mod_filter = query
        .modality
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.split('|').next_back().unwrap_or(s).to_ascii_uppercase());

    let mut matched = Vec::new();
    for st in &studies {
        if !matches_fhir_patient_filter(&st.patient_id, &st.patient_name, query.patient.as_deref()) {
            continue;
        }
        if !matches_fhir_identifier_filter(st, query.identifier.as_deref()) {
            continue;
        }
        if let Some(m) = mod_filter.as_deref() {
            if !st.modalities.iter().any(|sm| sm.eq_ignore_ascii_case(m)) {
                continue;
            }
        }
        if let Some(started) = query.started.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            match match_fhir_date_param(&st.study_date, started) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(msg) => {
                    return fhir_json_response(
                        StatusCode::BAD_REQUEST,
                        fhir_operation_outcome("error", "invalid", &msg),
                    );
                }
            }
        }
        let full_url = if base_url.is_empty() {
            format!("/fhir/ImagingStudy/{}", st.study_instance_uid)
        } else {
            format!("{base_url}/fhir/ImagingStudy/{}", st.study_instance_uid)
        };
        matched.push((full_url, build_imaging_study(st, &base_url)));
    }

    let total = matched.len();
    let offset = query._offset.unwrap_or(0).min(total);
    let count = query._count.unwrap_or(50).clamp(1, 200);
    let paged = matched.into_iter().skip(offset).take(count).collect();
    fhir_json_response(StatusCode::OK, build_searchset_bundle(paged, total))
}

async fn fhir_get_imaging_study(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();
    let rows = state.store.query_series_rows(Some(&id), None, None).await?;
    let studies = DicomLanceStore::group_studies(rows);
    let Some(study) = studies.into_iter().next() else {
        return fhir_json_response(
            StatusCode::NOT_FOUND,
            fhir_operation_outcome(
                "error",
                "not-found",
                &format!("ImagingStudy/{id} not found"),
            ),
        );
    };
    fhir_json_response(StatusCode::OK, build_imaging_study(&study, &base_url))
}

async fn fhir_search_diagnostic_reports(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FhirDiagnosticReportQuery>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();
    let rows = state.store.query_series_rows(None, None, None).await?;
    let mut studies = DicomLanceStore::group_studies(rows);
    studies.sort_by(|a, b| a.study_instance_uid.cmp(&b.study_instance_uid));

    let study_filter = query
        .imaging_study
        .as_deref()
        .or(query.study.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_prefix("ImagingStudy/").unwrap_or(s));

    let mut matched = Vec::new();
    for st in &studies {
        if let Some(target_study) = study_filter {
            if st.study_instance_uid != target_study {
                continue;
            }
        }
        if !matches_fhir_patient_filter(&st.patient_id, &st.patient_name, query.patient.as_deref()) {
            continue;
        }
        if let Some(date_param) = query.date.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            match match_fhir_date_param(&st.study_date, date_param) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(msg) => {
                    return fhir_json_response(
                        StatusCode::BAD_REQUEST,
                        fhir_operation_outcome("error", "invalid", &msg),
                    );
                }
            }
        }
        for ser in &st.series {
            if is_fhir_diagnostic_report_series(ser) {
                let full_url = if base_url.is_empty() {
                    format!("/fhir/DiagnosticReport/{}", ser.series_instance_uid)
                } else {
                    format!("{base_url}/fhir/DiagnosticReport/{}", ser.series_instance_uid)
                };
                matched.push((full_url, build_diagnostic_report(st, ser)));
            }
        }
    }

    let total = matched.len();
    let offset = query._offset.unwrap_or(0).min(total);
    let count = query._count.unwrap_or(50).clamp(1, 200);
    let paged = matched.into_iter().skip(offset).take(count).collect();
    fhir_json_response(StatusCode::OK, build_searchset_bundle(paged, total))
}

async fn fhir_get_diagnostic_report(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let rows = state.store.query_series_rows(None, None, None).await?;
    let studies = DicomLanceStore::group_studies(rows);

    for st in &studies {
        if let Some(sr) = st.series.iter().find(|s| {
            s.series_instance_uid == id && is_fhir_diagnostic_report_series(s)
        }) {
            return fhir_json_response(StatusCode::OK, build_diagnostic_report(st, sr));
        }
    }
    for st in &studies {
        if st.study_instance_uid == id {
            if let Some(sr) = st
                .series
                .iter()
                .find(|s| is_fhir_diagnostic_report_series(s))
            {
                return fhir_json_response(StatusCode::OK, build_diagnostic_report(st, sr));
            }
        }
    }

    fhir_json_response(
        StatusCode::NOT_FOUND,
        fhir_operation_outcome(
            "error",
            "not-found",
            &format!("DiagnosticReport/{id} not found"),
        ),
    )
}

async fn fhir_search_tasks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FhirTaskQuery>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();

    let status_filter = match query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match fhir_task_status_to_ups(raw) {
            Ok(st) => Some(st),
            Err(msg) => {
                return fhir_json_response(
                    StatusCode::BAD_REQUEST,
                    fhir_operation_outcome("error", "invalid", &msg),
                );
            }
        },
        None => None,
    };

    let priority_filter = match query
        .priority
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match fhir_priority_to_ups(raw) {
            Ok(pr) => Some(pr),
            Err(msg) => {
                return fhir_json_response(
                    StatusCode::BAD_REQUEST,
                    fhir_operation_outcome("error", "invalid", &msg),
                );
            }
        },
        None => None,
    };

    let focus_study = query
        .focus
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_prefix("ImagingStudy/").unwrap_or(s).to_string());
    let patient_filter = query
        .patient
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_prefix("Patient/").unwrap_or(s).to_string());
    let code_filter = query
        .code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.split('|').next_back().unwrap_or(s).to_string());

    let filter = UpsFilter {
        state: status_filter,
        priority: priority_filter,
        worklist_label: code_filter,
        study_instance_uid: focus_study,
        patient_id: patient_filter,
        modality: None,
    };
    let items = state.worklist.list(&filter);
    let total = items.len();
    let offset = query._offset.unwrap_or(0).min(total);
    let count = query._count.unwrap_or(50).clamp(1, 200);

    let paged: Vec<(String, serde_json::Value)> = items
        .into_iter()
        .skip(offset)
        .take(count)
        .map(|item| {
            let full_url = if base_url.is_empty() {
                format!("/fhir/Task/{}", item.workitem_uid)
            } else {
                format!("{base_url}/fhir/Task/{}", item.workitem_uid)
            };
            let task = build_fhir_task(&item, &base_url);
            (full_url, task)
        })
        .collect();

    fhir_json_response(StatusCode::OK, build_searchset_bundle(paged, total))
}

async fn fhir_create_task(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth_ext: Option<Extension<AuthContext>>,
    Json(payload): Json<serde_json::Value>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();

    let mut req = match parse_fhir_task_create(&payload) {
        Ok(r) => r,
        Err(msg) => {
            return fhir_json_response(
                StatusCode::BAD_REQUEST,
                fhir_operation_outcome("error", "invalid", &msg),
            );
        }
    };

    enrich_ups_request_from_store(&state, &mut req).await;
    let item = match state.worklist.create(req) {
        Ok(it) => it,
        Err(UpsError::BadRequest(msg)) => {
            return fhir_json_response(
                StatusCode::BAD_REQUEST,
                fhir_operation_outcome("error", "invalid", &msg),
            );
        }
        Err(UpsError::Conflict(msg)) => {
            return fhir_json_response(
                StatusCode::CONFLICT,
                fhir_operation_outcome("error", "conflict", &msg),
            );
        }
        Err(UpsError::NotFound(msg)) => {
            return fhir_json_response(
                StatusCode::NOT_FOUND,
                fhir_operation_outcome("error", "not-found", &msg),
            );
        }
    };

    record_ups_created_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &item);
    let task_json = build_fhir_task(&item, &base_url);
    let location = format!("/fhir/Task/{}", item.workitem_uid);
    Response::builder()
        .status(StatusCode::CREATED)
        .header(CONTENT_TYPE, FHIR_JSON_CONTENT_TYPE)
        .header(LOCATION, location)
        .body(Body::from(serde_json::to_vec(&task_json).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn fhir_get_task(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();
    let Some(item) = state.worklist.get(&id) else {
        return fhir_json_response(
            StatusCode::NOT_FOUND,
            fhir_operation_outcome("error", "not-found", &format!("Task/{id} not found")),
        );
    };
    fhir_json_response(StatusCode::OK, build_fhir_task(&item, &base_url))
}

async fn fhir_update_task(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(id): AxumPath<String>,
    Json(payload): Json<serde_json::Value>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();

    let mut req = match parse_fhir_task_update(&payload) {
        Ok(r) => r,
        Err(msg) => {
            return fhir_json_response(
                StatusCode::BAD_REQUEST,
                fhir_operation_outcome("error", "invalid", &msg),
            );
        }
    };

    let Some(existing) = state.worklist.get(&id) else {
        return fhir_json_response(
            StatusCode::NOT_FOUND,
            fhir_operation_outcome("error", "not-found", &format!("Task/{id} not found")),
        );
    };

    if req.transaction_uid.is_none() && existing.state == UpsState::InProgress {
        req.transaction_uid = existing.transaction_uid.clone();
    }

    let updated = match state.worklist.change_state(&id, req, false) {
        Ok(it) => it,
        Err(UpsError::BadRequest(msg)) => {
            return fhir_json_response(
                StatusCode::BAD_REQUEST,
                fhir_operation_outcome("error", "invalid", &msg),
            );
        }
        Err(UpsError::Conflict(msg)) => {
            return fhir_json_response(
                StatusCode::CONFLICT,
                fhir_operation_outcome("error", "conflict", &msg),
            );
        }
        Err(UpsError::NotFound(msg)) => {
            return fhir_json_response(
                StatusCode::NOT_FOUND,
                fhir_operation_outcome("error", "not-found", &msg),
            );
        }
    };

    record_ups_updated_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &updated);
    fhir_json_response(StatusCode::OK, build_fhir_task(&updated, &base_url))
}

async fn auto_enqueue_ups_after_ingest(state: &AppState, study_uids: &[String]) {
    if !state.worklist.auto_enqueue_enabled() || study_uids.is_empty() {
        return;
    }
    for study_uid in study_uids {
        if let Ok(rows) = state.store.query_series_rows(Some(study_uid), None, None).await {
            let created = state.worklist.auto_enqueue_for_series_rows(&rows);
            for item in created {
                emit_domain_event(
                    state,
                    "workitem.created",
                    serde_json::json!({
                        "workitem_uid": item.workitem_uid,
                        "state": item.state,
                        "worklist_label": item.worklist_label,
                        "study_instance_uid": item.study_instance_uid,
                        "series_instance_uid": item.series_instance_uid,
                        "modality": item.modality,
                    }),
                );
            }
        }
    }
}

fn maybe_spawn_auto_prefetch(state: &AppState, study_uids: &[String]) {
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

fn parse_ups_filter_pairs(pairs: &[(String, String)]) -> Result<(UpsFilter, usize, usize), ApiError> {
    let mut filter = UpsFilter::default();
    let mut limit = 100usize;
    let mut offset = 0usize;
    for (k, v) in pairs {
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match k.trim().to_ascii_lowercase().as_str() {
            "state" | "procedurestepstate" | "00741000" => {
                if !val.eq_ignore_ascii_case("ALL") {
                    filter.state = Some(UpsState::parse(val)?);
                }
            }
            "priority" | "scheduledproceduresteppriority" | "00741200" => {
                filter.priority = Some(UpsPriority::parse(val)?);
            }
            "worklist_label" | "worklistlabel" | "00741202" => {
                filter.worklist_label = Some(val.to_string());
            }
            "study" | "study_instance_uid" | "studyinstanceuid" | "0020000d" => {
                filter.study_instance_uid = Some(val.to_string());
            }
            "patient_id" | "patientid" | "00100020" => {
                filter.patient_id = Some(val.to_string());
            }
            "modality" | "00080060" => {
                filter.modality = Some(val.to_string());
            }
            "limit" => {
                limit = val.parse::<usize>().unwrap_or(100).clamp(1, 500);
            }
            "offset" => {
                offset = val.parse::<usize>().unwrap_or(0);
            }
            _ => {}
        }
    }
    Ok((filter, offset, limit))
}

#[derive(Debug, Deserialize, Default)]
struct UpsCreateQuery {
    workitem: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct UpsCancelRequest {
    #[serde(default)]
    reason: Option<String>,
    #[serde(rename = "00741238")]
    dicom_reason: Option<serde_json::Value>,
}

async fn ups_search_workitems(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let (filter, offset, limit) = parse_ups_filter_pairs(&pairs)?;
    let items: Vec<serde_json::Value> = state
        .worklist
        .list(&filter)
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|w| workitem_to_dicom_json(&w))
        .collect();
    let status = if items.is_empty() {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::OK
    };
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(if items.is_empty() {
            Body::empty()
        } else {
            Body::from(serde_json::to_vec(&items).unwrap_or_default())
        })
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn ups_create_workitem(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Query(query): Query<UpsCreateQuery>,
    Json(body): Json<serde_json::Value>,
) -> Result<Response, ApiError> {
    let mut req = parse_create_ups_payload(&body, query.workitem.as_deref())?;
    enrich_ups_request_from_store(&state, &mut req).await;
    let created = state.worklist.create(req)?;
    record_ups_created_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &created);
    let location = format!("/dicomweb/workitems/{}", created.workitem_uid);
    Response::builder()
        .status(StatusCode::CREATED)
        .header(CONTENT_TYPE, "application/dicom+json")
        .header("location", location)
        .body(Body::from(
            serde_json::to_vec(&workitem_to_dicom_json(&created)).unwrap_or_default(),
        ))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn ups_get_workitem(
    State(state): State<AppState>,
    AxumPath(uid): AxumPath<String>,
) -> Result<Response, ApiError> {
    let item = state
        .worklist
        .get(&uid)
        .ok_or_else(|| ApiError::NotFound(format!("UPS workitem not found: {uid}")))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(
            serde_json::to_vec(&workitem_to_dicom_json(&item)).unwrap_or_default(),
        ))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn ups_change_state_dicomweb(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(uid): AxumPath<String>,
    Json(body): Json<serde_json::Value>,
) -> Result<Response, ApiError> {
    let req = parse_ups_state_change_payload(&body)?;
    let updated = state.worklist.change_state(&uid, req, true)?;
    record_ups_updated_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &updated);
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(
            serde_json::to_vec(&workitem_to_dicom_json(&updated)).unwrap_or_default(),
        ))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn ups_cancel_request(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(uid): AxumPath<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let reason = if !body.is_empty() {
        serde_json::from_slice::<UpsCancelRequest>(&body)
            .ok()
            .and_then(|parsed| {
                parsed.reason.or_else(|| {
                    parsed
                        .dicom_reason
                        .as_ref()
                        .and_then(|v| v.get("Value"))
                        .and_then(|arr| arr.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(|first| first.as_str())
                        .map(str::to_string)
                })
            })
    } else {
        None
    };
    let (pending_ack, updated) = state.worklist.cancel_request(&uid, reason.as_deref())?;
    record_ups_updated_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &updated);
    let status = if pending_ack {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(updated)).into_response())
}

async fn api_list_mpps(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<impl IntoResponse, ApiError> {
    let status_filter = match pairs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("status"))
        .map(|(_, v)| v.trim())
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(
            crate::ups::MppsStatus::parse(raw)
                .map_err(|e| ApiError::BadRequest(e.to_string()))?,
        ),
        None => None,
    };
    let items = state.worklist.list_mpps(status_filter);
    Ok(Json(serde_json::json!({
        "count": items.len(),
        "items": items,
    })))
}

async fn api_list_workitems(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<impl IntoResponse, ApiError> {
    let (filter, offset, limit) = parse_ups_filter_pairs(&pairs)?;
    let all = state.worklist.list(&filter);
    let total = all.len();
    let workitems: Vec<UpsWorkitem> = all.into_iter().skip(offset).take(limit).collect();
    Ok(Json(serde_json::json!({
        "workitems": workitems,
        "total": total,
        "open_count": state.worklist.open_count(),
        "auto_enqueue": state.worklist.auto_enqueue_enabled(),
        "auto_label": state.worklist.auto_label(),
    })))
}

async fn api_create_workitem(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(mut req): Json<CreateUpsWorkitemRequest>,
) -> Result<impl IntoResponse, ApiError> {
    enrich_ups_request_from_store(&state, &mut req).await;
    let created = state.worklist.create(req)?;
    record_ups_created_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &created);
    Ok((StatusCode::CREATED, Json(created)))
}

async fn api_change_workitem_state(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(uid): AxumPath<String>,
    Json(req): Json<ChangeUpsStateRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let updated = state.worklist.change_state(&uid, req, false)?;
    record_ups_updated_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &updated);
    Ok(Json(updated))
}

async fn api_delete_workitem(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(uid): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let removed = state.worklist.delete(&uid)?;
    state.audit.record(
        "workitem_deleted",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "workitem_uid": removed.workitem_uid,
            "study_instance_uid": removed.study_instance_uid,
        }),
    );
    Ok(Json(removed))
}

async fn enrich_ups_request_from_store(state: &AppState, req: &mut CreateUpsWorkitemRequest) {
    let Some(study_uid) = req.study_instance_uid.as_deref() else {
        return;
    };
    if let Ok(rows) = state.store.query_series_rows(Some(study_uid), None, None).await {
        if let Some(first) = rows
            .iter()
            .find(|r| {
                req.series_instance_uid
                    .as_deref()
                    .is_none_or(|su| su == r.series_instance_uid)
            })
            .or_else(|| rows.first())
        {
            if req.patient_id.as_deref().is_none_or(|s| s.trim().is_empty()) {
                req.patient_id = Some(first.patient_id.clone());
            }
            if req.patient_name.as_deref().is_none_or(|s| s.trim().is_empty()) {
                req.patient_name = Some(first.patient_name.clone());
            }
            if req.modality.as_deref().is_none_or(|s| s.trim().is_empty()) {
                req.modality = Some(first.modality.clone());
            }
        }
    }
}

fn record_ups_created_audit_and_webhook(
    state: &AppState,
    auth: Option<&AuthContext>,
    item: &UpsWorkitem,
) {
    state.audit.record(
        "workitem_created",
        "ok",
        auth,
        serde_json::json!({
            "workitem_uid": item.workitem_uid,
            "state": item.state,
            "priority": item.priority,
            "study_instance_uid": item.study_instance_uid,
            "worklist_label": item.worklist_label,
        }),
    );
    emit_domain_event(
        state,
        "workitem.created",
        serde_json::json!({
            "workitem_uid": item.workitem_uid,
            "state": item.state,
            "priority": item.priority,
            "study_instance_uid": item.study_instance_uid,
            "series_instance_uid": item.series_instance_uid,
            "worklist_label": item.worklist_label,
        }),
    );
}

fn record_ups_updated_audit_and_webhook(
    state: &AppState,
    auth: Option<&AuthContext>,
    item: &UpsWorkitem,
) {
    state.audit.record(
        "workitem_updated",
        "ok",
        auth,
        serde_json::json!({
            "workitem_uid": item.workitem_uid,
            "state": item.state,
            "transaction_uid": item.transaction_uid,
            "study_instance_uid": item.study_instance_uid,
        }),
    );
    emit_domain_event(
        state,
        "workitem.updated",
        serde_json::json!({
            "workitem_uid": item.workitem_uid,
            "state": item.state,
            "transaction_uid": item.transaction_uid,
            "study_instance_uid": item.study_instance_uid,
            "output_summary": item.output_summary,
        }),
    );
}

async fn wado_uri_retrieve(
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
            let payload =
                tokio::task::spawn_blocking(move || render_frame_blob(blob, format, &options))
                    .await
                    .map_err(|e| ApiError::BadRequest(e.to_string()))?
                    .map_err(ApiError::BadRequest)?;
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, format.content_type())
                .header(CACHE_CONTROL, "public, max-age=300")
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

async fn wado_study_thumbnail(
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
    render_blobs_to_response(vec![rep], &headers, &thumb_query, false).await
}

async fn wado_series_thumbnail(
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
    render_blobs_to_response(vec![mid], &headers, &thumb_query, false).await
}

async fn wado_instance_thumbnail(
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
    render_blobs_to_response(blobs, &headers, &thumb_query, false).await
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
        addr, store, static_dir, seed_on_start, config, metrics, jobs, audit, webhooks, None,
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
