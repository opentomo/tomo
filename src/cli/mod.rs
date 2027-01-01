mod deid;
mod doctor;
mod dump;
mod echo_send;
mod find_get;
mod ingest_export;
mod serve;

use std::net::IpAddr;
use tracing_subscriber::EnvFilter;

pub use deid::{run_deid_offline, DeidCliOptions, DeidCliReport};
pub use doctor::{
    build_doctor_report, DoctorAuditSummary, DoctorLanceSummary, DoctorOptions, DoctorReport,
    DoctorRuntimeStateSummary,
};
pub use dump::{run_dump_file, DumpElement, DumpMetaSummary, DumpOptions, DumpReport};
pub use echo_send::{
    collect_send_dicom_paths, run_echo_probe, run_send_push, EchoOptions, EchoReport, SendOptions,
    SendReport,
};
pub use find_get::{
    build_cli_cfind_query, find_match_from_dataset, resolve_get_level_and_query, run_find_query,
    run_get_retrieve, FindLevel, FindMatch, FindOptions, FindReport, GetLevel, GetOptions,
    GetReport,
};
pub use ingest_export::{
    run_export_offline, run_ingest_offline, ExportCliOptions, ExportCliReport, ExportKind,
    IngestCliOptions, IngestCliReport,
};
pub use serve::run;

pub(super) fn parse_bool_env(name: &str) -> Option<bool> {
    std::env::var(name).ok().map(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub(super) fn parse_token_list_env(name: &str) -> Vec<String> {
    std::env::var(name)
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn default_dataset_uri() -> String {
    std::env::var("DATASET_URI")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("DATA_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| "./data".to_string())
}

/// Enforces production fail-closed startup security invariants:
/// 1. Refuses static bearer tokens when `--disable-static-tokens` / `DISABLE_STATIC_TOKENS=true` is set.
/// 2. Refuses `DEIDENTIFY=true` with the default/empty salt on non-loopback `--host` bindings.
pub fn validate_startup_security_policy(
    host: IpAddr,
    disable_static_tokens: bool,
    has_static_tokens: bool,
    deid_enabled: bool,
    deid_uses_default_salt: bool,
) -> Result<(), String> {
    if disable_static_tokens && has_static_tokens {
        return Err(
            "static API bearer tokens (API_TOKEN / API_TOKEN_*) are configured while --disable-static-tokens is enabled"
                .to_string(),
        );
    }
    if deid_enabled && deid_uses_default_salt && !host.is_loopback() {
        return Err(format!(
            "DEIDENTIFY=true requires an explicit non-default DEIDENTIFY_SALT / --deidentify-salt when listening on non-loopback host {host}"
        ));
    }
    Ok(())
}

#[cfg(feature = "otlp")]
pub(super) struct OtelTracingGuard {
    provider: opentelemetry_sdk::trace::SdkTracerProvider,
}

#[cfg(feature = "otlp")]
impl Drop for OtelTracingGuard {
    fn drop(&mut self) {
        let _ = self.provider.shutdown();
    }
}

#[cfg(feature = "otlp")]
pub(super) fn init_tracing(
    otlp_endpoint: Option<&str>,
) -> Result<Option<OtelTracingGuard>, String> {
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_otlp::WithExportConfig as _;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if let Some(ep) = otlp_endpoint.map(str::trim).filter(|s| !s.is_empty()) {
        opentelemetry::global::set_text_map_propagator(
            opentelemetry_sdk::propagation::TraceContextPropagator::new(),
        );
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_tonic()
            .with_endpoint(ep)
            .build()
            .map_err(|e| format!("failed initializing OTLP exporter: {e}"))?;
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .build();
        let tracer = provider.tracer("tomo");
        opentelemetry::global::set_tracer_provider(provider.clone());
        let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer);
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .with(otel_layer)
            .try_init();
        return Ok(Some(OtelTracingGuard { provider }));
    }
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    Ok(None)
}

#[cfg(not(feature = "otlp"))]
pub(super) struct OtelTracingGuard;

#[cfg(not(feature = "otlp"))]
pub(super) fn init_tracing(
    _otlp_endpoint: Option<&str>,
) -> Result<Option<OtelTracingGuard>, String> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    Ok(None)
}

/// Lists optional Cargo features compiled into this binary.
pub fn compiled_cargo_features() -> Vec<String> {
    let mut out = Vec::new();
    if cfg!(feature = "cloud-s3") {
        out.push("cloud-s3".to_string());
    }
    if cfg!(feature = "cloud-gcs") {
        out.push("cloud-gcs".to_string());
    }
    if cfg!(feature = "cloud-azure") {
        out.push("cloud-azure".to_string());
    }
    if cfg!(feature = "onnx") {
        out.push("onnx".to_string());
    }
    if cfg!(feature = "otlp") {
        out.push("otlp".to_string());
    }
    if cfg!(feature = "codec-jpegls") {
        out.push("codec-jpegls".to_string());
    }
    out
}

#[cfg(test)]
mod tests;
