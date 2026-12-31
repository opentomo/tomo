use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::api::{parse_cors_origins, ServerConfig};
use crate::audit::AuditSink;
use crate::auth::{OidcConfig, Role};
use crate::deid::{
    parse_pixel_mask_rect, DeidConfig, DeidPolicyFile, DeidProfile, PixelMaskRect,
};
use crate::dimse::{
    build_dimse_tls_acceptor, build_dimse_tls_connector, parse_move_destinations,
    serve_dimse_scp_with_audit_and_shutdown, validate_ae_title, DimseConfig,
    DimseOutboundTlsConfig, DimseTlsClientConfig, DimseTlsConfig,
};
#[cfg(feature = "onnx")]
use crate::embedding::Embedder;
use crate::embedding::HttpEmbedder;
use crate::metrics::AppMetrics;
#[cfg(feature = "onnx")]
use crate::onnx_embed::{parse_image_norm_preset, OnnxEmbedder, OnnxEmbedderConfig};
use crate::prefetch::{PrefetchConfig, PrefetchPolicy};
use crate::spool::{IngestMode, SpoolConfig, StudySpooler};
use crate::sql::{execute_lance_sql, format_batches, QueryFormat, QueryOptions};
use crate::store::{
    build_storage_options_from_env, translate_storage_uri, DicomLanceStore,
};
use crate::stow_client::parse_stow_destination_uri;
use crate::webhooks::{
    validate_webhook_events, validate_webhook_url, WebhookDispatcher, WebhookTargetConfig,
    DEFAULT_WEBHOOK_MAX_RETRIES, DEFAULT_WEBHOOK_TIMEOUT_MS,
};
use tracing_subscriber::EnvFilter;

fn parse_bool_env(name: &str) -> Option<bool> {
    std::env::var(name).ok().map(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn parse_token_list_env(name: &str) -> Vec<String> {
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

fn default_dataset_uri() -> String {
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

fn print_query_usage() {
    println!(
        "Tomo v{} — Embedded Apache DataFusion SQL CLI\n\n\
         USAGE:\n  tomo query [OPTIONS] <SQL>\n\n\
         TABLES:\n  \
           dicom_series               Study/series metadata, SR text, cohort_tags, 768-d series_embedding\n  \
           dicom_frames               Slice geometry, dicom_json_header, Blob V2 pixel_frame_blob\n\n\
         OPTIONS:\n  \
           --dataset-uri <URI>        Local path or s3:// / gs:// / az:// Lance URI (default: ./data)\n  \
           --data-dir <PATH>          Alias for --dataset-uri\n  \
           --format <FMT>             Output format: table | json | ndjson | csv (default: table)\n  \
           --file <PATH>              Read SQL query from file instead of positional <SQL>\n  \
           --series-version <VER>     Optional Lance time-travel snapshot version for dicom_series\n  \
           --frames-version <VER>     Optional Lance time-travel snapshot version for dicom_frames\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

async fn run_query_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut opts = QueryOptions {
        dataset_uri: default_dataset_uri(),
        ..QueryOptions::default()
    };
    let mut sql_arg: Option<String> = None;
    let mut sql_file: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_query_usage();
                return Ok(());
            }
            "--data-dir" | "--dataset-uri" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("missing value after --data-dir / --dataset-uri")?;
                opts.dataset_uri = v.clone();
            }
            "--format" => {
                i += 1;
                let v = args.get(i).ok_or("missing value after --format")?;
                opts.format = QueryFormat::parse(v)?;
            }
            "--file" | "-f" => {
                i += 1;
                let v = args.get(i).ok_or("missing value after --file")?;
                sql_file = Some(PathBuf::from(v));
            }
            "--series-version" => {
                i += 1;
                let v = args.get(i).ok_or("missing value after --series-version")?;
                opts.series_version = Some(v.parse()?);
            }
            "--frames-version" => {
                i += 1;
                let v = args.get(i).ok_or("missing value after --frames-version")?;
                opts.frames_version = Some(v.parse()?);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown query option: {other}").into());
            }
            positional => {
                if sql_arg.is_some() {
                    return Err(
                        format!("unexpected extra positional argument: {positional}").into(),
                    );
                }
                sql_arg = Some(positional.to_string());
            }
        }
        i += 1;
    }

    let sql = if let Some(path) = sql_file {
        std::fs::read_to_string(&path)
            .map_err(|e| format!("failed to read SQL file {}: {e}", path.display()))?
    } else if let Some(inline) = sql_arg {
        inline
    } else {
        print_query_usage();
        return Err("missing SQL query (pass <SQL> or --file <PATH>)".into());
    };

    let batches = execute_lance_sql(&sql, &opts).await?;
    let rendered = format_batches(&batches, opts.format)?;
    print!("{rendered}");
    Ok(())
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.first().map(String::as_str) == Some("query") {
        return run_query_subcommand(&raw_args[1..]).await;
    }
    if raw_args.first().map(String::as_str) == Some("doctor") {
        return run_doctor_subcommand(&raw_args[1..]).await;
    }
    if raw_args.first().map(String::as_str) == Some("echo") {
        return run_echo_subcommand(&raw_args[1..]).await;
    }
    if raw_args.first().map(String::as_str) == Some("send") {
        return run_send_subcommand(&raw_args[1..]).await;
    }
    if raw_args.first().map(String::as_str) == Some("deid") {
        return run_deid_subcommand(&raw_args[1..]).await;
    }
    if raw_args.first().map(String::as_str) == Some("find") {
        return run_find_subcommand(&raw_args[1..]).await;
    }
    if raw_args.first().map(String::as_str) == Some("get") {
        return run_get_subcommand(&raw_args[1..]).await;
    }
    if raw_args.first().map(String::as_str) == Some("dump") {
        return run_dump_subcommand(&raw_args[1..]).await;
    }
    if raw_args.first().map(String::as_str) == Some("ingest") {
        return run_ingest_subcommand(&raw_args[1..]).await;
    }
    if raw_args.first().map(String::as_str) == Some("export") {
        return run_export_subcommand(&raw_args[1..]).await;
    }

    for flag in &raw_args {
        match flag.as_str() {
            "-V" | "--version" => {
                println!("tomo {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-h" | "--help" => {
                println!(
                    "Tomo v{} — Open Medical Imaging Lakehouse\n\n\
                     USAGE:\n  tomo [OPTIONS]         \n  tomo query [OPTIONS] <SQL>\n  tomo doctor [OPTIONS]\n  tomo echo [OPTIONS] <TARGET>\n  tomo send [OPTIONS] <TARGET> <PATH>...\n  tomo deid [OPTIONS] <PATH>...\n  tomo find [OPTIONS] <TARGET>\n  tomo get [OPTIONS] <TARGET>\n  tomo dump [OPTIONS] <FILE>\n  tomo ingest [OPTIONS] <PATH>...\n  tomo export [OPTIONS]\n\n\
                     OPTIONS:\n  \
                       --host <ADDR>              HTTP bind address (default: 127.0.0.1)\n  \
                       --port <PORT>              HTTP/DICOMweb port (default: 8090)\n  \
                       --dataset-uri <URI>        Local path or s3:// / gs:// / az:// Lance URI (default: ./data)\n  \
                       --data-dir <PATH>          Alias for --dataset-uri\n  \
                       --warehouse-uri <URI>      Lance warehouse root URI (supports storage:// translation)\n  \
                       --tenant-slug <SLUG>       Tenant slug for per-tenant warehouse layout (tenant_<slug>)\n  \
                       --register-lance-namespace Opt-in DirectoryNamespace __manifest table registration\n  \
                       --seed-on-start            Seed built-in CT/SR/SEG + MR phantoms on boot\n  \
                       --dimse-port <PORT>        Enable DIMSE SCP TCP listener (e.g. 11112)\n  \
                       --gateway-grpc-port <PORT> Enable gRPC/Protobuf GatewayService listener (e.g. 50051)\n  \
                       --gateway-grpc-tls-cert <P> PEM certificate chain for gRPC TLS server\n  \
                       --gateway-grpc-tls-key <P>  PEM private key for gRPC TLS server\n  \
                       --gateway-grpc-tls-client-ca <P> Optional PEM client CA for gRPC mTLS\n  \
                       --block-private-outbound   Block cleartext/loopback/RFC1918 outbound HTTP & STOW-RS targets\n  \
                       --read-only                Run as a read-only replica (blocks all HTTP/gRPC writes)\n  \
                       --dataset-cache-ttl-ms <N> Manifest refresh TTL ms for cached Lance Dataset handles (default: 0)\n  \
                       --dimse-ae-title <AE[,AE]> Local DIMSE AE Title, or comma-separated Called AEs (default: TOMO)\n  \
                       --dimse-allowed-calling-ae <AE[,AE]> Allowlisted Calling AE Titles (repeatable)\n  \
                       --ingest-mode <MODE>       DIMSE ingest mode: lance, header_only, staging, or both\n  \
                       --spool-dir <PATH>         WAL study spool & staging directory\n  \
                       --staging-uri <URI>        Object-storage staging URI (s3://, gs://, az://, file:// upload natively; storage:// rewrites manifest_claim_uri)\n  \
                       --spool-grace-ms <N>       Post-release study debounce settle ms (default: 500)\n  \
                       --spool-idle-ms <N>        In-study idle debounce ms (default: 5000)\n  \
                       --spool-max-wait-ms <N>    Max study assembly wait cap ms (default: 60000)\n  \
                       --spool-max-inflight-bytes <B> Max inflight cached bytes before backpressure (default: 536870912)\n  \
                       --spool-max-history-entries <N> Max retained assembled study history entries (default: 10000)\n  \
                       --dimse-move-dest <AE=H:P> Register C-MOVE / HTTP PACS destination (host:port or tls://host:port[?sni=host])\n  \
                       --stow-dest <AE=URL>       Register outbound DICOMweb STOW-RS destination (stow://, stows://, http://, https://)\n  \
                       --dimse-tls-cert <PATH>    PEM certificate chain for DIMSE TLS SCP\n  \
                       --dimse-tls-key <PATH>     PEM private key for DIMSE TLS SCP\n  \
                       --dimse-tls-client-ca <P>  Optional PEM client CA for DIMSE mTLS\n  \
                       --dimse-tls-outbound-ca <P> PEM CA bundle for outbound tls:// DIMSE SCU\n  \
                       --dimse-tls-outbound-cert <P> Optional PEM client cert for outbound mTLS\n  \
                       --dimse-tls-outbound-key <P> Optional PEM client key for outbound mTLS\n  \
                       --api-token <TOKEN>        Legacy Admin Bearer token (or use --api-token-read/-annotate/-admin)\n  \
                       --oidc-issuer <URL>        OIDC issuer URL for JWKS JWT Bearer verification\n  \
                       --oidc-audience <AUD>      Expected JWT `aud` claim (optional)\n  \
                       --oidc-jwks-url <URL>      Override OIDC JWKS URL (defaults to .well-known discovery)\n  \
                       --oidc-role-claim <CLAIM>  JWT claim path mapping to read/annotate/admin (default: roles)\n  \
                       --oidc-default-role <ROLE> Fallback RBAC role when token lacks role claim (optional)\n  \
                       --oidc-jwks-ttl-secs <N>   JWKS cache TTL in seconds (default: 300)\n  \
                       --oidc-tenant-claim <NAME> JWT claim path carrying tenant slug/ID (optional)\n  \
                       --expected-tenant <SLUG>   Fail closed (403) unless JWT tenant claim matches\n  \
                       --disable-static-tokens    Refuse startup if any static API_TOKEN* is configured\n  \
                       --audit-log <PATH>         Enable SHA-256 hash-chained NDJSON audit sink\n  \
                       --audit-stdout-json        Emit zero-PHI structured JSON audit records to stdout\n  \
                       --otlp-endpoint <URL>      OTLP gRPC exporter endpoint (requires --features otlp)\n  \
                       --webhook-url <URL>        Register signed event webhook endpoint (repeatable)\n  \
                       --webhook-secret <SECRET>  Shared HMAC-SHA256 signing secret for CLI webhooks\n  \
                       --webhook-events <LIST>    Comma-separated webhook events (default: all study/SR/retention)\n  \
                       --ups-auto-enqueue         Auto-create SCHEDULED UPS-RS worklist tasks on imaging ingest\n  \
                       --ups-auto-label <LABEL>   Worklist label for auto-enqueued tasks (default: AI_TRIAGE)\n  \
                       --worklist-path <PATH>     Persist UPS-RS worklist items as JSON at <PATH>\n  \
                       --deidentify               Enable PS3.15 de-identification on ingest\n  \
                       --deidentify-salt <SALT>   HMAC/UID salt for deterministic de-identification\n  \
                       --deid-profile <PROFILE>   PS3.15 profile (basic, retain_longitudinal_dates, retain_safe_private, research_custom)\n  \
                       --deid-policy <PATH>       Optional JSON policy file defining custom keep/remove tags & private creators\n  \
                       --deid-mask-rect <X,Y,W,H> Opt-in pixel PHI redaction rectangle (repeatable; uncompressed pixels only)\n  \
                       --deid-mask-burned-in-pct <P> Opt-in top/bottom banner redaction percent 1..=50 (env: DEID_MASK_BURNED_IN_PCT)\n  \
                       --prefetch-auto            Auto-prefetch prior studies via C-FIND/C-MOVE on imaging ingest\n  \
                       --prefetch-source-ae <AE>  Peer AE registered in --dimse-move-dest to query/pull priors from\n  \
                       --prefetch-move-dest-ae <AE> Local C-MOVE destination AE (default: --dimse-ae-title)\n  \
                       --prefetch-max-priors <N>  Maximum prior studies to pull per current study (default: 3)\n  \
                       --prefetch-lookback-days <D> Prior study lookback window in days (default: 365)\n  \
                       --prefetch-no-match-modality   Allow priors of any modality\n  \
                       --prefetch-no-match-body-part  Allow priors of any body part\n  \
                       -V, --version              Print version and exit\n  \\
                       -h, --help                 Print help and exit",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            _ => {}
        }
    }

    let _ = ();

    let mut host: IpAddr = std::env::var("HOST")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));
    let mut port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8090);
    let mut dataset_uri = std::env::var("DATASET_URI")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("DATA_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| "./data".to_string());
    let mut warehouse_uri = std::env::var("LANCE_WAREHOUSE_URI")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut tenant_slug = std::env::var("TENANT_SLUG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut register_lance_namespace =
        parse_bool_env("REGISTER_LANCE_NAMESPACE").unwrap_or(false);
    let mut static_dir = std::env::var("STATIC_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./web/dist"));
    let mut seed_on_start = parse_bool_env("SEED_ON_START").unwrap_or(false);
    let mut embedder_url = std::env::var("EMBEDDER_URL")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut embedder_api_key = std::env::var("EMBEDDER_API_KEY")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut embedder_model = std::env::var("EMBEDDER_MODEL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "text-embedding-3-small".to_string());

    let mut api_token = std::env::var("API_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut read_tokens = parse_token_list_env("API_TOKEN_READ");
    let mut annotate_tokens = parse_token_list_env("API_TOKEN_ANNOTATE");
    let mut admin_tokens = parse_token_list_env("API_TOKEN_ADMIN");
    let mut oidc_issuer = std::env::var("OIDC_ISSUER")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut oidc_audience = std::env::var("OIDC_AUDIENCE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut oidc_jwks_url = std::env::var("OIDC_JWKS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut oidc_role_claim = std::env::var("OIDC_ROLE_CLAIM")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "roles".to_string());
    let mut oidc_default_role: Option<Role> = std::env::var("OIDC_DEFAULT_ROLE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| Role::parse(&s))
        .transpose()?;
    let mut oidc_jwks_ttl_secs: u64 = std::env::var("OIDC_JWKS_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    let mut oidc_tenant_claim = std::env::var("OIDC_TENANT_CLAIM")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut expected_tenant = std::env::var("EXPECTED_TENANT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut disable_static_tokens = parse_bool_env("DISABLE_STATIC_TOKENS").unwrap_or(false);
    let mut audit_log_path = std::env::var("AUDIT_LOG_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut audit_max_bytes: Option<u64> = std::env::var("AUDIT_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0);
    let mut audit_stdout_json = parse_bool_env("AUDIT_STDOUT_JSON").unwrap_or(false);
    let mut otlp_endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut webhook_urls: Vec<String> = std::env::var("WEBHOOK_URL")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut webhook_secret: Option<String> = std::env::var("WEBHOOK_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut webhook_events: Vec<String> = std::env::var("WEBHOOK_EVENTS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut ups_auto_enqueue = parse_bool_env("UPS_AUTO_ENQUEUE").unwrap_or(false);
    let mut ups_auto_label = std::env::var("UPS_AUTO_LABEL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "AI_TRIAGE".to_string());
    let mut ups_worklist_path = std::env::var("WORKLIST_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut inference_url = std::env::var("INFERENCE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut inference_token = std::env::var("INFERENCE_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut cors_origins: Vec<String> = std::env::var("CORS_ORIGINS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut deid_enabled = parse_bool_env("DEIDENTIFY").unwrap_or(false);
    let mut deid_salt = std::env::var("DEIDENTIFY_SALT")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut deid_profile_raw = std::env::var("DEID_PROFILE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut deid_policy_path = std::env::var("DEID_POLICY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut deid_mask_rects: Vec<PixelMaskRect> = Vec::new();
    let mut deid_mask_burned_in_pct: Option<u8> = std::env::var("DEID_MASK_BURNED_IN_PCT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<u8>())
        .transpose()
        .map_err(|e| format!("invalid DEID_MASK_BURNED_IN_PCT: {e}"))?;
    let mut allow_dir_ingest_override = parse_bool_env("ALLOW_DIRECTORY_INGEST");
    let mut dimse_host: Option<IpAddr> = std::env::var("DIMSE_HOST")
        .ok()
        .and_then(|v| v.parse().ok());
    let mut dimse_port: Option<u16> = std::env::var("DIMSE_PORT")
        .ok()
        .and_then(|v| v.parse().ok());
    let mut dimse_ae_title = std::env::var("DIMSE_AE_TITLE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "TOMO".to_string());
    let mut dimse_strict_ae = parse_bool_env("DIMSE_STRICT_AE").unwrap_or(false);
    let mut dimse_allowed_calling_raw: Vec<String> = std::env::var("DIMSE_ALLOWED_CALLING_AES")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut ingest_mode = match std::env::var("INGEST_MODE") {
        Ok(raw) if !raw.trim().is_empty() => {
            IngestMode::parse(&raw).map_err(std::io::Error::other)?
        }
        _ => IngestMode::Lance,
    };
    let mut spool_dir = std::env::var("SPOOL_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut staging_uri = std::env::var("STAGING_URI")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut gateway_grpc_port: Option<u16> = std::env::var("GATEWAY_GRPC_PORT")
        .ok()
        .and_then(|v| v.trim().parse().ok());
    let mut gateway_grpc_tls_cert = std::env::var("GATEWAY_GRPC_TLS_CERT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut gateway_grpc_tls_key = std::env::var("GATEWAY_GRPC_TLS_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut gateway_grpc_tls_client_ca = std::env::var("GATEWAY_GRPC_TLS_CLIENT_CA")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut block_private_outbound = parse_bool_env("BLOCK_PRIVATE_OUTBOUND").unwrap_or(false);
    let mut read_only = parse_bool_env("READ_ONLY").unwrap_or(false);
    let mut dataset_cache_ttl_ms: u64 = std::env::var("DATASET_CACHE_TTL_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let mut spool_grace_ms: u64 = std::env::var("SPOOL_GRACE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);
    let mut spool_idle_ms: u64 = std::env::var("SPOOL_IDLE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5_000);
    let mut spool_max_wait_ms: u64 = std::env::var("SPOOL_MAX_WAIT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60_000);
    let mut spool_max_inflight_bytes: usize = std::env::var("SPOOL_MAX_INFLIGHT_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512 * 1024 * 1024);
    let mut spool_max_history_entries: usize = std::env::var("SPOOL_MAX_HISTORY_ENTRIES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000);
    let mut dimse_move_dests = match std::env::var("DIMSE_MOVE_DESTINATIONS") {
        Ok(raw) => parse_move_destinations(&raw)?,
        Err(_) => std::collections::BTreeMap::new(),
    };
    if let Ok(raw) = std::env::var("STOW_DESTINATIONS") {
        for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let Some((ae_raw, url_raw)) = part.split_once('=') else {
                return Err(Box::new(std::io::Error::other(format!(
                    "invalid STOW_DESTINATIONS entry {part:?}: expected AE=URL"
                ))));
            };
            let ae = validate_ae_title(ae_raw)?;
            let target = parse_stow_destination_uri(url_raw).map_err(std::io::Error::other)?;
            dimse_move_dests.insert(ae, target.original);
        }
    }
    let mut prefetch_auto = parse_bool_env("PREFETCH_AUTO").unwrap_or(false);
    let mut prefetch_source_ae = std::env::var("PREFETCH_SOURCE_AE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut prefetch_move_dest_ae = std::env::var("PREFETCH_MOVE_DEST_AE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut prefetch_max_priors: usize = std::env::var("PREFETCH_MAX_PRIORS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let mut prefetch_lookback_days: u32 = std::env::var("PREFETCH_LOOKBACK_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(365);
    let mut prefetch_match_modality = parse_bool_env("PREFETCH_MATCH_MODALITY").unwrap_or(true);
    let mut prefetch_match_body_part = parse_bool_env("PREFETCH_MATCH_BODY_PART").unwrap_or(true);
    let mut dimse_tls_cert = std::env::var("DIMSE_TLS_CERT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut dimse_tls_key = std::env::var("DIMSE_TLS_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut dimse_tls_client_ca = std::env::var("DIMSE_TLS_CLIENT_CA")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut dimse_tls_outbound_ca = std::env::var("DIMSE_TLS_OUTBOUND_CA")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut dimse_tls_outbound_cert = std::env::var("DIMSE_TLS_OUTBOUND_CERT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut dimse_tls_outbound_key = std::env::var("DIMSE_TLS_OUTBOUND_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let mut onnx_vision_model = std::env::var("ONNX_VISION_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut onnx_text_model = std::env::var("ONNX_TEXT_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut onnx_tokenizer = std::env::var("ONNX_TOKENIZER")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut onnx_dylib = std::env::var("ORT_DYLIB_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let mut onnx_image_size: usize = std::env::var("ONNX_IMAGE_SIZE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(224);
    let mut onnx_norm = std::env::var("ONNX_NORM")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "clip".to_string());
    let mut onnx_max_tokens: usize = std::env::var("ONNX_MAX_TOKENS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(77);
    let mut onnx_threads: usize = std::env::var("ONNX_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--host" => {
                if let Some(v) = args.next() {
                    host = v.parse()?;
                }
            }
            "--port" => {
                if let Some(v) = args.next() {
                    port = v.parse()?;
                }
            }
            "--data-dir" | "--dataset-uri" => {
                if let Some(v) = args.next() {
                    dataset_uri = v;
                }
            }
            "--static-dir" => {
                if let Some(v) = args.next() {
                    static_dir = PathBuf::from(v);
                }
            }
            "--seed-on-start" => {
                seed_on_start = true;
            }
            "--embedder-url" => {
                if let Some(v) = args.next() {
                    embedder_url = Some(v);
                }
            }
            "--embedder-api-key" => {
                if let Some(v) = args.next() {
                    embedder_api_key = Some(v);
                }
            }
            "--embedder-model" => {
                if let Some(v) = args.next() {
                    embedder_model = v;
                }
            }
            "--api-token" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    api_token = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--api-token-read" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        read_tokens.push(trimmed);
                    }
                }
            }
            "--api-token-annotate" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        annotate_tokens.push(trimmed);
                    }
                }
            }
            "--api-token-admin" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        admin_tokens.push(trimmed);
                    }
                }
            }
            "--oidc-issuer" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    oidc_issuer = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--oidc-audience" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    oidc_audience = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--oidc-jwks-url" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    oidc_jwks_url = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--oidc-role-claim" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        oidc_role_claim = trimmed;
                    }
                }
            }
            "--oidc-default-role" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    oidc_default_role = if trimmed.is_empty() {
                        None
                    } else {
                        Some(Role::parse(&trimmed)?)
                    };
                }
            }
            "--oidc-jwks-ttl-secs" => {
                if let Some(v) = args.next() {
                    oidc_jwks_ttl_secs = v.parse()?;
                }
            }
            "--oidc-tenant-claim" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    oidc_tenant_claim = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--expected-tenant" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    expected_tenant = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--disable-static-tokens" => {
                disable_static_tokens = true;
            }
            "--audit-log" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    audit_log_path = (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
                }
            }
            "--audit-max-bytes" => {
                if let Some(v) = args.next() {
                    let parsed: u64 = v.trim().parse()?;
                    audit_max_bytes = (parsed > 0).then_some(parsed);
                }
            }
            "--audit-stdout-json" => {
                audit_stdout_json = true;
            }
            "--otlp-endpoint" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    otlp_endpoint = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--webhook-url" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        webhook_urls.push(trimmed);
                    }
                }
            }
            "--webhook-secret" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    webhook_secret = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--webhook-events" => {
                if let Some(v) = args.next() {
                    webhook_events = v
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
            }
            "--warehouse-uri" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        warehouse_uri = Some(trimmed.to_string());
                    }
                }
            }
            "--tenant-slug" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        tenant_slug = Some(trimmed.to_string());
                    }
                }
            }
            "--register-lance-namespace" => {
                register_lance_namespace = true;
            }
            "--ups-auto-enqueue" => {
                ups_auto_enqueue = true;
            }
            "--ups-auto-label" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        ups_auto_label = trimmed;
                    }
                }
            }
            "--worklist-path" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    ups_worklist_path = (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
                }
            }
            "--inference-url" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    inference_url = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--inference-token" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    inference_token = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--cors-origin" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        cors_origins.push(trimmed);
                    }
                }
            }
            "--deidentify" => {
                deid_enabled = true;
            }
            "--deidentify-salt" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        deid_salt = Some(v);
                    }
                }
            }
            "--deid-profile" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        deid_profile_raw = Some(v);
                    }
                }
            }
            "--deid-policy" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        deid_policy_path = Some(PathBuf::from(v));
                    }
                }
            }
            "--deid-mask-rect" => {
                if let Some(v) = args.next() {
                    deid_mask_rects.push(parse_pixel_mask_rect(&v)?);
                }
            }
            "--deid-mask-burned-in-pct" => {
                if let Some(v) = args.next() {
                    let pct: u8 = v.trim().parse()?;
                    deid_mask_burned_in_pct = Some(pct);
                }
            }
            "--allow-directory-ingest" => {
                allow_dir_ingest_override = Some(true);
            }
            "--disable-directory-ingest" => {
                allow_dir_ingest_override = Some(false);
            }
            "--dimse-port" => {
                if let Some(v) = args.next() {
                    dimse_port = Some(v.parse()?);
                }
            }
            "--dimse-host" => {
                if let Some(v) = args.next() {
                    dimse_host = Some(v.parse()?);
                }
            }
            "--dimse-ae-title" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    if !trimmed.is_empty() {
                        dimse_ae_title = trimmed;
                    }
                }
            }
            "--dimse-strict-ae" => {
                dimse_strict_ae = true;
            }
            "--dimse-allowed-calling-ae" => {
                if let Some(v) = args.next() {
                    for part in v.split(',') {
                        let trimmed = part.trim();
                        if !trimmed.is_empty() {
                            dimse_allowed_calling_raw.push(trimmed.to_string());
                        }
                    }
                }
            }
            "--ingest-mode" => {
                if let Some(v) = args.next() {
                    ingest_mode = IngestMode::parse(&v).map_err(std::io::Error::other)?;
                }
            }
            "--spool-dir" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        spool_dir = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--staging-uri" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        staging_uri = Some(trimmed.to_string());
                    }
                }
            }
            "--gateway-grpc-port" => {
                if let Some(v) = args.next() {
                    gateway_grpc_port = Some(v.trim().parse()?);
                }
            }
            "--gateway-grpc-tls-cert" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        gateway_grpc_tls_cert = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--gateway-grpc-tls-key" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        gateway_grpc_tls_key = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--gateway-grpc-tls-client-ca" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        gateway_grpc_tls_client_ca = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--block-private-outbound" => {
                block_private_outbound = true;
            }
            "--read-only" => {
                read_only = true;
            }
            "--dataset-cache-ttl-ms" => {
                if let Some(v) = args.next() {
                    dataset_cache_ttl_ms = v.trim().parse()?;
                }
            }
            "--spool-grace-ms" => {
                if let Some(v) = args.next() {
                    spool_grace_ms = v.parse()?;
                }
            }
            "--spool-idle-ms" => {
                if let Some(v) = args.next() {
                    spool_idle_ms = v.parse()?;
                }
            }
            "--spool-max-wait-ms" => {
                if let Some(v) = args.next() {
                    spool_max_wait_ms = v.parse()?;
                }
            }
            "--spool-max-inflight-bytes" => {
                if let Some(v) = args.next() {
                    spool_max_inflight_bytes = v.parse()?;
                }
            }
            "--spool-max-history-entries" => {
                if let Some(v) = args.next() {
                    spool_max_history_entries = v.parse()?;
                }
            }
            "--dimse-move-dest" => {
                if let Some(v) = args.next() {
                    for (ae, dst) in parse_move_destinations(&v)? {
                        dimse_move_dests.insert(ae, dst);
                    }
                }
            }
            "--stow-dest" => {
                if let Some(v) = args.next() {
                    for part in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        let Some((ae_raw, url_raw)) = part.split_once('=') else {
                            return Err(Box::new(std::io::Error::other(format!(
                                "invalid --stow-dest entry {part:?}: expected AE=URL"
                            ))));
                        };
                        let ae = validate_ae_title(ae_raw)?;
                        let target =
                            parse_stow_destination_uri(url_raw).map_err(std::io::Error::other)?;
                        dimse_move_dests.insert(ae, target.original);
                    }
                }
            }
            "--prefetch-auto" => {
                prefetch_auto = true;
            }
            "--prefetch-source-ae" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    prefetch_source_ae = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--prefetch-move-dest-ae" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    prefetch_move_dest_ae = (!trimmed.is_empty()).then_some(trimmed);
                }
            }
            "--prefetch-max-priors" => {
                if let Some(v) = args.next() {
                    prefetch_max_priors = v.parse()?;
                }
            }
            "--prefetch-lookback-days" => {
                if let Some(v) = args.next() {
                    prefetch_lookback_days = v.parse()?;
                }
            }
            "--prefetch-no-match-modality" => {
                prefetch_match_modality = false;
            }
            "--prefetch-no-match-body-part" => {
                prefetch_match_body_part = false;
            }
            "--dimse-tls-cert" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_cert = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--dimse-tls-key" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_key = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--dimse-tls-client-ca" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_client_ca = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--dimse-tls-outbound-ca" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_outbound_ca = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--dimse-tls-outbound-cert" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_outbound_cert = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--dimse-tls-outbound-key" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        dimse_tls_outbound_key = Some(PathBuf::from(trimmed));
                    }
                }
            }
            "--onnx-vision-model" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        onnx_vision_model = Some(PathBuf::from(v));
                    }
                }
            }
            "--onnx-text-model" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        onnx_text_model = Some(PathBuf::from(v));
                    }
                }
            }
            "--onnx-tokenizer" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        onnx_tokenizer = Some(PathBuf::from(v));
                    }
                }
            }
            "--onnx-dylib" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        onnx_dylib = Some(PathBuf::from(v));
                    }
                }
            }
            "--onnx-image-size" => {
                if let Some(v) = args.next() {
                    onnx_image_size = v.parse()?;
                }
            }
            "--onnx-norm" => {
                if let Some(v) = args.next() {
                    if !v.trim().is_empty() {
                        onnx_norm = v;
                    }
                }
            }
            "--onnx-max-tokens" => {
                if let Some(v) = args.next() {
                    onnx_max_tokens = v.parse()?;
                }
            }
            "--onnx-threads" => {
                if let Some(v) = args.next() {
                    onnx_threads = v.parse()?;
                }
            }
            _ => {}
        }
    }

    parse_cors_origins(&cors_origins)?;
    let allow_directory_ingest = allow_dir_ingest_override.unwrap_or_else(|| host.is_loopback());

    let default_deid = DeidConfig::default();
    let mut deid = DeidConfig {
        enabled: deid_enabled,
        salt: deid_salt.unwrap_or(default_deid.salt),
        mask_pixel_rects: deid_mask_rects,
        auto_mask_burned_in_banner_pct: deid_mask_burned_in_pct,
        ..default_deid
    };
    if let Some(pct) = deid.auto_mask_burned_in_banner_pct {
        if !(1..=50).contains(&pct) {
            return Err(
                format!("invalid --deid-mask-burned-in-pct {pct}; expected 1..=50").into(),
            );
        }
    }
    if let Some(profile_str) = deid_profile_raw {
        deid = deid.with_profile(DeidProfile::parse(&profile_str)?);
    }
    if let Some(policy_path) = deid_policy_path {
        let policy = DeidPolicyFile::load_from_path(&policy_path)?;
        policy.apply_to_config(&mut deid)?;
    }

    let _otel_guard = init_tracing(otlp_endpoint.as_deref()).map_err(std::io::Error::other)?;

    if !static_dir.exists() {
        let crate_dist = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/dist");
        if crate_dist.exists() {
            static_dir = crate_dist;
        }
    }

    let (storage_scheme, storage_options) = build_storage_options_from_env();
    if read_only && dimse_port.is_some() {
        return Err("--read-only cannot be combined with --dimse-port".into());
    }
    if read_only && seed_on_start {
        return Err("--read-only cannot be combined with --seed-on-start".into());
    }

    let mut store = if let Some(ref wh_uri) = warehouse_uri {
        DicomLanceStore::from_warehouse_uri(
            wh_uri,
            &storage_scheme,
            tenant_slug.as_deref(),
            storage_options.clone(),
            register_lance_namespace,
        )?
    } else {
        let resolved_dataset_uri = translate_storage_uri(&dataset_uri, &storage_scheme);
        let mut st = DicomLanceStore::from_uri(&resolved_dataset_uri)?
            .with_storage_options(storage_options.clone());
        if register_lance_namespace {
            let root = format!("{}/lance", st.root_uri().trim_end_matches('/'));
            st = st.with_lance_namespace_registration(root, None);
        }
        st
    };
    if dataset_cache_ttl_ms > 0 {
        store = store.with_cache_ttl(Some(std::time::Duration::from_millis(dataset_cache_ttl_ms)));
    }
    if let Some(vision_path) = onnx_vision_model {
        #[cfg(feature = "onnx")]
        {
            let norm = parse_image_norm_preset(&onnx_norm)?;
            let cfg = OnnxEmbedderConfig {
                vision_model_path: vision_path.clone(),
                text_model_path: onnx_text_model.clone(),
                tokenizer_path: onnx_tokenizer.clone(),
                dylib_path: onnx_dylib.clone(),
                image_size: onnx_image_size,
                norm,
                max_tokens: onnx_max_tokens,
                intra_threads: onnx_threads,
            };
            let onnx_embedder = OnnxEmbedder::from_config(cfg)?;
            tracing::info!(
                embedder = onnx_embedder.name(),
                vision_model = %vision_path.display(),
                multimodal = onnx_embedder.is_multimodal(),
                image_size = onnx_image_size,
                norm = norm.as_str(),
                "configured CPU ONNX Runtime embedder"
            );
            store = store.with_embedder(Arc::new(onnx_embedder));
        }
        #[cfg(not(feature = "onnx"))]
        {
            let _ = (
                vision_path,
                onnx_text_model,
                onnx_tokenizer,
                onnx_dylib,
                onnx_image_size,
                onnx_norm,
                onnx_max_tokens,
                onnx_threads,
            );
            return Err(
                "ONNX embedder requested (--onnx-vision-model / ONNX_VISION_MODEL), \
                        but this binary was compiled without --features onnx"
                    .into(),
            );
        }
    } else if let Some(url) = embedder_url.filter(|u| !u.trim().is_empty()) {
        tracing::info!(embedder_url = %url, model = %embedder_model, "configured external OpenAI-compatible embedder");
        store = store.with_embedder(Arc::new(HttpEmbedder::new(
            url,
            embedder_api_key,
            embedder_model,
        )));
    } else {
        let _ = (
            onnx_text_model,
            onnx_tokenizer,
            onnx_dylib,
            onnx_image_size,
            onnx_norm,
            onnx_max_tokens,
            onnx_threads,
        );
    }

    let (validated_ae, additional_called_aes) = if dimse_port.is_some() {
        let mut iter = dimse_ae_title
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let primary_raw = iter
            .next()
            .ok_or("DIMSE AE title (--dimse-ae-title / DIMSE_AE_TITLE) must not be empty")?;
        let primary = validate_ae_title(primary_raw)?;
        let mut additional = BTreeSet::new();
        for extra in iter {
            let clean = validate_ae_title(extra)?;
            if clean != primary {
                additional.insert(clean);
            }
        }
        (Some(primary), additional)
    } else {
        (None, BTreeSet::new())
    };

    let dimse_tls = match (dimse_tls_cert, dimse_tls_key, dimse_tls_client_ca) {
        (Some(cert_path), Some(key_path), client_ca_path) => {
            let cfg = DimseTlsConfig {
                cert_path,
                key_path,
                client_ca_path,
            };
            let _ = build_dimse_tls_acceptor(&cfg)?;
            Some(cfg)
        }
        (None, None, None) => None,
        (None, None, Some(_)) => {
            return Err(
                "--dimse-tls-client-ca requires --dimse-tls-cert and --dimse-tls-key".into(),
            );
        }
        _ => {
            return Err("--dimse-tls-cert and --dimse-tls-key must be specified together".into());
        }
    };

    let gateway_grpc_tls = match (
        gateway_grpc_tls_cert,
        gateway_grpc_tls_key,
        gateway_grpc_tls_client_ca,
    ) {
        (Some(cert_path), Some(key_path), client_ca_path) => {
            let cfg = DimseTlsConfig {
                cert_path,
                key_path,
                client_ca_path,
            };
            let _ = crate::dimse::build_tls_acceptor_with_alpn(&cfg, vec![b"h2".to_vec()])?;
            Some(cfg)
        }
        (None, None, None) => None,
        (None, None, Some(_)) => {
            return Err(
                "--gateway-grpc-tls-client-ca requires --gateway-grpc-tls-cert and --gateway-grpc-tls-key"
                    .into(),
            );
        }
        _ => {
            return Err(
                "--gateway-grpc-tls-cert and --gateway-grpc-tls-key must be specified together"
                    .into(),
            );
        }
    };

    let dimse_outbound_tls = match (
        dimse_tls_outbound_ca,
        dimse_tls_outbound_cert,
        dimse_tls_outbound_key,
    ) {
        (Some(ca_cert_path), client_cert_path, client_key_path) => {
            let probe = DimseTlsClientConfig {
                server_name: "localhost".to_string(),
                ca_cert_path: ca_cert_path.clone(),
                client_cert_path: client_cert_path.clone(),
                client_key_path: client_key_path.clone(),
            };
            let _ = build_dimse_tls_connector(&probe)?;
            Some(DimseOutboundTlsConfig {
                ca_cert_path,
                client_cert_path,
                client_key_path,
            })
        }
        (None, None, None) => None,
        (None, Some(_), _) | (None, _, Some(_)) => {
            return Err(
                "--dimse-tls-outbound-cert/--dimse-tls-outbound-key require --dimse-tls-outbound-ca"
                    .into(),
            );
        }
    };

    let has_static_tokens = api_token.is_some()
        || !read_tokens.is_empty()
        || !annotate_tokens.is_empty()
        || !admin_tokens.is_empty();
    validate_startup_security_policy(
        host,
        disable_static_tokens,
        has_static_tokens,
        deid.enabled,
        deid.uses_default_salt(),
    )
    .map_err(std::io::Error::other)?;

    if prefetch_auto {
        let Some(ref src_ae) = prefetch_source_ae else {
            return Err("--prefetch-auto requires --prefetch-source-ae (PREFETCH_SOURCE_AE)".into());
        };
        if !dimse_move_dests.contains_key(src_ae) {
            return Err(format!(
                "--prefetch-source-ae {src_ae:?} must be registered in --dimse-move-dest (DIMSE_MOVE_DESTINATIONS)"
            )
            .into());
        }
    }

    let oidc = oidc_issuer.map(|issuer| OidcConfig {
        issuer,
        audience: oidc_audience,
        jwks_url: oidc_jwks_url,
        role_claim: oidc_role_claim,
        default_role: oidc_default_role,
        jwks_cache_ttl_secs: oidc_jwks_ttl_secs,
        tenant_claim: oidc_tenant_claim,
        expected_tenant,
    });

    let normalized_webhook_events = if webhook_urls.is_empty() {
        Vec::new()
    } else {
        validate_webhook_events(&webhook_events)?
    };
    let mut webhooks_cfg = Vec::with_capacity(webhook_urls.len());
    for (idx, raw_url) in webhook_urls.iter().enumerate() {
        let valid_url = validate_webhook_url(raw_url)?;
        webhooks_cfg.push(WebhookTargetConfig {
            id: format!("wh-boot-{:02}", idx + 1),
            url: valid_url,
            secret: webhook_secret.clone(),
            events: normalized_webhook_events.clone(),
            max_retries: DEFAULT_WEBHOOK_MAX_RETRIES,
            timeout_ms: DEFAULT_WEBHOOK_TIMEOUT_MS,
        });
    }

    let allowed_calling_aes: Option<BTreeSet<String>> = if dimse_allowed_calling_raw.is_empty() {
        None
    } else {
        let mut set = BTreeSet::new();
        for raw in &dimse_allowed_calling_raw {
            set.insert(validate_ae_title(raw)?);
        }
        Some(set)
    };

    let state_dir = store
        .local_root_dir()
        .map(PathBuf::from)
        .or_else(|| spool_dir.clone());
    let peer_registry = Arc::new(
        crate::peers::GatewayPeerRegistry::new(
            dimse_move_dests.clone(),
            state_dir.as_deref().map(|p| p.join("gateway_peers.json")),
        )
        .map_err(|e| format!("failed to initialize gateway peer registry: {e}"))?,
    );
    let calling_ae_registry = Arc::new(
        crate::peers::CallingAeRegistry::new(
            allowed_calling_aes.clone().unwrap_or_default(),
            state_dir.as_deref().map(|p| p.join("calling_aes.json")),
        )
        .map_err(|e| format!("failed to initialize calling AE registry: {e}"))?,
    );
    let peer_policy_registry = Arc::new(
        crate::egress::PeerEgressPolicyRegistry::new(
            state_dir.as_deref().map(|p| p.join("peer_policies.json")),
        )
        .map_err(|e| format!("failed to initialize peer egress policy registry: {e}"))?,
    );

    let mut server_config = ServerConfig {
        api_token,
        read_tokens,
        annotate_tokens,
        admin_tokens,
        oidc,
        cors_origins,
        allow_directory_ingest,
        deid: deid.clone(),
        dimse_ae_title: validated_ae.clone(),
        dimse_port,
        dimse_strict_ae,
        dimse_tls_enabled: dimse_tls.is_some(),
        dimse_mtls_enabled: dimse_tls.as_ref().is_some_and(|t| t.client_ca_path.is_some()),
        dimse_outbound_tls: dimse_outbound_tls.clone(),
        gateway_grpc_tls,
        block_private_outbound,
        read_only,
        dimse_allowed_calling_aes: calling_ae_registry.list_all(),
        calling_ae_registry: Some(Arc::clone(&calling_ae_registry)),
        dimse_move_destinations: dimse_move_dests.clone(),
        peer_registry: Some(Arc::clone(&peer_registry)),
        peer_policy_registry: Some(Arc::clone(&peer_policy_registry)),
        outbound_queue: None,
        ingest_mode,
        audit_log_path,
        webhooks: webhooks_cfg,
        ups_auto_enqueue,
        ups_auto_label,
        ups_worklist_path,
        worklist: None,
        inference: crate::inference::InferenceConfig {
            remote_url: inference_url,
            remote_token: inference_token,
            timeout_secs: 30,
        },
        prefetch: PrefetchConfig {
            enabled: prefetch_auto,
            source_ae: prefetch_source_ae,
            move_destination_ae: prefetch_move_dest_ae,
            policy: PrefetchPolicy {
                max_priors: prefetch_max_priors,
                lookback_days: prefetch_lookback_days,
                match_modality: prefetch_match_modality,
                match_body_part: prefetch_match_body_part,
            },
        },
    };
    tracing::info!(
        auth_enabled = server_config.auth_enabled(),
        oidc_enabled = server_config.oidc.is_some(),
        rbac_enabled = server_config.rbac_enabled(),
        audit_sink_enabled = server_config.audit_log_path.is_some(),
        webhooks_configured = server_config.webhooks.len(),
        cors_allowlist_count = server_config.cors_origins.len(),
        allow_directory_ingest = server_config.allow_directory_ingest,
        deidentify_enabled = server_config.deid.enabled,
        deid_profile = server_config.deid.profile.as_str(),
        dimse_port = ?server_config.dimse_port,
        dimse_ae_title = ?server_config.dimse_ae_title,
        dimse_tls_enabled = server_config.dimse_tls_enabled,
        dimse_mtls_enabled = dimse_tls.as_ref().is_some_and(|t| t.client_ca_path.is_some()),
        "security and interop configuration initialized"
    );

    let store_arc = Arc::new(store);
    let metrics = Arc::new(AppMetrics::new());
    let shared_worklist = Arc::new(
        crate::ups::UpsWorklist::new(
            server_config.ups_worklist_path.clone(),
            server_config.ups_auto_enqueue,
            server_config.ups_auto_label.clone(),
            Arc::clone(&metrics),
        )
        .map_err(|e| format!("failed initializing shared UPS/MWL/MPPS worklist: {e}"))?,
    );
    server_config.worklist = Some(Arc::clone(&shared_worklist));
    let jobs = Arc::new(crate::jobs::JobManager::new());
    let audit = match &server_config.audit_log_path {
        Some(path) => Arc::new(
            AuditSink::open(path)?
                .with_stdout_json(audit_stdout_json)
                .with_max_bytes(audit_max_bytes),
        ),
        None => Arc::new(AuditSink::noop().with_stdout_json(audit_stdout_json)),
    };
    let webhooks = Arc::new(
        WebhookDispatcher::new_with_persistence(
            server_config.webhooks.clone(),
            state_dir.as_deref().map(|p| p.join("webhooks.json")),
            Arc::clone(&metrics),
        )
        .map_err(|e| format!("failed to initialize runtime webhook registry: {e}"))?,
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    let sig_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        #[cfg(unix)]
        let terminate = async {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sig.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();

        tokio::select! {
            _ = ctrl_c => {}
            _ = terminate => {}
        }
        tracing::info!("shutdown signal received; initiating graceful drain");
        let _ = sig_tx.send(true);
    });

    let active_spooler: Option<Arc<StudySpooler>> =
        if dimse_port.is_some() && (spool_dir.is_some() || ingest_mode != IngestMode::Lance) {
            let resolved_spool_dir = spool_dir.clone().unwrap_or_else(|| {
                if dataset_uri.contains("://") {
                    PathBuf::from("./tomo-spool")
                } else {
                    Path::new(&dataset_uri).join("spool")
                }
            });
            Some(StudySpooler::open(
                SpoolConfig {
                    spool_dir: resolved_spool_dir,
                    staging_uri: staging_uri.clone(),
                    staging_storage_options: storage_options,
                    ingest_mode,
                    grace_ms: spool_grace_ms,
                    idle_debounce_ms: spool_idle_ms,
                    max_study_wait_ms: spool_max_wait_ms,
                    scan_interval_ms: 100,
                    deid: deid.enabled.then(|| deid.clone()),
                    max_history_entries: spool_max_history_entries,
                    max_inflight_bytes: spool_max_inflight_bytes,
                },
                ingest_mode.writes_lance().then(|| Arc::clone(&store_arc)),
                Some(Arc::clone(&webhooks)),
                Some(Arc::clone(&metrics)),
            )?)
        } else {
            None
        };

    let dimse_handle = if let (Some(d_port), Some(ae)) = (dimse_port, validated_ae) {
        let d_addr = SocketAddr::new(dimse_host.unwrap_or(host), d_port);
        let d_listener = tokio::net::TcpListener::bind(d_addr).await?;
        let d_store = Arc::clone(&store_arc);
        let d_metrics = Arc::clone(&metrics);
        let d_shutdown = shutdown_rx.clone();
        let d_cfg = DimseConfig {
            ae_title: ae.clone(),
            additional_called_aes: additional_called_aes.clone(),
            strict_ae_title: dimse_strict_ae,
            allowed_calling_aes: allowed_calling_aes.clone(),
            calling_ae_registry: Some(Arc::clone(&calling_ae_registry)),
            deid,
            move_destinations: dimse_move_dests.clone(),
            tls: dimse_tls.clone(),
            outbound_tls: dimse_outbound_tls.clone(),
            webhooks: Some(Arc::clone(&webhooks)),
            ingest_mode,
            spooler: active_spooler.clone(),
            peer_registry: Some(Arc::clone(&peer_registry)),
            worklist: Some(Arc::clone(&shared_worklist)),
            ..DimseConfig::default()
        };
        let d_audit = Arc::clone(&audit);
        tracing::info!(
            addr = %d_addr,
            ae_title = %ae,
            strict_ae = dimse_strict_ae,
            allowed_calling_aes = allowed_calling_aes.as_ref().map_or(0, BTreeSet::len),
            ingest_mode = %ingest_mode,
            spool_enabled = d_cfg.spooler.is_some(),
            tls_enabled = d_cfg.tls.is_some(),
            mtls_enabled = d_cfg.tls.as_ref().is_some_and(|t| t.client_ca_path.is_some()),
            move_destinations = d_cfg.move_destinations.len(),
            "DIMSE C-ECHO/C-STORE/C-FIND/C-GET/C-MOVE SCP listening"
        );
        Some(tokio::spawn(async move {
            if let Err(err) = serve_dimse_scp_with_audit_and_shutdown(
                d_listener, d_store, d_cfg, d_metrics, d_audit, d_shutdown,
            )
            .await
            {
                tracing::error!(%err, "DIMSE SCP stopped with error");
            }
        }))
    } else {
        None
    };

    let addr = SocketAddr::new(host, port);
    let grpc_addr = gateway_grpc_port.map(|gp| SocketAddr::new(host, gp));
    let serve_res = crate::api::serve_with_gateway_services_and_grpc(
        addr,
        grpc_addr,
        store_arc,
        Some(static_dir),
        seed_on_start,
        server_config,
        metrics,
        jobs,
        audit,
        webhooks,
        active_spooler.clone(),
        shutdown_rx,
    )
    .await;

    let _ = shutdown_tx.send(true);
    if let Some(handle) = dimse_handle {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(12), handle).await;
    }
    if let Some(spooler) = active_spooler {
        if let Err(err) = spooler.shutdown().await {
            tracing::warn!(%err, "failed to flush spooler during shutdown");
        }
    }
    serve_res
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
struct OtelTracingGuard {
    provider: opentelemetry_sdk::trace::SdkTracerProvider,
}

#[cfg(feature = "otlp")]
impl Drop for OtelTracingGuard {
    fn drop(&mut self) {
        let _ = self.provider.shutdown();
    }
}

#[cfg(feature = "otlp")]
fn init_tracing(otlp_endpoint: Option<&str>) -> Result<Option<OtelTracingGuard>, String> {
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
struct OtelTracingGuard;

#[cfg(not(feature = "otlp"))]
fn init_tracing(_otlp_endpoint: Option<&str>) -> Result<Option<OtelTracingGuard>, String> {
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

#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub dataset_uri: String,
    pub audit_log_path: Option<PathBuf>,
    pub spool_dir: Option<PathBuf>,
    pub worklist_path: Option<PathBuf>,
    pub json: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DoctorLanceSummary {
    pub status: String,
    pub series_rows: u64,
    pub frames_rows: u64,
    pub series_version: Option<u64>,
    pub frames_version: Option<u64>,
    pub storage_version: Option<String>,
    pub blob_v2_kind: Option<String>,
    pub stale_series_embeddings: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DoctorAuditSummary {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub total_entries: usize,
    pub chain_valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DoctorRuntimeStateSummary {
    pub gateway_peers_status: String,
    pub gateway_peers_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_peers_error: Option<String>,
    pub saved_sql_status: String,
    pub saved_sql_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_sql_error: Option<String>,
    pub worklist_status: String,
    pub worklist_open_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worklist_error: Option<String>,
    #[serde(default)]
    pub webhooks_status: String,
    #[serde(default)]
    pub webhooks_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhooks_error: Option<String>,
    pub spool_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spool_dir: Option<String>,
    pub spool_wal_exists: bool,
    pub spool_wal_bytes: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub version: String,
    pub compiled_features: Vec<String>,
    pub cpu_threads: usize,
    pub dataset_uri: String,
    pub lance: DoctorLanceSummary,
    pub audit_chain: DoctorAuditSummary,
    pub runtime_state: DoctorRuntimeStateSummary,
}

fn print_doctor_usage() {
    println!(
        "Tomo v{} — Read-Only Offline Lakehouse Diagnostics\n\n\
         USAGE:\n  tomo doctor [OPTIONS]\n\n\
         OPTIONS:\n  \
           --dataset-uri <URI>        Local path or s3:// / gs:// / az:// Lance URI (default: ./data)\n  \
           --data-dir <PATH>          Alias for --dataset-uri\n  \
           --audit-log <PATH>         Audit NDJSON log path to verify (default: <data-dir>/audit.ndjson if present)\n  \
           --spool-dir <PATH>         WAL study spooler directory to inspect (default: <data-dir>/spool if present)\n  \
           --worklist-path <PATH>     UPS-RS worklist JSON path (default: <data-dir>/ups_worklist.json if present)\n  \
           --json                     Emit structured JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

pub async fn build_doctor_report(opts: &DoctorOptions) -> DoctorReport {
    let (storage_scheme, storage_options) = build_storage_options_from_env();
    let resolved_uri = translate_storage_uri(&opts.dataset_uri, &storage_scheme);
    let cpu_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let mut ok = true;
    let store_opt = match DicomLanceStore::from_uri(&resolved_uri) {
        Ok(st) => Some(st.with_storage_options(storage_options)),
        Err(err) => {
            return DoctorReport {
                ok: false,
                version: env!("CARGO_PKG_VERSION").to_string(),
                compiled_features: compiled_cargo_features(),
                cpu_threads,
                dataset_uri: resolved_uri,
                lance: DoctorLanceSummary {
                    status: "error".to_string(),
                    series_rows: 0,
                    frames_rows: 0,
                    series_version: None,
                    frames_version: None,
                    storage_version: None,
                    blob_v2_kind: None,
                    stale_series_embeddings: 0,
                    error: Some(err.to_string()),
                },
                audit_chain: DoctorAuditSummary {
                    status: "not_configured".to_string(),
                    path: opts.audit_log_path.as_ref().map(|p| p.display().to_string()),
                    total_entries: 0,
                    chain_valid: true,
                    error: None,
                },
                runtime_state: DoctorRuntimeStateSummary {
                    gateway_peers_status: "not_present".to_string(),
                    gateway_peers_count: 0,
                    gateway_peers_error: None,
                    saved_sql_status: "not_present".to_string(),
                    saved_sql_count: 0,
                    saved_sql_error: None,
                    worklist_status: "not_present".to_string(),
                    worklist_open_count: 0,
                    worklist_error: None,
                    webhooks_status: "not_present".to_string(),
                    webhooks_count: 0,
                    webhooks_error: None,
                    spool_status: "not_present".to_string(),
                    spool_dir: opts.spool_dir.as_ref().map(|p| p.display().to_string()),
                    spool_wal_exists: false,
                    spool_wal_bytes: 0,
                },
            };
        }
    };
    let store = store_opt.expect("store resolved");
    let local_root = store.local_root_dir().map(Path::to_path_buf);

    // Strictly read-only Lance inspection: never create missing local directories.
    let lance = if let Some(ref root) = local_root {
        let has_lance_dir = root.join("lance").exists();
        if !has_lance_dir {
            DoctorLanceSummary {
                status: "empty".to_string(),
                series_rows: 0,
                frames_rows: 0,
                series_version: None,
                frames_version: None,
                storage_version: None,
                blob_v2_kind: None,
                stale_series_embeddings: 0,
                error: None,
            }
        } else {
            match store.get_stats().await {
                Ok(stats) => {
                    let exists = stats.series_dataset.exists || stats.frames_dataset.exists;
                    DoctorLanceSummary {
                        status: if exists { "ok" } else { "empty" }.to_string(),
                        series_rows: stats.series_dataset.row_count as u64,
                        frames_rows: stats.frames_dataset.row_count as u64,
                        series_version: stats
                            .series_dataset
                            .exists
                            .then_some(stats.series_dataset.version),
                        frames_version: stats
                            .frames_dataset
                            .exists
                            .then_some(stats.frames_dataset.version),
                        storage_version: stats
                            .frames_dataset
                            .exists
                            .then(|| stats.frames_dataset.storage_version.clone()),
                        blob_v2_kind: stats.blob_v2_kind_sample,
                        stale_series_embeddings: stats.embedding_provenance.stale_series_count,
                        error: None,
                    }
                }
                Err(err) => {
                    ok = false;
                    DoctorLanceSummary {
                        status: "error".to_string(),
                        series_rows: 0,
                        frames_rows: 0,
                        series_version: None,
                        frames_version: None,
                        storage_version: None,
                        blob_v2_kind: None,
                        stale_series_embeddings: 0,
                        error: Some(err.to_string()),
                    }
                }
            }
        }
    } else {
        match store.get_stats().await {
            Ok(stats) => {
                let exists = stats.series_dataset.exists || stats.frames_dataset.exists;
                DoctorLanceSummary {
                    status: if exists { "ok" } else { "empty" }.to_string(),
                    series_rows: stats.series_dataset.row_count as u64,
                    frames_rows: stats.frames_dataset.row_count as u64,
                    series_version: stats
                        .series_dataset
                        .exists
                        .then_some(stats.series_dataset.version),
                    frames_version: stats
                        .frames_dataset
                        .exists
                        .then_some(stats.frames_dataset.version),
                    storage_version: stats
                        .frames_dataset
                        .exists
                        .then(|| stats.frames_dataset.storage_version.clone()),
                    blob_v2_kind: stats.blob_v2_kind_sample,
                    stale_series_embeddings: stats.embedding_provenance.stale_series_count,
                    error: None,
                }
            }
            Err(err) => {
                ok = false;
                DoctorLanceSummary {
                    status: "error".to_string(),
                    series_rows: 0,
                    frames_rows: 0,
                    series_version: None,
                    frames_version: None,
                    storage_version: None,
                    blob_v2_kind: None,
                    stale_series_embeddings: 0,
                    error: Some(err.to_string()),
                }
            }
        }
    };

    // Audit chain check (strictly read-only)
    let audit_candidate = opts
        .audit_log_path
        .clone()
        .or_else(|| local_root.as_ref().map(|r| r.join("audit.ndjson")));
    let audit_chain = match audit_candidate {
        Some(path) if path.exists() => match crate::audit::verify_audit_file(&path) {
            Ok(total_entries) => DoctorAuditSummary {
                status: "ok".to_string(),
                path: Some(path.display().to_string()),
                total_entries,
                chain_valid: true,
                error: None,
            },
            Err(err) => {
                ok = false;
                DoctorAuditSummary {
                    status: "error".to_string(),
                    path: Some(path.display().to_string()),
                    total_entries: 0,
                    chain_valid: false,
                    error: Some(err),
                }
            }
        },
        Some(path) => DoctorAuditSummary {
            status: "not_configured".to_string(),
            path: opts
                .audit_log_path
                .as_ref()
                .map(|_| path.display().to_string()),
            total_entries: 0,
            chain_valid: true,
            error: None,
        },
        None => DoctorAuditSummary {
            status: "not_configured".to_string(),
            path: None,
            total_entries: 0,
            chain_valid: true,
            error: None,
        },
    };

    // Runtime state JSON stores & spool dir (strictly read-only)
    let (gateway_peers_status, gateway_peers_count, gateway_peers_error) = match local_root
        .as_ref()
        .map(|r| r.join("gateway_peers.json"))
    {
        Some(p) if p.exists() => match crate::peers::GatewayPeerRegistry::new(
            std::collections::BTreeMap::new(),
            Some(p),
        ) {
            Ok(reg) => ("ok".to_string(), reg.list_ae_titles().len(), None),
            Err(err) => {
                ok = false;
                ("error".to_string(), 0, Some(err.to_string()))
            }
        },
        _ => ("not_present".to_string(), 0, None),
    };

    let (saved_sql_status, saved_sql_count, saved_sql_error) = match local_root
        .as_ref()
        .map(|r| r.join("saved_sql_queries.json"))
    {
        Some(p) if p.exists() => match crate::sql::SavedSqlStore::new(Some(p)) {
            Ok(st) => ("ok".to_string(), st.list().len(), None),
            Err(err) => {
                ok = false;
                ("error".to_string(), 0, Some(err.to_string()))
            }
        },
        _ => ("not_present".to_string(), 0, None),
    };

    let worklist_candidate = opts
        .worklist_path
        .clone()
        .or_else(|| local_root.as_ref().map(|r| r.join("ups_worklist.json")));
    let (worklist_status, worklist_open_count, worklist_error) = match worklist_candidate {
        Some(p) if p.exists() => match crate::ups::UpsWorklist::new(
            Some(p),
            false,
            "AI_TRIAGE".to_string(),
            Arc::new(AppMetrics::new()),
        ) {
            Ok(wl) => ("ok".to_string(), wl.open_count(), None),
            Err(err) => {
                ok = false;
                ("error".to_string(), 0, Some(err.to_string()))
            }
        },
        _ => ("not_present".to_string(), 0, None),
    };

    let (webhooks_status, webhooks_count, webhooks_error) = match local_root
        .as_ref()
        .map(|r| r.join("webhooks.json"))
    {
        Some(p) if p.exists() => match WebhookDispatcher::new_with_persistence(
            Vec::new(),
            Some(p),
            Arc::new(AppMetrics::new()),
        ) {
            Ok(wd) => ("ok".to_string(), wd.configured_count(), None),
            Err(err) => {
                ok = false;
                ("error".to_string(), 0, Some(err.to_string()))
            }
        },
        _ => ("not_present".to_string(), 0, None),
    };

    let spool_candidate = opts
        .spool_dir
        .clone()
        .or_else(|| local_root.as_ref().map(|r| r.join("spool")));
    let (spool_status, spool_dir_out, spool_wal_exists, spool_wal_bytes) = match spool_candidate {
        Some(dir) if dir.exists() => {
            let wal = dir.join("wal.ndjson");
            let (wal_exists, wal_bytes) = match std::fs::metadata(&wal) {
                Ok(meta) => (true, meta.len()),
                Err(_) => (false, 0),
            };
            (
                "ok".to_string(),
                Some(dir.display().to_string()),
                wal_exists,
                wal_bytes,
            )
        }
        Some(dir) => (
            "not_present".to_string(),
            opts.spool_dir.as_ref().map(|_| dir.display().to_string()),
            false,
            0,
        ),
        None => ("not_present".to_string(), None, false, 0),
    };

    DoctorReport {
        ok,
        version: env!("CARGO_PKG_VERSION").to_string(),
        compiled_features: compiled_cargo_features(),
        cpu_threads,
        dataset_uri: resolved_uri,
        lance,
        audit_chain,
        runtime_state: DoctorRuntimeStateSummary {
            gateway_peers_status,
            gateway_peers_count,
            gateway_peers_error,
            saved_sql_status,
            saved_sql_count,
            saved_sql_error,
            worklist_status,
            worklist_open_count,
            worklist_error,
            webhooks_status,
            webhooks_count,
            webhooks_error,
            spool_status,
            spool_dir: spool_dir_out,
            spool_wal_exists,
            spool_wal_bytes,
        },
    }
}

async fn run_doctor_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut opts = DoctorOptions {
        dataset_uri: default_dataset_uri(),
        audit_log_path: std::env::var("AUDIT_LOG_PATH")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from),
        spool_dir: std::env::var("SPOOL_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from),
        worklist_path: std::env::var("WORKLIST_PATH")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from),
        json: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_doctor_usage();
                return Ok(());
            }
            "--data-dir" | "--dataset-uri" => {
                i += 1;
                opts.dataset_uri = args
                    .get(i)
                    .ok_or("missing value after --data-dir / --dataset-uri")?
                    .clone();
            }
            "--audit-log" => {
                i += 1;
                opts.audit_log_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --audit-log")?,
                ));
            }
            "--spool-dir" => {
                i += 1;
                opts.spool_dir = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --spool-dir")?,
                ));
            }
            "--worklist-path" => {
                i += 1;
                opts.worklist_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --worklist-path")?,
                ));
            }
            "--json" => {
                opts.json = true;
            }
            other => {
                return Err(format!("unknown doctor option: {other}").into());
            }
        }
        i += 1;
    }

    let report = build_doctor_report(&opts).await;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "Tomo Doctor v{} ({} CPU threads, features: {})",
            report.version,
            report.cpu_threads,
            if report.compiled_features.is_empty() {
                "default".to_string()
            } else {
                report.compiled_features.join(",")
            }
        );
        println!("  status:         {}", if report.ok { "OK" } else { "ERROR" });
        println!("  dataset_uri:    {}", report.dataset_uri);
        println!(
            "  lance:          {} (series={} frames={} storage={} blob={})",
            report.lance.status,
            report.lance.series_rows,
            report.lance.frames_rows,
            report.lance.storage_version.as_deref().unwrap_or("-"),
            report.lance.blob_v2_kind.as_deref().unwrap_or("-")
        );
        if let Some(err) = &report.lance.error {
            println!("    error: {err}");
        }
        println!(
            "  audit_chain:    {} (entries={} valid={})",
            report.audit_chain.status,
            report.audit_chain.total_entries,
            report.audit_chain.chain_valid
        );
        if let Some(err) = &report.audit_chain.error {
            println!("    error: {err}");
        }
        println!(
            "  gateway_peers:  {} (count={})",
            report.runtime_state.gateway_peers_status, report.runtime_state.gateway_peers_count
        );
        if let Some(err) = &report.runtime_state.gateway_peers_error {
            println!("    error: {err}");
        }
        println!(
            "  saved_sql:      {} (count={})",
            report.runtime_state.saved_sql_status, report.runtime_state.saved_sql_count
        );
        if let Some(err) = &report.runtime_state.saved_sql_error {
            println!("    error: {err}");
        }
        println!(
            "  ups_worklist:   {} (open={})",
            report.runtime_state.worklist_status, report.runtime_state.worklist_open_count
        );
        if let Some(err) = &report.runtime_state.worklist_error {
            println!("    error: {err}");
        }
        println!(
            "  spool:          {} (wal_exists={} wal_bytes={})",
            report.runtime_state.spool_status,
            report.runtime_state.spool_wal_exists,
            report.runtime_state.spool_wal_bytes
        );
    }

    if report.ok {
        Ok(())
    } else {
        Err("tomo doctor detected one or more unhealthy checks".into())
    }
}

#[derive(Debug, Clone)]
pub struct EchoOptions {
    pub target: String,
    pub calling_ae: String,
    pub called_ae: String,
    pub ca_cert_path: Option<PathBuf>,
    pub client_cert_path: Option<PathBuf>,
    pub client_key_path: Option<PathBuf>,
    pub timeout_secs: u64,
    pub json: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EchoReport {
    pub ok: bool,
    pub target: String,
    pub calling_ae: String,
    pub called_ae: String,
    pub tls_enabled: bool,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimse_status: Option<u16>,
    pub detail: String,
}

fn print_echo_usage() {
    println!(
        "Tomo v{} — Pure-Rust DICOM C-ECHO Verification Utility\n\n\
         USAGE:\n  tomo echo [OPTIONS] <TARGET>\n\n\
         ARGS:\n  \
           <TARGET>                   host:port or tls://host:port[?sni=hostname]\n\n\
         OPTIONS:\n  \
           --calling-ae <AE>          Local calling AE title (default: TOMO_ECHO)\n  \
           --called-ae <AE>           Remote called AE title (default: TOMO)\n  \
           --ca-cert <PATH>           PEM CA bundle for DIMSE TLS / mTLS\n  \
           --client-cert <PATH>       PEM client certificate for mTLS\n  \
           --client-key <PATH>        PEM client private key for mTLS\n  \
           --timeout-secs <SECS>      Probe timeout in seconds, 1..=60 (default: 5)\n  \
           --json                     Emit structured JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

pub async fn run_echo_probe(opts: &EchoOptions) -> EchoReport {
    let started = std::time::Instant::now();
    let calling_ae = match validate_ae_title(&opts.calling_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return EchoReport {
                ok: false,
                target: opts.target.clone(),
                calling_ae: opts.calling_ae.clone(),
                called_ae: opts.called_ae.clone(),
                tls_enabled: opts.target.to_ascii_lowercase().starts_with("tls://"),
                latency_ms: started.elapsed().as_millis() as u64,
                dimse_status: None,
                detail: format!("invalid calling AE title: {err}"),
            };
        }
    };
    let called_ae = match validate_ae_title(&opts.called_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return EchoReport {
                ok: false,
                target: opts.target.clone(),
                calling_ae,
                called_ae: opts.called_ae.clone(),
                tls_enabled: opts.target.to_ascii_lowercase().starts_with("tls://"),
                latency_ms: started.elapsed().as_millis() as u64,
                dimse_status: None,
                detail: format!("invalid called AE title: {err}"),
            };
        }
    };
    let parsed = match crate::dimse::parse_move_destination_uri(&opts.target) {
        Ok(p) => p,
        Err(err) => {
            return EchoReport {
                ok: false,
                target: opts.target.clone(),
                calling_ae,
                called_ae,
                tls_enabled: opts.target.to_ascii_lowercase().starts_with("tls://"),
                latency_ms: started.elapsed().as_millis() as u64,
                dimse_status: None,
                detail: format!("invalid DIMSE target: {err}"),
            };
        }
    };
    let outbound_tls = match (
        opts.ca_cert_path.clone(),
        opts.client_cert_path.clone(),
        opts.client_key_path.clone(),
    ) {
        (Some(ca_cert_path), client_cert_path, client_key_path) => Some(DimseOutboundTlsConfig {
            ca_cert_path,
            client_cert_path,
            client_key_path,
        }),
        (None, Some(_), _) | (None, _, Some(_)) => {
            return EchoReport {
                ok: false,
                target: opts.target.trim().to_string(),
                calling_ae,
                called_ae,
                tls_enabled: parsed.use_tls,
                latency_ms: started.elapsed().as_millis() as u64,
                dimse_status: None,
                detail: "--client-cert and --client-key require --ca-cert".to_string(),
            };
        }
        (None, None, None) => None,
    };

    let timeout = std::time::Duration::from_secs(opts.timeout_secs.clamp(1, 60));
    let (ok, dimse_status, detail) =
        match tokio::time::timeout(timeout, tokio::net::lookup_host(parsed.address.as_str())).await
        {
            Ok(Ok(mut addrs)) => {
                if let Some(addr) = addrs.next() {
                    match tokio::time::timeout(
                        timeout,
                        crate::dimse::send_c_echo_to_resolved_target(
                            addr,
                            &parsed,
                            &calling_ae,
                            &called_ae,
                            outbound_tls.as_ref(),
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
                            (is_ok, Some(status), msg)
                        }
                        Ok(Err(err)) => (false, None, format!("C-ECHO failed: {err}")),
                        Err(_) => (
                            false,
                            None,
                            format!("C-ECHO timed out after {}s", timeout.as_secs()),
                        ),
                    }
                } else {
                    (
                        false,
                        None,
                        format!("no socket addresses resolved for {}", parsed.address),
                    )
                }
            }
            Ok(Err(err)) => (false, None, format!("DNS lookup failed: {err}")),
            Err(_) => (
                false,
                None,
                format!("DNS lookup timed out after {}s", timeout.as_secs()),
            ),
        };

    EchoReport {
        ok,
        target: opts.target.trim().to_string(),
        calling_ae,
        called_ae,
        tls_enabled: parsed.use_tls,
        latency_ms: started.elapsed().as_millis() as u64,
        dimse_status,
        detail,
    }
}

async fn run_echo_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut target: Option<String> = None;
    let mut opts = EchoOptions {
        target: String::new(),
        calling_ae: "TOMO_ECHO".to_string(),
        called_ae: "TOMO".to_string(),
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        timeout_secs: 5,
        json: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_echo_usage();
                return Ok(());
            }
            "--calling-ae" => {
                i += 1;
                opts.calling_ae = args
                    .get(i)
                    .ok_or("missing value after --calling-ae")?
                    .clone();
            }
            "--called-ae" => {
                i += 1;
                opts.called_ae = args
                    .get(i)
                    .ok_or("missing value after --called-ae")?
                    .clone();
            }
            "--ca-cert" => {
                i += 1;
                opts.ca_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --ca-cert")?,
                ));
            }
            "--client-cert" => {
                i += 1;
                opts.client_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-cert")?,
                ));
            }
            "--client-key" => {
                i += 1;
                opts.client_key_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-key")?,
                ));
            }
            "--timeout-secs" => {
                i += 1;
                opts.timeout_secs = args
                    .get(i)
                    .ok_or("missing value after --timeout-secs")?
                    .parse()?;
            }
            "--json" => {
                opts.json = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown echo option: {other}").into());
            }
            positional => {
                if target.is_some() {
                    return Err(
                        format!("unexpected extra positional argument: {positional}").into(),
                    );
                }
                target = Some(positional.to_string());
            }
        }
        i += 1;
    }

    let Some(t) = target else {
        print_echo_usage();
        return Err("missing <TARGET> (host:port or tls://host:port[?sni=host])".into());
    };
    opts.target = t;

    let report = run_echo_probe(&opts).await;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "C-ECHO {} -> {} ({}) [{}ms]: {}",
            report.calling_ae,
            report.called_ae,
            report.target,
            report.latency_ms,
            report.detail
        );
    }

    if report.ok {
        Ok(())
    } else {
        Err(report.detail.into())
    }
}

#[derive(Debug, Clone)]
pub struct SendOptions {
    pub target: String,
    pub paths: Vec<PathBuf>,
    pub calling_ae: String,
    pub called_ae: String,
    pub ca_cert_path: Option<PathBuf>,
    pub client_cert_path: Option<PathBuf>,
    pub client_key_path: Option<PathBuf>,
    pub bearer_token: Option<String>,
    pub batch_size: usize,
    pub timeout_secs: u64,
    pub json: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SendReport {
    pub ok: bool,
    pub protocol: String,
    pub target: String,
    pub tls_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calling_ae: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub called_ae: Option<String>,
    pub files_discovered: usize,
    pub files_sent: usize,
    pub files_failed: usize,
    pub bytes_sent: u64,
    pub batches: usize,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dimse_non_zero_statuses: Vec<u16>,
    pub detail: String,
}

fn collect_send_dir_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| format!("failed reading entry in {}: {e}", dir.display()))?;
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if p.is_dir() {
            collect_send_dir_recursive(&p, out)?;
        } else if p.is_file() {
            if name.eq_ignore_ascii_case("dicomdir") {
                continue;
            }
            let ext_ok = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| {
                    e.eq_ignore_ascii_case("dcm")
                        || e.eq_ignore_ascii_case("dicom")
                        || e.eq_ignore_ascii_case("ima")
                })
                .unwrap_or(true);
            if ext_ok {
                out.push(p);
            }
        }
    }
    Ok(())
}

/// Discovers DICOM files from explicit file paths and recursive directories in deterministic sorted order.
pub fn collect_send_dicom_paths(inputs: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    if inputs.is_empty() {
        return Err("at least one file or directory path is required".to_string());
    }
    let mut out = Vec::new();
    for p in inputs {
        if !p.exists() {
            return Err(format!("path does not exist: {}", p.display()));
        }
        if p.is_file() {
            out.push(p.clone());
        } else if p.is_dir() {
            collect_send_dir_recursive(p, &mut out)?;
        } else {
            return Err(format!("unsupported path type: {}", p.display()));
        }
    }
    out.sort();
    out.dedup();
    if out.is_empty() {
        return Err("no DICOM files found in provided path(s)".to_string());
    }
    Ok(out)
}

fn redact_stow_url_for_report(http_url: &str) -> String {
    match reqwest::Url::parse(http_url.trim()) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.to_string()
        }
        Err(_) => "<invalid-stow-url>".to_string(),
    }
}

fn sanitize_secret_text(text: String, secret: Option<&str>) -> String {
    if let Some(tok) = secret.map(str::trim).filter(|t| !t.is_empty()) {
        text.replace(tok, "[REDACTED]")
    } else {
        text
    }
}

fn print_send_usage() {
    println!(
        "Tomo v{} — Pure-Rust DICOM C-STORE & STOW-RS Push Utility\n\n\
         USAGE:\n  tomo send [OPTIONS] <TARGET> <PATH>...\n\n\
         ARGS:\n  \
           <TARGET>                   host:port, tls://host:port[?sni=host], stow://, stows://, http://, or https://\n  \
           <PATH>...                  One or more DICOM Part-10 files or directories (walked recursively)\n\n\
         OPTIONS:\n  \
           --calling-ae <AE>          Local calling AE title for DIMSE C-STORE (default: TOMO_SEND)\n  \
           --called-ae <AE>           Remote called AE title for DIMSE C-STORE (default: TOMO)\n  \
           --ca-cert <PATH>           PEM CA bundle for DIMSE TLS / mTLS\n  \
           --client-cert <PATH>       PEM client certificate for DIMSE mTLS\n  \
           --client-key <PATH>        PEM client private key for DIMSE mTLS\n  \
           --bearer-token <TOKEN>     Bearer token for STOW-RS (env: TOMO_BEARER_TOKEN)\n  \
           --batch-size <N>           Instances per batch/association, 1..=512 (default: 64)\n  \
           --timeout-secs <SECS>      Per-batch timeout in seconds, 1..=300 (default: 30)\n  \
           --json                     Emit structured JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

pub async fn run_send_push(opts: &SendOptions) -> SendReport {
    let started = std::time::Instant::now();
    let batch_size = opts.batch_size.clamp(1, 512);
    let timeout = std::time::Duration::from_secs(opts.timeout_secs.clamp(1, 300));
    let is_stow = crate::stow_client::is_stow_destination_uri(&opts.target);

    if is_stow {
        let parsed = match parse_stow_destination_uri(&opts.target) {
            Ok(p) => p,
            Err(err) => {
                return SendReport {
                    ok: false,
                    protocol: "stow-rs".to_string(),
                    target: redact_stow_url_for_report(&opts.target),
                    tls_enabled: opts.target.to_ascii_lowercase().starts_with("stows://")
                        || opts.target.to_ascii_lowercase().starts_with("https://"),
                    calling_ae: None,
                    called_ae: None,
                    files_discovered: 0,
                    files_sent: 0,
                    files_failed: 0,
                    bytes_sent: 0,
                    batches: 0,
                    latency_ms: started.elapsed().as_millis() as u64,
                    last_http_status: None,
                    dimse_non_zero_statuses: Vec::new(),
                    detail: sanitize_secret_text(
                        format!("invalid STOW-RS target: {err}"),
                        opts.bearer_token.as_deref(),
                    ),
                };
            }
        };
        let redacted_target = redact_stow_url_for_report(&parsed.http_url);
        let tls_enabled = parsed.http_url.starts_with("https://");

        let files = match collect_send_dicom_paths(&opts.paths) {
            Ok(f) => f,
            Err(err) => {
                return SendReport {
                    ok: false,
                    protocol: "stow-rs".to_string(),
                    target: redacted_target,
                    tls_enabled,
                    calling_ae: None,
                    called_ae: None,
                    files_discovered: 0,
                    files_sent: 0,
                    files_failed: 0,
                    bytes_sent: 0,
                    batches: 0,
                    latency_ms: started.elapsed().as_millis() as u64,
                    last_http_status: None,
                    dimse_non_zero_statuses: Vec::new(),
                    detail: err,
                };
            }
        };

        let files_discovered = files.len();
        let mut files_sent = 0usize;
        let mut files_failed = 0usize;
        let mut bytes_sent = 0u64;
        let mut batches = 0usize;
        let mut last_http_status = None;
        let mut ok = true;
        let mut detail = String::new();

        for chunk in files.chunks(batch_size) {
            let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(chunk.len());
            let mut batch_bytes = 0u64;
            let mut read_err: Option<String> = None;
            for path in chunk {
                match tokio::fs::read(path).await {
                    Ok(bytes) => {
                        batch_bytes = batch_bytes.saturating_add(bytes.len() as u64);
                        buffers.push(bytes);
                    }
                    Err(e) => {
                        read_err = Some(format!("failed reading {}: {e}", path.display()));
                        break;
                    }
                }
            }
            if let Some(err) = read_err {
                files_failed += chunk.len();
                ok = false;
                detail = err;
                break;
            }
            let refs: Vec<&[u8]> = buffers.iter().map(Vec::as_slice).collect();
            match crate::stow_client::send_stow_rs_part10_batch(
                &parsed.http_url,
                &refs,
                opts.bearer_token.as_deref(),
                timeout,
            )
            .await
            {
                Ok(res) => {
                    batches += 1;
                    files_sent += res.instances_sent;
                    bytes_sent = bytes_sent.saturating_add(batch_bytes);
                    last_http_status = Some(res.status_code);
                }
                Err(err) => {
                    files_failed += chunk.len();
                    ok = false;
                    detail = sanitize_secret_text(err, opts.bearer_token.as_deref());
                    break;
                }
            }
        }

        if ok {
            detail = format!(
                "STOW-RS success (HTTP {}, {files_sent}/{files_discovered} instances)",
                last_http_status.unwrap_or(200)
            );
        }

        return SendReport {
            ok,
            protocol: "stow-rs".to_string(),
            target: redacted_target,
            tls_enabled,
            calling_ae: None,
            called_ae: None,
            files_discovered,
            files_sent,
            files_failed,
            bytes_sent,
            batches,
            latency_ms: started.elapsed().as_millis() as u64,
            last_http_status,
            dimse_non_zero_statuses: Vec::new(),
            detail,
        };
    }

    // DIMSE C-STORE branch
    let tls_hint = opts.target.to_ascii_lowercase().starts_with("tls://");
    let calling_ae = match validate_ae_title(&opts.calling_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return SendReport {
                ok: false,
                protocol: "dimse".to_string(),
                target: opts.target.trim().to_string(),
                tls_enabled: tls_hint,
                calling_ae: Some(opts.calling_ae.clone()),
                called_ae: Some(opts.called_ae.clone()),
                files_discovered: 0,
                files_sent: 0,
                files_failed: 0,
                bytes_sent: 0,
                batches: 0,
                latency_ms: started.elapsed().as_millis() as u64,
                last_http_status: None,
                dimse_non_zero_statuses: Vec::new(),
                detail: format!("invalid calling AE title: {err}"),
            };
        }
    };
    let called_ae = match validate_ae_title(&opts.called_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return SendReport {
                ok: false,
                protocol: "dimse".to_string(),
                target: opts.target.trim().to_string(),
                tls_enabled: tls_hint,
                calling_ae: Some(calling_ae),
                called_ae: Some(opts.called_ae.clone()),
                files_discovered: 0,
                files_sent: 0,
                files_failed: 0,
                bytes_sent: 0,
                batches: 0,
                latency_ms: started.elapsed().as_millis() as u64,
                last_http_status: None,
                dimse_non_zero_statuses: Vec::new(),
                detail: format!("invalid called AE title: {err}"),
            };
        }
    };
    let parsed = match crate::dimse::parse_move_destination_uri(&opts.target) {
        Ok(p) => p,
        Err(err) => {
            return SendReport {
                ok: false,
                protocol: "dimse".to_string(),
                target: opts.target.trim().to_string(),
                tls_enabled: tls_hint,
                calling_ae: Some(calling_ae),
                called_ae: Some(called_ae),
                files_discovered: 0,
                files_sent: 0,
                files_failed: 0,
                bytes_sent: 0,
                batches: 0,
                latency_ms: started.elapsed().as_millis() as u64,
                last_http_status: None,
                dimse_non_zero_statuses: Vec::new(),
                detail: format!("invalid DIMSE target: {err}"),
            };
        }
    };
    let outbound_tls = match (
        opts.ca_cert_path.clone(),
        opts.client_cert_path.clone(),
        opts.client_key_path.clone(),
    ) {
        (Some(ca_cert_path), client_cert_path, client_key_path) => Some(DimseOutboundTlsConfig {
            ca_cert_path,
            client_cert_path,
            client_key_path,
        }),
        (None, Some(_), _) | (None, _, Some(_)) => {
            return SendReport {
                ok: false,
                protocol: "dimse".to_string(),
                target: opts.target.trim().to_string(),
                tls_enabled: parsed.use_tls,
                calling_ae: Some(calling_ae),
                called_ae: Some(called_ae),
                files_discovered: 0,
                files_sent: 0,
                files_failed: 0,
                bytes_sent: 0,
                batches: 0,
                latency_ms: started.elapsed().as_millis() as u64,
                last_http_status: None,
                dimse_non_zero_statuses: Vec::new(),
                detail: "--client-cert and --client-key require --ca-cert".to_string(),
            };
        }
        (None, None, None) => None,
    };
    let files = match collect_send_dicom_paths(&opts.paths) {
        Ok(f) => f,
        Err(err) => {
            return SendReport {
                ok: false,
                protocol: "dimse".to_string(),
                target: opts.target.trim().to_string(),
                tls_enabled: parsed.use_tls,
                calling_ae: Some(calling_ae),
                called_ae: Some(called_ae),
                files_discovered: 0,
                files_sent: 0,
                files_failed: 0,
                bytes_sent: 0,
                batches: 0,
                latency_ms: started.elapsed().as_millis() as u64,
                last_http_status: None,
                dimse_non_zero_statuses: Vec::new(),
                detail: err,
            };
        }
    };

    let files_discovered = files.len();
    let addr = match tokio::time::timeout(timeout, tokio::net::lookup_host(parsed.address.as_str()))
        .await
    {
        Ok(Ok(mut addrs)) => match addrs.next() {
            Some(a) => a,
            None => {
                return SendReport {
                    ok: false,
                    protocol: "dimse".to_string(),
                    target: opts.target.trim().to_string(),
                    tls_enabled: parsed.use_tls,
                    calling_ae: Some(calling_ae),
                    called_ae: Some(called_ae),
                    files_discovered,
                    files_sent: 0,
                    files_failed: files_discovered,
                    bytes_sent: 0,
                    batches: 0,
                    latency_ms: started.elapsed().as_millis() as u64,
                    last_http_status: None,
                    dimse_non_zero_statuses: Vec::new(),
                    detail: format!("no socket addresses resolved for {}", parsed.address),
                };
            }
        },
        Ok(Err(err)) => {
            return SendReport {
                ok: false,
                protocol: "dimse".to_string(),
                target: opts.target.trim().to_string(),
                tls_enabled: parsed.use_tls,
                calling_ae: Some(calling_ae),
                called_ae: Some(called_ae),
                files_discovered,
                files_sent: 0,
                files_failed: files_discovered,
                bytes_sent: 0,
                batches: 0,
                latency_ms: started.elapsed().as_millis() as u64,
                last_http_status: None,
                dimse_non_zero_statuses: Vec::new(),
                detail: format!("DNS lookup failed: {err}"),
            };
        }
        Err(_) => {
            return SendReport {
                ok: false,
                protocol: "dimse".to_string(),
                target: opts.target.trim().to_string(),
                tls_enabled: parsed.use_tls,
                calling_ae: Some(calling_ae),
                called_ae: Some(called_ae),
                files_discovered,
                files_sent: 0,
                files_failed: files_discovered,
                bytes_sent: 0,
                batches: 0,
                latency_ms: started.elapsed().as_millis() as u64,
                last_http_status: None,
                dimse_non_zero_statuses: Vec::new(),
                detail: format!("DNS lookup timed out after {}s", timeout.as_secs()),
            };
        }
    };

    let mut files_sent = 0usize;
    let mut files_failed = 0usize;
    let mut bytes_sent = 0u64;
    let mut batches = 0usize;
    let mut dimse_non_zero_statuses = Vec::new();
    let mut ok = true;
    let mut detail = String::new();

    for chunk in files.chunks(batch_size) {
        let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(chunk.len());
        let mut read_err: Option<String> = None;
        for path in chunk {
            match tokio::fs::read(path).await {
                Ok(bytes) => buffers.push(bytes),
                Err(e) => {
                    read_err = Some(format!("failed reading {}: {e}", path.display()));
                    break;
                }
            }
        }
        if let Some(err) = read_err {
            files_failed += chunk.len();
            ok = false;
            detail = err;
            break;
        }
        let refs: Vec<&[u8]> = buffers.iter().map(Vec::as_slice).collect();
        match tokio::time::timeout(
            timeout,
            crate::dimse::send_c_store_part10_batch_to_resolved_target(
                addr,
                &parsed,
                &calling_ae,
                &called_ae,
                &refs,
                outbound_tls.as_ref(),
            ),
        )
        .await
        {
            Ok(Ok(statuses)) => {
                batches += 1;
                for (idx, status) in statuses.into_iter().enumerate() {
                    if status == crate::dimse::DIMSE_STATUS_SUCCESS {
                        files_sent += 1;
                        if let Some(buf) = buffers.get(idx) {
                            bytes_sent = bytes_sent.saturating_add(buf.len() as u64);
                        }
                    } else {
                        files_failed += 1;
                        dimse_non_zero_statuses.push(status);
                        ok = false;
                    }
                }
            }
            Ok(Err(err)) => {
                files_failed += chunk.len();
                ok = false;
                detail = format!("C-STORE failed: {err}");
                break;
            }
            Err(_) => {
                files_failed += chunk.len();
                ok = false;
                detail = format!("C-STORE timed out after {}s", timeout.as_secs());
                break;
            }
        }
    }

    if ok {
        detail = format!("C-STORE success ({files_sent}/{files_discovered} instances)");
    } else if detail.is_empty() {
        detail = format!(
            "C-STORE completed with {files_failed} non-zero status response(s)"
        );
    }

    SendReport {
        ok,
        protocol: "dimse".to_string(),
        target: opts.target.trim().to_string(),
        tls_enabled: parsed.use_tls,
        calling_ae: Some(calling_ae),
        called_ae: Some(called_ae),
        files_discovered,
        files_sent,
        files_failed,
        bytes_sent,
        batches,
        latency_ms: started.elapsed().as_millis() as u64,
        last_http_status: None,
        dimse_non_zero_statuses,
        detail,
    }
}

async fn run_send_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut positionals: Vec<String> = Vec::new();
    let mut opts = SendOptions {
        target: String::new(),
        paths: Vec::new(),
        calling_ae: "TOMO_SEND".to_string(),
        called_ae: "TOMO".to_string(),
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        bearer_token: std::env::var("TOMO_BEARER_TOKEN")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        batch_size: 64,
        timeout_secs: 30,
        json: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_send_usage();
                return Ok(());
            }
            "--calling-ae" => {
                i += 1;
                opts.calling_ae = args
                    .get(i)
                    .ok_or("missing value after --calling-ae")?
                    .clone();
            }
            "--called-ae" => {
                i += 1;
                opts.called_ae = args
                    .get(i)
                    .ok_or("missing value after --called-ae")?
                    .clone();
            }
            "--ca-cert" => {
                i += 1;
                opts.ca_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --ca-cert")?,
                ));
            }
            "--client-cert" => {
                i += 1;
                opts.client_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-cert")?,
                ));
            }
            "--client-key" => {
                i += 1;
                opts.client_key_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-key")?,
                ));
            }
            "--bearer-token" => {
                i += 1;
                opts.bearer_token = Some(
                    args.get(i)
                        .ok_or("missing value after --bearer-token")?
                        .clone(),
                );
            }
            "--batch-size" => {
                i += 1;
                opts.batch_size = args
                    .get(i)
                    .ok_or("missing value after --batch-size")?
                    .parse()?;
            }
            "--timeout-secs" => {
                i += 1;
                opts.timeout_secs = args
                    .get(i)
                    .ok_or("missing value after --timeout-secs")?
                    .parse()?;
            }
            "--json" => {
                opts.json = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown send option: {other}").into());
            }
            positional => {
                positionals.push(positional.to_string());
            }
        }
        i += 1;
    }

    if positionals.len() < 2 {
        print_send_usage();
        return Err("missing <TARGET> and/or <PATH>... arguments".into());
    }
    opts.target = positionals.remove(0);
    opts.paths = positionals.into_iter().map(PathBuf::from).collect();

    let report = run_send_push(&opts).await;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "SEND [{}] -> {}: {}/{} files ({} bytes, {} batch(es)) [{}ms]: {}",
            report.protocol,
            report.target,
            report.files_sent,
            report.files_discovered,
            report.bytes_sent,
            report.batches,
            report.latency_ms,
            report.detail
        );
    }

    if report.ok {
        Ok(())
    } else {
        Err(report.detail.into())
    }
}

#[derive(Debug, Clone)]
pub struct DeidCliOptions {
    pub paths: Vec<PathBuf>,
    pub output_dir: Option<PathBuf>,
    pub profile: DeidProfile,
    pub policy_path: Option<PathBuf>,
    pub salt: Option<String>,
    pub uid_root: Option<String>,
    pub allow_default_salt: bool,
    pub dry_run: bool,
    pub json: bool,
    pub mask_pixel_rects: Vec<PixelMaskRect>,
    pub auto_mask_burned_in_banner_pct: Option<u8>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeidCliReport {
    pub ok: bool,
    pub profile: String,
    pub date_strategy: String,
    pub deidentification_method: String,
    pub dry_run: bool,
    pub uses_default_salt: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    pub files_discovered: usize,
    pub files_processed: usize,
    pub files_failed: usize,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub latency_ms: u64,
    pub detail: String,
}

fn resolve_abs_normalized_path(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("failed reading current working directory: {e}"))?
            .join(path)
    };

    let mut cur = abs.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }

    let mut base = if cur.exists() {
        std::fs::canonicalize(cur)
            .map_err(|e| format!("failed resolving path {}: {e}", cur.display()))?
    } else {
        cur.to_path_buf()
    };

    for comp in suffix.into_iter().rev() {
        if comp == "." {
            continue;
        } else if comp == ".." {
            base.pop();
        } else {
            base.push(comp);
        }
    }
    Ok(base)
}

fn ensure_output_disjoint_from_inputs(output_dir: &Path, inputs: &[PathBuf]) -> Result<(), String> {
    let out_abs = resolve_abs_normalized_path(output_dir)?;
    for input in inputs {
        let inp_abs = resolve_abs_normalized_path(input)?;
        if out_abs == inp_abs || out_abs.starts_with(&inp_abs) || inp_abs.starts_with(&out_abs) {
            return Err(
                "--output directory must not equal, be inside, or contain any input path"
                    .to_string(),
            );
        }
    }
    Ok(())
}

fn sanitize_uid_path_component(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." || cleaned.contains("..") {
        fallback.to_string()
    } else {
        cleaned
    }
}

fn build_deid_cli_config(opts: &DeidCliOptions) -> Result<DeidConfig, String> {
    let mut cfg = DeidConfig {
        enabled: true,
        ..DeidConfig::default()
    }
    .with_profile(opts.profile);

    if let Some(salt) = opts.salt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cfg.salt = salt.to_string();
    }
    if let Some(uid_root) = opts
        .uid_root
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cfg.uid_root = uid_root.to_string();
    }
    if let Some(ref policy_path) = opts.policy_path {
        let policy = DeidPolicyFile::load_from_path(policy_path)?;
        policy.apply_to_config(&mut cfg)?;
    }
    for rect in &opts.mask_pixel_rects {
        rect.validate()?;
        if !cfg.mask_pixel_rects.contains(rect) {
            cfg.mask_pixel_rects.push(*rect);
        }
    }
    if let Some(pct) = opts.auto_mask_burned_in_banner_pct {
        if !(1..=50).contains(&pct) {
            return Err(format!(
                "invalid --mask-burned-in-pct {pct}; expected 1..=50"
            ));
        }
        cfg.auto_mask_burned_in_banner_pct = Some(pct);
    }
    if cfg.uses_default_salt() && !opts.allow_default_salt {
        return Err(
            "refusing to de-identify with the built-in default salt; pass --salt <SECRET>, set DEID_SALT, or pass --allow-default-salt for non-production testing"
                .to_string(),
        );
    }
    Ok(cfg)
}

/// Executes offline HIPAA / DICOM PS3.15 de-identification with zero PHI or salt leakage.
pub fn run_deid_offline(opts: &DeidCliOptions) -> DeidCliReport {
    let started = std::time::Instant::now();
    let cfg = match build_deid_cli_config(opts) {
        Ok(c) => c,
        Err(err) => {
            return DeidCliReport {
                ok: false,
                profile: opts.profile.as_str().to_string(),
                date_strategy: opts
                    .profile
                    .default_date_strategy(true)
                    .as_str()
                    .to_string(),
                deidentification_method: opts.profile.method_label().to_string(),
                dry_run: opts.dry_run,
                uses_default_salt: DeidConfig {
                    salt: opts.salt.clone().unwrap_or_default(),
                    ..DeidConfig::default()
                }
                .uses_default_salt(),
                output_dir: opts.output_dir.as_ref().map(|p| p.display().to_string()),
                files_discovered: 0,
                files_processed: 0,
                files_failed: 0,
                bytes_read: 0,
                bytes_written: 0,
                latency_ms: started.elapsed().as_millis() as u64,
                detail: sanitize_secret_text(err, opts.salt.as_deref()),
            };
        }
    };

    let make_err_report = |detail: String| DeidCliReport {
        ok: false,
        profile: cfg.profile.as_str().to_string(),
        date_strategy: cfg.date_strategy.as_str().to_string(),
        deidentification_method: cfg.profile.method_label().to_string(),
        dry_run: opts.dry_run,
        uses_default_salt: cfg.uses_default_salt(),
        output_dir: opts.output_dir.as_ref().map(|p| p.display().to_string()),
        files_discovered: 0,
        files_processed: 0,
        files_failed: 0,
        bytes_read: 0,
        bytes_written: 0,
        latency_ms: started.elapsed().as_millis() as u64,
        detail: sanitize_secret_text(detail, Some(&cfg.salt)),
    };

    if !opts.dry_run && opts.output_dir.is_none() {
        return make_err_report(
            "missing required --output <DIR> (or pass --dry-run)".to_string(),
        );
    }

    let files = match collect_send_dicom_paths(&opts.paths) {
        Ok(f) => f,
        Err(err) => return make_err_report(err),
    };

    if let Some(ref out_dir) = opts.output_dir {
        if let Err(err) = ensure_output_disjoint_from_inputs(out_dir, &opts.paths) {
            return make_err_report(err);
        }
    }

    let files_discovered = files.len();
    let mut files_processed = 0usize;
    let mut files_failed = 0usize;
    let mut bytes_read = 0u64;
    let mut bytes_written = 0u64;
    let mut first_error: Option<String> = None;

    for (idx, path) in files.iter().enumerate() {
        let raw_bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                files_failed += 1;
                if first_error.is_none() {
                    first_error = Some(format!("failed reading input file #{}: {e}", idx + 1));
                }
                continue;
            }
        };
        bytes_read = bytes_read.saturating_add(raw_bytes.len() as u64);

        let mut file_obj = match dicom_object::from_reader(std::io::Cursor::new(&raw_bytes)) {
            Ok(obj) => obj,
            Err(e) => {
                files_failed += 1;
                if first_error.is_none() {
                    first_error = Some(format!("failed parsing DICOM file #{}: {e}", idx + 1));
                }
                continue;
            }
        };

        cfg.deidentify_file_object(&mut file_obj);

        let mut out_bytes = Vec::new();
        if let Err(e) = file_obj.write_all(&mut out_bytes) {
            files_failed += 1;
            if first_error.is_none() {
                first_error = Some(format!("failed encoding DICOM file #{}: {e}", idx + 1));
            }
            continue;
        }

        if !opts.dry_run {
            let out_dir = opts.output_dir.as_ref().expect("validated non-empty output_dir");
            let study_raw = file_obj
                .element(dicom_dictionary_std::tags::STUDY_INSTANCE_UID)
                .ok()
                .and_then(|e| e.to_str().ok())
                .map(|s| s.into_owned())
                .unwrap_or_default();
            let series_raw = file_obj
                .element(dicom_dictionary_std::tags::SERIES_INSTANCE_UID)
                .ok()
                .and_then(|e| e.to_str().ok())
                .map(|s| s.into_owned())
                .unwrap_or_default();
            let sop_raw = file_obj
                .element(dicom_dictionary_std::tags::SOP_INSTANCE_UID)
                .ok()
                .and_then(|e| e.to_str().ok())
                .map(|s| s.into_owned())
                .unwrap_or_default();

            let study_seg = sanitize_uid_path_component(&study_raw, "unknown_study");
            let series_seg = sanitize_uid_path_component(&series_raw, "unknown_series");
            let fallback_sop = format!("instance_{idx:06}");
            let sop_seg = sanitize_uid_path_component(&sop_raw, &fallback_sop);

            let dest_dir = out_dir.join(study_seg).join(series_seg);
            if let Err(e) = std::fs::create_dir_all(&dest_dir) {
                files_failed += 1;
                if first_error.is_none() {
                    first_error = Some(format!("failed creating output directory: {e}"));
                }
                continue;
            }
            let dest_file = dest_dir.join(format!("{sop_seg}.dcm"));
            if let Err(e) = std::fs::write(&dest_file, &out_bytes) {
                files_failed += 1;
                if first_error.is_none() {
                    first_error = Some(format!("failed writing de-identified file #{}: {e}", idx + 1));
                }
                continue;
            }
            bytes_written = bytes_written.saturating_add(out_bytes.len() as u64);
        }

        files_processed += 1;
    }

    let ok = files_failed == 0 && files_processed > 0;
    let detail = if ok {
        if opts.dry_run {
            format!(
                "dry-run de-identification succeeded ({files_processed}/{files_discovered} instances validated)"
            )
        } else {
            format!(
                "de-identified {files_processed}/{files_discovered} instances ({bytes_written} bytes written)"
            )
        }
    } else {
        sanitize_secret_text(
            first_error.unwrap_or_else(|| {
                format!("de-identification failed for {files_failed}/{files_discovered} instances")
            }),
            Some(&cfg.salt),
        )
    };

    DeidCliReport {
        ok,
        profile: cfg.profile.as_str().to_string(),
        date_strategy: cfg.date_strategy.as_str().to_string(),
        deidentification_method: cfg.profile.method_label().to_string(),
        dry_run: opts.dry_run,
        uses_default_salt: cfg.uses_default_salt(),
        output_dir: opts.output_dir.as_ref().map(|p| p.display().to_string()),
        files_discovered,
        files_processed,
        files_failed,
        bytes_read,
        bytes_written,
        latency_ms: started.elapsed().as_millis() as u64,
        detail,
    }
}

fn print_deid_usage() {
    println!(
        "Tomo v{} — Offline HIPAA / DICOM PS3.15 De-Identification CLI\n\n\
         USAGE:\n  tomo deid [OPTIONS] <PATH>...\n\n\
         ARGS:\n  \
           <PATH>...                  One or more DICOM Part-10 files or directories (walked recursively)\n\n\
         OPTIONS:\n  \
           -o, --output <DIR>         Output directory for de-identified DICOMs (required unless --dry-run)\n  \
           --profile <NAME>           basic | retain_longitudinal_dates | retain_safe_private | research_custom (default: basic)\n  \
           --policy <PATH>            Optional JSON de-ID policy file (alias: --deid-policy)\n  \
           --salt <SECRET>            Secret salt for deterministic UID/date pseudonymization (env: DEID_SALT)\n  \
           --uid-root <ROOT>          Custom remapped UID root (env: DEID_UID_ROOT)\n  \
           --allow-default-salt       Allow built-in default salt for non-production tests/demos\n  \
           --mask-rect <X,Y,W,H>      Opt-in pixel PHI redaction rectangle (alias: --deid-mask-rect; repeatable)\n  \
           --mask-burned-in-pct <P>   Opt-in top/bottom banner redaction percent 1..=50 (alias: --deid-mask-burned-in-pct)\n  \
           --dry-run                  Parse and de-identify in memory without writing any files\n  \
           --json                     Emit structured zero-PHI JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

async fn run_deid_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut opts = DeidCliOptions {
        paths: Vec::new(),
        output_dir: None,
        profile: DeidProfile::Basic,
        policy_path: None,
        salt: std::env::var("DEID_SALT")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        uid_root: std::env::var("DEID_UID_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        allow_default_salt: false,
        dry_run: false,
        json: false,
        mask_pixel_rects: Vec::new(),
        auto_mask_burned_in_banner_pct: std::env::var("DEID_MASK_BURNED_IN_PCT")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(|v| v.parse::<u8>())
            .transpose()
            .map_err(|e| format!("invalid DEID_MASK_BURNED_IN_PCT: {e}"))?,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_deid_usage();
                return Ok(());
            }
            "-o" | "--output" => {
                i += 1;
                opts.output_dir = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after -o / --output")?,
                ));
            }
            "--profile" => {
                i += 1;
                let raw = args.get(i).ok_or("missing value after --profile")?;
                opts.profile = DeidProfile::parse(raw)?;
            }
            "--policy" | "--deid-policy" => {
                i += 1;
                opts.policy_path = Some(PathBuf::from(
                    args.get(i)
                        .ok_or("missing value after --policy / --deid-policy")?,
                ));
            }
            "--salt" => {
                i += 1;
                opts.salt = Some(args.get(i).ok_or("missing value after --salt")?.clone());
            }
            "--uid-root" => {
                i += 1;
                opts.uid_root = Some(
                    args.get(i)
                        .ok_or("missing value after --uid-root")?
                        .clone(),
                );
            }
            "--allow-default-salt" => {
                opts.allow_default_salt = true;
            }
            "--mask-rect" | "--deid-mask-rect" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or("missing value after --mask-rect / --deid-mask-rect")?;
                opts.mask_pixel_rects.push(parse_pixel_mask_rect(raw)?);
            }
            "--mask-burned-in-pct" | "--deid-mask-burned-in-pct" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or("missing value after --mask-burned-in-pct / --deid-mask-burned-in-pct")?;
                opts.auto_mask_burned_in_banner_pct = Some(raw.trim().parse::<u8>()?);
            }
            "--dry-run" => {
                opts.dry_run = true;
            }
            "--json" => {
                opts.json = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown deid option: {other}").into());
            }
            positional => {
                opts.paths.push(PathBuf::from(positional));
            }
        }
        i += 1;
    }

    if opts.paths.is_empty() {
        print_deid_usage();
        return Err("missing <PATH>... arguments".into());
    }

    let emit_json = opts.json;
    let report = tokio::task::spawn_blocking(move || run_deid_offline(&opts)).await?;
    if emit_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "DEID [{}|{}] {}/{} files ({} bytes written, dry_run={}) [{}ms]: {}",
            report.profile,
            report.date_strategy,
            report.files_processed,
            report.files_discovered,
            report.bytes_written,
            report.dry_run,
            report.latency_ms,
            report.detail
        );
    }

    if report.ok {
        Ok(())
    } else {
        Err(report.detail.into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum FindLevel {
    Patient,
    Study,
    Series,
    Image,
}

impl FindLevel {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "patient" => Ok(Self::Patient),
            "study" => Ok(Self::Study),
            "series" => Ok(Self::Series),
            "image" | "instance" => Ok(Self::Image),
            other => Err(format!(
                "unsupported query level {other:?}; expected patient, study, series, or image"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Patient => "PATIENT",
            Self::Study => "STUDY",
            Self::Series => "SERIES",
            Self::Image => "IMAGE",
        }
    }

    pub fn sop_class_uid(self) -> &'static str {
        match self {
            Self::Patient => crate::dimse::PATIENT_ROOT_QR_FIND_UID,
            Self::Study | Self::Series | Self::Image => crate::dimse::STUDY_ROOT_QR_FIND_UID,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FindOptions {
    pub target: String,
    pub calling_ae: String,
    pub called_ae: String,
    pub level: FindLevel,
    pub patient_id: Option<String>,
    pub patient_name: Option<String>,
    pub accession_number: Option<String>,
    pub study_uid: Option<String>,
    pub series_uid: Option<String>,
    pub sop_uid: Option<String>,
    pub study_date: Option<String>,
    pub modality: Option<String>,
    pub study_description: Option<String>,
    pub series_description: Option<String>,
    pub body_part: Option<String>,
    pub ca_cert_path: Option<PathBuf>,
    pub client_cert_path: Option<PathBuf>,
    pub client_key_path: Option<PathBuf>,
    pub timeout_secs: u64,
    pub limit: Option<usize>,
    pub redact_phi: bool,
    pub json: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct FindMatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_retrieve_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieve_ae_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patient_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patient_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accession_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_instance_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modalities_in_study: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_instance_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_part_examined: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sop_instance_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sop_class_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_patient_related_studies: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_study_related_series: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_study_related_instances: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_series_related_instances: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FindReport {
    pub ok: bool,
    pub target: String,
    pub calling_ae: String,
    pub called_ae: String,
    pub level: String,
    pub tls_enabled: bool,
    pub phi_redacted: bool,
    pub total_matches: usize,
    pub returned_matches: usize,
    pub truncated: bool,
    pub latency_ms: u64,
    pub matches: Vec<FindMatch>,
    pub detail: String,
}

fn put_cfind_key(
    obj: &mut dicom_object::InMemDicomObject,
    tag: dicom_core::Tag,
    vr: dicom_core::VR,
    val: Option<&str>,
) {
    let s = val.map(str::trim).unwrap_or("");
    obj.put_element(dicom_core::DataElement::new(
        tag,
        vr,
        dicom_core::PrimitiveValue::from(s),
    ));
}

fn extract_cfind_str(
    obj: &dicom_object::InMemDicomObject,
    tag: dicom_core::Tag,
) -> Option<String> {
    let elem = obj.element_opt(tag).ok()??;
    let s = match elem.value().primitive() {
        Some(dicom_core::PrimitiveValue::Strs(vals)) => vals
            .iter()
            .map(|v| v.trim().trim_end_matches('\0').trim())
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>()
            .join("\\"),
        _ => elem
            .to_str()
            .map(|v| v.trim().trim_end_matches('\0').trim().to_string())
            .unwrap_or_default(),
    };
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn extract_cfind_u32(
    obj: &dicom_object::InMemDicomObject,
    tag: dicom_core::Tag,
) -> Option<u32> {
    extract_cfind_str(obj, tag)?.parse::<u32>().ok()
}

/// Builds a DICOM `C-FIND` identifier dataset for the requested query/retrieve level.
pub fn build_cli_cfind_query(opts: &FindOptions) -> dicom_object::InMemDicomObject {
    use dicom_core::VR;
    use dicom_dictionary_std::tags;

    let mut obj = dicom_object::InMemDicomObject::new_empty();
    put_cfind_key(&mut obj, tags::QUERY_RETRIEVE_LEVEL, VR::CS, Some(opts.level.as_str()));

    match opts.level {
        FindLevel::Patient => {
            put_cfind_key(&mut obj, tags::PATIENT_ID, VR::LO, opts.patient_id.as_deref());
            put_cfind_key(&mut obj, tags::PATIENT_NAME, VR::PN, opts.patient_name.as_deref());
        }
        FindLevel::Study => {
            put_cfind_key(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, opts.study_uid.as_deref());
            put_cfind_key(&mut obj, tags::PATIENT_ID, VR::LO, opts.patient_id.as_deref());
            put_cfind_key(&mut obj, tags::PATIENT_NAME, VR::PN, opts.patient_name.as_deref());
            put_cfind_key(&mut obj, tags::ACCESSION_NUMBER, VR::SH, opts.accession_number.as_deref());
            put_cfind_key(&mut obj, tags::STUDY_DATE, VR::DA, opts.study_date.as_deref());
            put_cfind_key(&mut obj, tags::STUDY_DESCRIPTION, VR::LO, opts.study_description.as_deref());
            put_cfind_key(&mut obj, tags::MODALITIES_IN_STUDY, VR::CS, opts.modality.as_deref());
            put_cfind_key(&mut obj, tags::BODY_PART_EXAMINED, VR::CS, opts.body_part.as_deref());
        }
        FindLevel::Series => {
            put_cfind_key(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, opts.study_uid.as_deref());
            put_cfind_key(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, opts.series_uid.as_deref());
            put_cfind_key(&mut obj, tags::MODALITY, VR::CS, opts.modality.as_deref());
            put_cfind_key(&mut obj, tags::SERIES_NUMBER, VR::IS, None);
            put_cfind_key(&mut obj, tags::SERIES_DESCRIPTION, VR::LO, opts.series_description.as_deref());
            put_cfind_key(&mut obj, tags::BODY_PART_EXAMINED, VR::CS, opts.body_part.as_deref());
            put_cfind_key(&mut obj, tags::PATIENT_ID, VR::LO, opts.patient_id.as_deref());
        }
        FindLevel::Image => {
            put_cfind_key(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, opts.study_uid.as_deref());
            put_cfind_key(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, opts.series_uid.as_deref());
            put_cfind_key(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, opts.sop_uid.as_deref());
            put_cfind_key(&mut obj, tags::SOP_CLASS_UID, VR::UI, None);
            put_cfind_key(&mut obj, tags::INSTANCE_NUMBER, VR::IS, None);
            put_cfind_key(&mut obj, tags::MODALITY, VR::CS, opts.modality.as_deref());
        }
    }

    obj
}

/// Converts a DICOM `C-FIND` response dataset into a structured [`FindMatch`], optionally redacting PHI.
pub fn find_match_from_dataset(
    obj: &dicom_object::InMemDicomObject,
    redact_phi: bool,
) -> FindMatch {
    use dicom_dictionary_std::tags;

    FindMatch {
        query_retrieve_level: extract_cfind_str(obj, tags::QUERY_RETRIEVE_LEVEL),
        retrieve_ae_title: extract_cfind_str(obj, tags::RETRIEVE_AE_TITLE),
        patient_id: if redact_phi {
            None
        } else {
            extract_cfind_str(obj, tags::PATIENT_ID)
        },
        patient_name: if redact_phi {
            None
        } else {
            extract_cfind_str(obj, tags::PATIENT_NAME)
        },
        accession_number: if redact_phi {
            None
        } else {
            extract_cfind_str(obj, tags::ACCESSION_NUMBER)
        },
        study_instance_uid: extract_cfind_str(obj, tags::STUDY_INSTANCE_UID),
        study_date: extract_cfind_str(obj, tags::STUDY_DATE),
        study_description: extract_cfind_str(obj, tags::STUDY_DESCRIPTION),
        modalities_in_study: extract_cfind_str(obj, tags::MODALITIES_IN_STUDY),
        series_instance_uid: extract_cfind_str(obj, tags::SERIES_INSTANCE_UID),
        modality: extract_cfind_str(obj, tags::MODALITY),
        series_number: extract_cfind_str(obj, tags::SERIES_NUMBER),
        series_description: extract_cfind_str(obj, tags::SERIES_DESCRIPTION),
        body_part_examined: extract_cfind_str(obj, tags::BODY_PART_EXAMINED),
        sop_instance_uid: extract_cfind_str(obj, tags::SOP_INSTANCE_UID),
        sop_class_uid: extract_cfind_str(obj, tags::SOP_CLASS_UID),
        instance_number: extract_cfind_str(obj, tags::INSTANCE_NUMBER),
        number_of_patient_related_studies: extract_cfind_u32(
            obj,
            tags::NUMBER_OF_PATIENT_RELATED_STUDIES,
        ),
        number_of_study_related_series: extract_cfind_u32(
            obj,
            tags::NUMBER_OF_STUDY_RELATED_SERIES,
        ),
        number_of_study_related_instances: extract_cfind_u32(
            obj,
            tags::NUMBER_OF_STUDY_RELATED_INSTANCES,
        ),
        number_of_series_related_instances: extract_cfind_u32(
            obj,
            tags::NUMBER_OF_SERIES_RELATED_INSTANCES,
        ),
    }
}

/// Executes a pure-Rust DICOM `C-FIND` query over plain TCP, TLS, or mTLS.
pub async fn run_find_query(opts: &FindOptions) -> FindReport {
    let started = std::time::Instant::now();
    let tls_hint = opts.target.to_ascii_lowercase().starts_with("tls://");
    let make_err = |calling_ae: String, called_ae: String, tls_enabled: bool, detail: String| {
        FindReport {
            ok: false,
            target: opts.target.trim().to_string(),
            calling_ae,
            called_ae,
            level: opts.level.as_str().to_string(),
            tls_enabled,
            phi_redacted: opts.redact_phi,
            total_matches: 0,
            returned_matches: 0,
            truncated: false,
            latency_ms: started.elapsed().as_millis() as u64,
            matches: Vec::new(),
            detail,
        }
    };

    let calling_ae = match validate_ae_title(&opts.calling_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return make_err(
                opts.calling_ae.clone(),
                opts.called_ae.clone(),
                tls_hint,
                format!("invalid calling AE title: {err}"),
            );
        }
    };
    let called_ae = match validate_ae_title(&opts.called_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return make_err(
                calling_ae,
                opts.called_ae.clone(),
                tls_hint,
                format!("invalid called AE title: {err}"),
            );
        }
    };
    let parsed = match crate::dimse::parse_move_destination_uri(&opts.target) {
        Ok(p) => p,
        Err(err) => {
            return make_err(
                calling_ae,
                called_ae,
                tls_hint,
                format!("invalid DIMSE target: {err}"),
            );
        }
    };
    let outbound_tls = match (
        opts.ca_cert_path.clone(),
        opts.client_cert_path.clone(),
        opts.client_key_path.clone(),
    ) {
        (Some(ca_cert_path), client_cert_path, client_key_path) => Some(DimseOutboundTlsConfig {
            ca_cert_path,
            client_cert_path,
            client_key_path,
        }),
        (None, Some(_), _) | (None, _, Some(_)) => {
            return make_err(
                calling_ae,
                called_ae,
                parsed.use_tls,
                "--client-cert and --client-key require --ca-cert".to_string(),
            );
        }
        (None, None, None) => None,
    };

    let query = build_cli_cfind_query(opts);
    let timeout = std::time::Duration::from_secs(opts.timeout_secs.clamp(1, 300));
    match tokio::time::timeout(
        timeout,
        crate::dimse::send_c_find_to_destination(
            &opts.target,
            &calling_ae,
            &called_ae,
            opts.level.sop_class_uid(),
            &query,
            outbound_tls.as_ref(),
        ),
    )
    .await
    {
        Ok(Ok(datasets)) => {
            let total_matches = datasets.len();
            let mut matches: Vec<FindMatch> = datasets
                .iter()
                .map(|ds| find_match_from_dataset(ds, opts.redact_phi))
                .collect();
            let truncated = if let Some(limit) = opts.limit.map(|n| n.clamp(1, 10_000)) {
                if matches.len() > limit {
                    matches.truncate(limit);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            let returned_matches = matches.len();
            FindReport {
                ok: true,
                target: opts.target.trim().to_string(),
                calling_ae,
                called_ae,
                level: opts.level.as_str().to_string(),
                tls_enabled: parsed.use_tls,
                phi_redacted: opts.redact_phi,
                total_matches,
                returned_matches,
                truncated,
                latency_ms: started.elapsed().as_millis() as u64,
                matches,
                detail: format!(
                    "C-FIND success ({returned_matches}/{total_matches} match(es) at {} level)",
                    opts.level.as_str()
                ),
            }
        }
        Ok(Err(err)) => make_err(
            calling_ae,
            called_ae,
            parsed.use_tls,
            format!("C-FIND failed: {err}"),
        ),
        Err(_) => make_err(
            calling_ae,
            called_ae,
            parsed.use_tls,
            format!("C-FIND timed out after {}s", timeout.as_secs()),
        ),
    }
}

fn print_find_usage() {
    println!(
        "Tomo v{} — Pure-Rust DICOM C-FIND Query Utility\n\n\
         USAGE:\n  tomo find [OPTIONS] <TARGET>\n\n\
         ARGS:\n  \
           <TARGET>                   host:port or tls://host:port[?sni=hostname]\n\n\
         OPTIONS:\n  \
           --level <LEVEL>            patient | study | series | image (default: study)\n  \
           --patient-id <ID>          Filter by PatientID (0010,0020)\n  \
           --patient-name <NAME>      Filter by PatientName (0010,0010)\n  \
           --accession <NUM>          Filter by AccessionNumber (0008,0050)\n  \
           --study-uid <UID>          Filter by StudyInstanceUID (0020,000D)\n  \
           --series-uid <UID>         Filter by SeriesInstanceUID (0020,000E)\n  \
           --sop-uid <UID>            Filter by SOPInstanceUID (0008,0018)\n  \
           --study-date <RANGE>       Filter by StudyDate (YYYYMMDD or YYYYMMDD-YYYYMMDD)\n  \
           --modality <MOD>           Filter by ModalitiesInStudy (study) or Modality (series/image)\n  \
           --study-desc <TEXT>        Filter by StudyDescription (0008,1030)\n  \
           --series-desc <TEXT>       Filter by SeriesDescription (0008,103E)\n  \
           --body-part <PART>         Filter by BodyPartExamined (0018,0015)\n  \
           --calling-ae <AE>          Local calling AE title (default: TOMO_FIND)\n  \
           --called-ae <AE>           Remote called AE title (default: TOMO)\n  \
           --ca-cert <PATH>           PEM CA bundle for DIMSE TLS / mTLS\n  \
           --client-cert <PATH>       PEM client certificate for mTLS\n  \
           --client-key <PATH>        PEM client private key for mTLS\n  \
           --timeout-secs <SECS>      Query timeout in seconds, 1..=300 (default: 15)\n  \
           --limit <N>                Cap returned matches, 1..=10000\n  \
           --redact-phi               Omit PatientID, PatientName, and AccessionNumber\n  \
           --json                     Emit structured JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

async fn run_find_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut target: Option<String> = None;
    let mut opts = FindOptions {
        target: String::new(),
        calling_ae: "TOMO_FIND".to_string(),
        called_ae: "TOMO".to_string(),
        level: FindLevel::Study,
        patient_id: None,
        patient_name: None,
        accession_number: None,
        study_uid: None,
        series_uid: None,
        sop_uid: None,
        study_date: None,
        modality: None,
        study_description: None,
        series_description: None,
        body_part: None,
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        timeout_secs: 15,
        limit: None,
        redact_phi: false,
        json: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_find_usage();
                return Ok(());
            }
            "--level" => {
                i += 1;
                let raw = args.get(i).ok_or("missing value after --level")?;
                opts.level = FindLevel::parse(raw)?;
            }
            "--patient-id" => {
                i += 1;
                opts.patient_id = Some(
                    args.get(i)
                        .ok_or("missing value after --patient-id")?
                        .clone(),
                );
            }
            "--patient-name" => {
                i += 1;
                opts.patient_name = Some(
                    args.get(i)
                        .ok_or("missing value after --patient-name")?
                        .clone(),
                );
            }
            "--accession" => {
                i += 1;
                opts.accession_number = Some(
                    args.get(i)
                        .ok_or("missing value after --accession")?
                        .clone(),
                );
            }
            "--study-uid" => {
                i += 1;
                opts.study_uid = Some(
                    args.get(i)
                        .ok_or("missing value after --study-uid")?
                        .clone(),
                );
            }
            "--series-uid" => {
                i += 1;
                opts.series_uid = Some(
                    args.get(i)
                        .ok_or("missing value after --series-uid")?
                        .clone(),
                );
            }
            "--sop-uid" => {
                i += 1;
                opts.sop_uid = Some(args.get(i).ok_or("missing value after --sop-uid")?.clone());
            }
            "--study-date" => {
                i += 1;
                opts.study_date = Some(
                    args.get(i)
                        .ok_or("missing value after --study-date")?
                        .clone(),
                );
            }
            "--modality" => {
                i += 1;
                opts.modality = Some(
                    args.get(i)
                        .ok_or("missing value after --modality")?
                        .clone(),
                );
            }
            "--study-desc" => {
                i += 1;
                opts.study_description = Some(
                    args.get(i)
                        .ok_or("missing value after --study-desc")?
                        .clone(),
                );
            }
            "--series-desc" => {
                i += 1;
                opts.series_description = Some(
                    args.get(i)
                        .ok_or("missing value after --series-desc")?
                        .clone(),
                );
            }
            "--body-part" => {
                i += 1;
                opts.body_part = Some(
                    args.get(i)
                        .ok_or("missing value after --body-part")?
                        .clone(),
                );
            }
            "--calling-ae" => {
                i += 1;
                opts.calling_ae = args
                    .get(i)
                    .ok_or("missing value after --calling-ae")?
                    .clone();
            }
            "--called-ae" => {
                i += 1;
                opts.called_ae = args
                    .get(i)
                    .ok_or("missing value after --called-ae")?
                    .clone();
            }
            "--ca-cert" => {
                i += 1;
                opts.ca_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --ca-cert")?,
                ));
            }
            "--client-cert" => {
                i += 1;
                opts.client_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-cert")?,
                ));
            }
            "--client-key" => {
                i += 1;
                opts.client_key_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-key")?,
                ));
            }
            "--timeout-secs" => {
                i += 1;
                opts.timeout_secs = args
                    .get(i)
                    .ok_or("missing value after --timeout-secs")?
                    .parse()?;
            }
            "--limit" => {
                i += 1;
                opts.limit = Some(
                    args.get(i)
                        .ok_or("missing value after --limit")?
                        .parse()?,
                );
            }
            "--redact-phi" => {
                opts.redact_phi = true;
            }
            "--json" => {
                opts.json = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown find option: {other}").into());
            }
            positional => {
                if target.is_some() {
                    return Err(
                        format!("unexpected extra positional argument: {positional}").into(),
                    );
                }
                target = Some(positional.to_string());
            }
        }
        i += 1;
    }

    let Some(t) = target else {
        print_find_usage();
        return Err("missing <TARGET> (host:port or tls://host:port[?sni=host])".into());
    };
    opts.target = t;

    let report = run_find_query(&opts).await;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "C-FIND [{}] {} -> {} ({}) [{}ms]: {}",
            report.level,
            report.calling_ae,
            report.called_ae,
            report.target,
            report.latency_ms,
            report.detail
        );
        for m in &report.matches {
            let primary_uid = m
                .sop_instance_uid
                .as_deref()
                .or(m.series_instance_uid.as_deref())
                .or(m.study_instance_uid.as_deref())
                .unwrap_or("-");
            let mod_str = m
                .modality
                .as_deref()
                .or(m.modalities_in_study.as_deref())
                .unwrap_or("-");
            let date_str = m.study_date.as_deref().unwrap_or("-");
            let desc_str = m
                .series_description
                .as_deref()
                .or(m.study_description.as_deref())
                .unwrap_or("-");
            if report.phi_redacted {
                println!("  {primary_uid} | {mod_str} | {date_str} | {desc_str}");
            } else {
                let pid = m.patient_id.as_deref().unwrap_or("-");
                println!("  {primary_uid} | {pid} | {mod_str} | {date_str} | {desc_str}");
            }
        }
    }

    if report.ok {
        Ok(())
    } else {
        Err(report.detail.into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum GetLevel {
    Study,
    Series,
    Image,
}

impl GetLevel {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "study" => Ok(Self::Study),
            "series" => Ok(Self::Series),
            "image" | "instance" => Ok(Self::Image),
            other => Err(format!(
                "unsupported C-GET level {other:?}; expected study, series, or image"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Study => "STUDY",
            Self::Series => "SERIES",
            Self::Image => "IMAGE",
        }
    }
}

#[derive(Debug, Clone)]
pub struct GetOptions {
    pub target: String,
    pub output_dir: PathBuf,
    pub calling_ae: String,
    pub called_ae: String,
    pub level: Option<GetLevel>,
    pub study_uid: String,
    pub series_uid: Option<String>,
    pub sop_uid: Option<String>,
    pub ca_cert_path: Option<PathBuf>,
    pub client_cert_path: Option<PathBuf>,
    pub client_key_path: Option<PathBuf>,
    pub timeout_secs: u64,
    pub json: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GetReport {
    pub ok: bool,
    pub target: String,
    pub calling_ae: String,
    pub called_ae: String,
    pub level: String,
    pub tls_enabled: bool,
    pub output_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimse_status: Option<u16>,
    pub completed: u16,
    pub failed: u16,
    pub warning: u16,
    pub files_written: usize,
    pub bytes_written: u64,
    pub latency_ms: u64,
    pub detail: String,
}

/// Validates UID arguments, infers the Study-Root `C-GET` level, and builds the query dataset.
pub fn resolve_get_level_and_query(
    opts: &GetOptions,
) -> Result<(GetLevel, dicom_object::InMemDicomObject), String> {
    use dicom_core::VR;
    use dicom_dictionary_std::tags;

    let study_uid = opts.study_uid.trim();
    if study_uid.is_empty() {
        return Err("missing required --study-uid <UID>".to_string());
    }
    let series_uid = opts
        .series_uid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let sop_uid = opts
        .sop_uid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let level = match opts.level {
        Some(l) => l,
        None => {
            if sop_uid.is_some() {
                GetLevel::Image
            } else if series_uid.is_some() {
                GetLevel::Series
            } else {
                GetLevel::Study
            }
        }
    };

    let mut obj = dicom_object::InMemDicomObject::new_empty();
    put_cfind_key(
        &mut obj,
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        Some(level.as_str()),
    );
    put_cfind_key(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, Some(study_uid));

    match level {
        GetLevel::Study => {}
        GetLevel::Series => {
            let sr = series_uid
                .ok_or_else(|| "SERIES-level C-GET requires --series-uid <UID>".to_string())?;
            put_cfind_key(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, Some(sr));
        }
        GetLevel::Image => {
            let sr = series_uid
                .ok_or_else(|| "IMAGE-level C-GET requires --series-uid <UID>".to_string())?;
            let sop =
                sop_uid.ok_or_else(|| "IMAGE-level C-GET requires --sop-uid <UID>".to_string())?;
            put_cfind_key(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, Some(sr));
            put_cfind_key(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, Some(sop));
        }
    }

    Ok((level, obj))
}

/// Executes a pure-Rust DICOM `C-GET` retrieve over TCP, TLS, or mTLS into a PHI-free UID directory tree.
pub async fn run_get_retrieve(opts: &GetOptions) -> GetReport {
    let started = std::time::Instant::now();
    let tls_hint = opts.target.to_ascii_lowercase().starts_with("tls://");
    let make_err = |calling_ae: String,
                    called_ae: String,
                    level_str: String,
                    tls_enabled: bool,
                    detail: String| GetReport {
        ok: false,
        target: opts.target.trim().to_string(),
        calling_ae,
        called_ae,
        level: level_str,
        tls_enabled,
        output_dir: opts.output_dir.display().to_string(),
        dimse_status: None,
        completed: 0,
        failed: 0,
        warning: 0,
        files_written: 0,
        bytes_written: 0,
        latency_ms: started.elapsed().as_millis() as u64,
        detail,
    };

    let calling_ae = match validate_ae_title(&opts.calling_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return make_err(
                opts.calling_ae.clone(),
                opts.called_ae.clone(),
                opts.level.map(GetLevel::as_str).unwrap_or("STUDY").to_string(),
                tls_hint,
                format!("invalid calling AE title: {err}"),
            );
        }
    };
    let called_ae = match validate_ae_title(&opts.called_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return make_err(
                calling_ae,
                opts.called_ae.clone(),
                opts.level.map(GetLevel::as_str).unwrap_or("STUDY").to_string(),
                tls_hint,
                format!("invalid called AE title: {err}"),
            );
        }
    };
    let parsed = match crate::dimse::parse_move_destination_uri(&opts.target) {
        Ok(p) => p,
        Err(err) => {
            return make_err(
                calling_ae,
                called_ae,
                opts.level.map(GetLevel::as_str).unwrap_or("STUDY").to_string(),
                tls_hint,
                format!("invalid DIMSE target: {err}"),
            );
        }
    };
    let outbound_tls = match (
        opts.ca_cert_path.clone(),
        opts.client_cert_path.clone(),
        opts.client_key_path.clone(),
    ) {
        (Some(ca_cert_path), client_cert_path, client_key_path) => Some(DimseOutboundTlsConfig {
            ca_cert_path,
            client_cert_path,
            client_key_path,
        }),
        (None, Some(_), _) | (None, _, Some(_)) => {
            return make_err(
                calling_ae,
                called_ae,
                opts.level.map(GetLevel::as_str).unwrap_or("STUDY").to_string(),
                parsed.use_tls,
                "--client-cert and --client-key require --ca-cert".to_string(),
            );
        }
        (None, None, None) => None,
    };

    let (level, query) = match resolve_get_level_and_query(opts) {
        Ok(pair) => pair,
        Err(err) => {
            return make_err(
                calling_ae,
                called_ae,
                opts.level.map(GetLevel::as_str).unwrap_or("STUDY").to_string(),
                parsed.use_tls,
                err,
            );
        }
    };

    let timeout = std::time::Duration::from_secs(opts.timeout_secs.clamp(1, 600));
    let get_res = match tokio::time::timeout(
        timeout,
        crate::dimse::send_c_get_to_destination(
            &opts.target,
            &calling_ae,
            &called_ae,
            crate::dimse::STUDY_ROOT_QR_GET_UID,
            &query,
            crate::dimse::DEFAULT_C_GET_STORAGE_SOP_CLASSES,
            crate::dimse::DEFAULT_C_GET_TRANSFER_SYNTAXES,
            outbound_tls.as_ref(),
        ),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            return make_err(
                calling_ae,
                called_ae,
                level.as_str().to_string(),
                parsed.use_tls,
                format!("C-GET failed: {err}"),
            );
        }
        Err(_) => {
            return make_err(
                calling_ae,
                called_ae,
                level.as_str().to_string(),
                parsed.use_tls,
                format!("C-GET timed out after {}s", timeout.as_secs()),
            );
        }
    };

    let mut files_written = 0usize;
    let mut bytes_written = 0u64;
    let mut write_errors = 0usize;
    let mut first_write_err: Option<String> = None;

    for (idx, part10_bytes) in get_res.instances.iter().enumerate() {
        let (study_raw, series_raw, sop_raw) =
            match dicom_object::from_reader(std::io::Cursor::new(part10_bytes)) {
                Ok(obj) => (
                    obj.element(dicom_dictionary_std::tags::STUDY_INSTANCE_UID)
                        .ok()
                        .and_then(|e| e.to_str().ok())
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|| opts.study_uid.clone()),
                    obj.element(dicom_dictionary_std::tags::SERIES_INSTANCE_UID)
                        .ok()
                        .and_then(|e| e.to_str().ok())
                        .map(|s| s.into_owned())
                        .or_else(|| opts.series_uid.clone())
                        .unwrap_or_else(|| "unknown_series".to_string()),
                    obj.element(dicom_dictionary_std::tags::SOP_INSTANCE_UID)
                        .ok()
                        .and_then(|e| e.to_str().ok())
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|| format!("instance_{idx:06}")),
                ),
                Err(_) => (
                    opts.study_uid.clone(),
                    opts.series_uid
                        .clone()
                        .unwrap_or_else(|| "unknown_series".to_string()),
                    format!("instance_{idx:06}"),
                ),
            };

        let study_seg = sanitize_uid_path_component(&study_raw, "unknown_study");
        let series_seg = sanitize_uid_path_component(&series_raw, "unknown_series");
        let fallback_sop = format!("instance_{idx:06}");
        let sop_seg = sanitize_uid_path_component(&sop_raw, &fallback_sop);

        let dest_dir = opts.output_dir.join(study_seg).join(series_seg);
        if let Err(e) = std::fs::create_dir_all(&dest_dir) {
            write_errors += 1;
            if first_write_err.is_none() {
                first_write_err = Some(format!("failed creating output directory: {e}"));
            }
            continue;
        }
        let dest_file = dest_dir.join(format!("{sop_seg}.dcm"));
        if let Err(e) = std::fs::write(&dest_file, part10_bytes) {
            write_errors += 1;
            if first_write_err.is_none() {
                first_write_err = Some(format!("failed writing retrieved file #{}: {e}", idx + 1));
            }
            continue;
        }
        files_written += 1;
        bytes_written = bytes_written.saturating_add(part10_bytes.len() as u64);
    }

    let ok = get_res.final_status == crate::dimse::DIMSE_STATUS_SUCCESS
        && get_res.failed == 0
        && write_errors == 0;
    let detail = if ok {
        format!(
            "C-GET success ({files_written} file(s), {bytes_written} bytes, status 0x{:04X})",
            get_res.final_status
        )
    } else if let Some(err) = first_write_err {
        err
    } else {
        format!(
            "C-GET finished with status 0x{:04X} (completed={}, failed={}, warning={})",
            get_res.final_status, get_res.completed, get_res.failed, get_res.warning
        )
    };

    GetReport {
        ok,
        target: opts.target.trim().to_string(),
        calling_ae,
        called_ae,
        level: level.as_str().to_string(),
        tls_enabled: parsed.use_tls,
        output_dir: opts.output_dir.display().to_string(),
        dimse_status: Some(get_res.final_status),
        completed: get_res.completed,
        failed: get_res.failed,
        warning: get_res.warning,
        files_written,
        bytes_written,
        latency_ms: started.elapsed().as_millis() as u64,
        detail,
    }
}

fn print_get_usage() {
    println!(
        "Tomo v{} — Pure-Rust DICOM C-GET Retrieve Utility\n\n\
         USAGE:\n  tomo get [OPTIONS] <TARGET>\n\n\
         ARGS:\n  \
           <TARGET>                   host:port or tls://host:port[?sni=hostname]\n\n\
         OPTIONS:\n  \
           -o, --output <DIR>         Output directory for retrieved DICOM Part-10 files (required)\n  \
           --study-uid <UID>          StudyInstanceUID to retrieve (required)\n  \
           --series-uid <UID>         Optional SeriesInstanceUID (implies SERIES level)\n  \
           --sop-uid <UID>            Optional SOPInstanceUID (implies IMAGE level)\n  \
           --level <LEVEL>            Optional explicit level: study | series | image\n  \
           --calling-ae <AE>          Local calling AE title (default: TOMO_GET)\n  \
           --called-ae <AE>           Remote called AE title (default: TOMO)\n  \
           --ca-cert <PATH>           PEM CA bundle for DIMSE TLS / mTLS\n  \
           --client-cert <PATH>       PEM client certificate for mTLS\n  \
           --client-key <PATH>        PEM client private key for mTLS\n  \
           --timeout-secs <SECS>      Retrieve timeout in seconds, 1..=600 (default: 60)\n  \
           --json                     Emit structured JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

async fn run_get_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut target: Option<String> = None;
    let mut output_dir: Option<PathBuf> = None;
    let mut study_uid: Option<String> = None;
    let mut opts = GetOptions {
        target: String::new(),
        output_dir: PathBuf::new(),
        calling_ae: "TOMO_GET".to_string(),
        called_ae: "TOMO".to_string(),
        level: None,
        study_uid: String::new(),
        series_uid: None,
        sop_uid: None,
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        timeout_secs: 60,
        json: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_get_usage();
                return Ok(());
            }
            "-o" | "--output" => {
                i += 1;
                output_dir = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after -o / --output")?,
                ));
            }
            "--study-uid" => {
                i += 1;
                study_uid = Some(
                    args.get(i)
                        .ok_or("missing value after --study-uid")?
                        .clone(),
                );
            }
            "--series-uid" => {
                i += 1;
                opts.series_uid = Some(
                    args.get(i)
                        .ok_or("missing value after --series-uid")?
                        .clone(),
                );
            }
            "--sop-uid" => {
                i += 1;
                opts.sop_uid = Some(args.get(i).ok_or("missing value after --sop-uid")?.clone());
            }
            "--level" => {
                i += 1;
                let raw = args.get(i).ok_or("missing value after --level")?;
                opts.level = Some(GetLevel::parse(raw)?);
            }
            "--calling-ae" => {
                i += 1;
                opts.calling_ae = args
                    .get(i)
                    .ok_or("missing value after --calling-ae")?
                    .clone();
            }
            "--called-ae" => {
                i += 1;
                opts.called_ae = args
                    .get(i)
                    .ok_or("missing value after --called-ae")?
                    .clone();
            }
            "--ca-cert" => {
                i += 1;
                opts.ca_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --ca-cert")?,
                ));
            }
            "--client-cert" => {
                i += 1;
                opts.client_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-cert")?,
                ));
            }
            "--client-key" => {
                i += 1;
                opts.client_key_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-key")?,
                ));
            }
            "--timeout-secs" => {
                i += 1;
                opts.timeout_secs = args
                    .get(i)
                    .ok_or("missing value after --timeout-secs")?
                    .parse()?;
            }
            "--json" => {
                opts.json = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown get option: {other}").into());
            }
            positional => {
                if target.is_some() {
                    return Err(
                        format!("unexpected extra positional argument: {positional}").into(),
                    );
                }
                target = Some(positional.to_string());
            }
        }
        i += 1;
    }

    let Some(t) = target else {
        print_get_usage();
        return Err("missing <TARGET> (host:port or tls://host:port[?sni=host])".into());
    };
    let Some(out) = output_dir else {
        print_get_usage();
        return Err("missing required -o / --output <DIR>".into());
    };
    let Some(suid) = study_uid else {
        print_get_usage();
        return Err("missing required --study-uid <UID>".into());
    };
    opts.target = t;
    opts.output_dir = out;
    opts.study_uid = suid;

    let report = run_get_retrieve(&opts).await;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "C-GET [{}] {} -> {} ({}): {} files ({} bytes) [{}ms]: {}",
            report.level,
            report.calling_ae,
            report.called_ae,
            report.target,
            report.files_written,
            report.bytes_written,
            report.latency_ms,
            report.detail
        );
    }

    if report.ok {
        Ok(())
    } else {
        Err(report.detail.into())
    }
}

#[derive(Debug, Clone)]
pub struct DumpOptions {
    pub path: PathBuf,
    pub filter_tags: Vec<dicom_core::Tag>,
    pub redact_phi: bool,
    pub max_depth: usize,
    pub json: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DumpElement {
    pub tag: String,
    pub vr: String,
    pub keyword: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Vec<DumpElement>>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DumpMetaSummary {
    pub transfer_syntax_uid: String,
    pub media_storage_sop_class_uid: String,
    pub media_storage_sop_instance_uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub columns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bits_allocated: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_frames: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DumpReport {
    pub ok: bool,
    pub path: String,
    pub file_bytes: u64,
    pub phi_redacted: bool,
    pub total_elements: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<DumpMetaSummary>,
    pub elements: Vec<DumpElement>,
    pub detail: String,
}

fn is_dump_phi_tag(tag: dicom_core::Tag) -> bool {
    matches!(
        (tag.0, tag.1),
        (0x0010, 0x0010) // PatientName
            | (0x0010, 0x0020) // PatientID
            | (0x0010, 0x0021) // IssuerOfPatientID
            | (0x0010, 0x0030) // PatientBirthDate
            | (0x0010, 0x0040) // PatientSex
            | (0x0010, 0x1000) // OtherPatientIDs
            | (0x0010, 0x1002) // OtherPatientIDsSequence
            | (0x0010, 0x1010) // PatientAge
            | (0x0010, 0x1040) // PatientAddress
            | (0x0010, 0x4000) // PatientComments
            | (0x0008, 0x0050) // AccessionNumber
            | (0x0008, 0x0080) // InstitutionName
            | (0x0008, 0x0081) // InstitutionAddress
            | (0x0008, 0x0090) // ReferringPhysicianName
            | (0x0008, 0x1010) // StationName
            | (0x0008, 0x1048) // PhysiciansOfRecord
            | (0x0008, 0x1050) // PerformingPhysicianName
            | (0x0008, 0x1070) // OperatorsName
            | (0x0018, 0x1000) // DeviceSerialNumber
            | (0x0020, 0x0010) // StudyID
            | (0x0032, 0x1032) // RequestingPhysician
    )
}

fn format_dump_string_capped(raw: String) -> String {
    const MAX_LEN: usize = 256;
    if raw.chars().count() > MAX_LEN {
        let prefix: String = raw.chars().take(MAX_LEN).collect();
        format!("{prefix}...")
    } else {
        raw
    }
}

fn format_dump_primitive(
    vr: dicom_core::VR,
    tag: dicom_core::Tag,
    val: &dicom_core::PrimitiveValue,
) -> String {
    use dicom_core::{PrimitiveValue, VR};
    if tag == dicom_dictionary_std::tags::PIXEL_DATA
        || matches!(vr, VR::OB | VR::OW | VR::OF | VR::OD | VR::UN)
    {
        return format!("<binary {} bytes>", val.to_bytes().len());
    }
    match val {
        PrimitiveValue::Empty => String::new(),
        PrimitiveValue::Str(s) => {
            format_dump_string_capped(s.trim().trim_end_matches('\0').trim().to_string())
        }
        PrimitiveValue::Strs(vals) => {
            let joined = vals
                .iter()
                .map(|s| s.trim().trim_end_matches('\0').trim())
                .collect::<Vec<_>>()
                .join("\\");
            format_dump_string_capped(joined)
        }
        PrimitiveValue::U8(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::U16(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::I16(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::U32(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::I32(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::U64(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::I64(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::F32(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::F64(v) if v.len() > 16 => format!("<{} values>", v.len()),
        other => format_dump_string_capped(
            other
                .to_str()
                .trim()
                .trim_end_matches('\0')
                .trim()
                .to_string(),
        ),
    }
}

fn dump_dataset_elements(
    ds: &dicom_object::InMemDicomObject,
    filter_tags: &[dicom_core::Tag],
    redact_phi: bool,
    depth: usize,
    max_depth: usize,
) -> (Vec<DumpElement>, usize) {
    use dicom_core::dictionary::DataDictionary;
    use dicom_core::DicomValue;

    let dict = dicom_dictionary_std::StandardDataDictionary;
    let mut elements = Vec::new();
    let mut total = 0usize;

    for elem in ds {
        let tag = elem.header().tag;
        if depth == 0 && !filter_tags.is_empty() && !filter_tags.contains(&tag) {
            continue;
        }
        let vr = elem.vr();
        let keyword = dict
            .by_tag(tag)
            .map(|e| e.alias.to_string())
            .unwrap_or_else(|| {
                if tag.0 % 2 == 1 {
                    "PrivateTag".to_string()
                } else {
                    "Unknown".to_string()
                }
            });
        total += 1;

        if redact_phi && is_dump_phi_tag(tag) {
            elements.push(DumpElement {
                tag: format!("({:04X},{:04X})", tag.0, tag.1),
                vr: vr.to_string().into(),
                keyword,
                value: "[REDACTED]".to_string(),
                items: Vec::new(),
            });
            continue;
        }

        match elem.value() {
            DicomValue::Primitive(p) => {
                elements.push(DumpElement {
                    tag: format!("({:04X},{:04X})", tag.0, tag.1),
                    vr: vr.to_string().into(),
                    keyword,
                    value: format_dump_primitive(vr, tag, p),
                    items: Vec::new(),
                });
            }
            DicomValue::Sequence(seq) => {
                let raw_items = seq.items();
                if depth < max_depth {
                    let mut dumped_items = Vec::with_capacity(raw_items.len());
                    for item in raw_items {
                        let (children, sub_total) = dump_dataset_elements(
                            item,
                            filter_tags,
                            redact_phi,
                            depth + 1,
                            max_depth,
                        );
                        total += sub_total;
                        dumped_items.push(children);
                    }
                    elements.push(DumpElement {
                        tag: format!("({:04X},{:04X})", tag.0, tag.1),
                        vr: vr.to_string().into(),
                        keyword,
                        value: format!("<sequence: {} item(s)>", raw_items.len()),
                        items: dumped_items,
                    });
                } else {
                    elements.push(DumpElement {
                        tag: format!("({:04X},{:04X})", tag.0, tag.1),
                        vr: vr.to_string().into(),
                        keyword,
                        value: format!("<sequence: {} item(s) (max depth reached)>", raw_items.len()),
                        items: Vec::new(),
                    });
                }
            }
            DicomValue::PixelSequence(seq) => {
                elements.push(DumpElement {
                    tag: format!("({:04X},{:04X})", tag.0, tag.1),
                    vr: vr.to_string().into(),
                    keyword,
                    value: format!(
                        "<encapsulated pixel sequence: {} fragment(s)>",
                        seq.fragments().len()
                    ),
                    items: Vec::new(),
                });
            }
        }
    }

    (elements, total)
}

/// Inspects a DICOM Part-10 file's metadata, pixel summary, and dataset tags/sequences.
pub fn run_dump_file(opts: &DumpOptions) -> DumpReport {
    let raw_bytes = match std::fs::read(&opts.path) {
        Ok(b) => b,
        Err(e) => {
            return DumpReport {
                ok: false,
                path: opts.path.display().to_string(),
                file_bytes: 0,
                phi_redacted: opts.redact_phi,
                total_elements: 0,
                meta: None,
                elements: Vec::new(),
                detail: format!("failed reading {}: {e}", opts.path.display()),
            };
        }
    };
    let file_bytes = raw_bytes.len() as u64;
    let obj = match dicom_object::from_reader(std::io::Cursor::new(&raw_bytes)) {
        Ok(o) => o,
        Err(e) => {
            return DumpReport {
                ok: false,
                path: opts.path.display().to_string(),
                file_bytes,
                phi_redacted: opts.redact_phi,
                total_elements: 0,
                meta: None,
                elements: Vec::new(),
                detail: format!("failed parsing DICOM {}: {e}", opts.path.display()),
            };
        }
    };

    let meta = obj.meta();
    let meta_summary = DumpMetaSummary {
        transfer_syntax_uid: meta.transfer_syntax().to_string(),
        media_storage_sop_class_uid: meta.media_storage_sop_class_uid().to_string(),
        media_storage_sop_instance_uid: meta.media_storage_sop_instance_uid().to_string(),
        rows: obj
            .element(dicom_dictionary_std::tags::ROWS)
            .ok()
            .and_then(|e| e.to_int::<u32>().ok()),
        columns: obj
            .element(dicom_dictionary_std::tags::COLUMNS)
            .ok()
            .and_then(|e| e.to_int::<u32>().ok()),
        bits_allocated: obj
            .element(dicom_dictionary_std::tags::BITS_ALLOCATED)
            .ok()
            .and_then(|e| e.to_int::<u32>().ok()),
        number_of_frames: obj
            .element(dicom_dictionary_std::tags::NUMBER_OF_FRAMES)
            .ok()
            .and_then(|e| e.to_str().ok())
            .and_then(|s| s.trim().parse::<u32>().ok()),
    };

    let max_depth = opts.max_depth.clamp(1, 16);
    let (elements, total_elements) =
        dump_dataset_elements(&obj, &opts.filter_tags, opts.redact_phi, 0, max_depth);

    DumpReport {
        ok: true,
        path: opts.path.display().to_string(),
        file_bytes,
        phi_redacted: opts.redact_phi,
        total_elements,
        meta: Some(meta_summary),
        elements,
        detail: format!("parsed {total_elements} element(s) ({file_bytes} bytes)"),
    }
}

fn print_dump_elements_text(elements: &[DumpElement], indent: usize) {
    let pad = "  ".repeat(indent);
    for elem in elements {
        println!("{pad}{} {} {} = {}", elem.tag, elem.vr, elem.keyword, elem.value);
        for (idx, item) in elem.items.iter().enumerate() {
            println!("{pad}  Item #{}", idx + 1);
            print_dump_elements_text(item, indent + 2);
        }
    }
}

fn print_dump_usage() {
    println!(
        "Tomo v{} — Pure-Rust DICOM Part-10 Tag & Sequence Inspector\n\n\
         USAGE:\n  tomo dump [OPTIONS] <FILE>\n\n\
         ARGS:\n  \
           <FILE>                     DICOM Part-10 file to inspect\n\n\
         OPTIONS:\n  \
           --tag <GGGG,EEEE>          Filter top-level elements by hex tag (repeatable)\n  \
           --redact-phi               Replace PHI element values with [REDACTED]\n  \
           --max-depth <N>            Maximum sequence recursion depth, 1..=16 (default: 6)\n  \
           --json                     Emit structured JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

async fn run_dump_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut path: Option<PathBuf> = None;
    let mut opts = DumpOptions {
        path: PathBuf::new(),
        filter_tags: Vec::new(),
        redact_phi: false,
        max_depth: 6,
        json: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_dump_usage();
                return Ok(());
            }
            "--tag" => {
                i += 1;
                let raw = args.get(i).ok_or("missing value after --tag")?;
                opts.filter_tags
                    .push(crate::deid::parse_dicom_tag_hex(raw)?);
            }
            "--redact-phi" => {
                opts.redact_phi = true;
            }
            "--max-depth" => {
                i += 1;
                opts.max_depth = args
                    .get(i)
                    .ok_or("missing value after --max-depth")?
                    .parse()?;
            }
            "--json" => {
                opts.json = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown dump option: {other}").into());
            }
            positional => {
                if path.is_some() {
                    return Err(
                        format!("unexpected extra positional argument: {positional}").into(),
                    );
                }
                path = Some(PathBuf::from(positional));
            }
        }
        i += 1;
    }

    let Some(p) = path else {
        print_dump_usage();
        return Err("missing <FILE> argument".into());
    };
    opts.path = p;

    let report = run_dump_file(&opts);
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("DUMP {} [{} bytes]: {}", report.path, report.file_bytes, report.detail);
        if let Some(ref meta) = report.meta {
            println!(
                "  TS={} SOPClass={} Rows={} Cols={} Bits={} Frames={}",
                meta.transfer_syntax_uid,
                meta.media_storage_sop_class_uid,
                meta.rows.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
                meta.columns.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
                meta.bits_allocated.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
                meta.number_of_frames.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
            );
        }
        print_dump_elements_text(&report.elements, 1);
    }

    if report.ok {
        Ok(())
    } else {
        Err(report.detail.into())
    }
}

#[derive(Debug, Clone)]
pub struct IngestCliOptions {
    pub paths: Vec<PathBuf>,
    pub dataset_uri: String,
    pub warehouse_uri: Option<String>,
    pub tenant_slug: Option<String>,
    pub register_lance_namespace: bool,
    pub deidentify: bool,
    pub deid_profile: DeidProfile,
    pub deid_policy_path: Option<PathBuf>,
    pub deid_salt: Option<String>,
    pub deid_uid_root: Option<String>,
    pub allow_default_salt: bool,
    pub batch_size: usize,
    pub json: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IngestCliReport {
    pub ok: bool,
    pub dataset_uri: String,
    pub deidentified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deid_profile: Option<String>,
    pub files_discovered: usize,
    pub batches: usize,
    pub series_ingested: usize,
    pub frames_ingested: usize,
    pub bytes_read: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_version: Option<u64>,
    pub latency_ms: u64,
    pub detail: String,
}

/// Offline batch-ingestor writing DICOM Part-10 files directly into Lance v2.2 Blob V2 datasets.
pub async fn run_ingest_offline(opts: &IngestCliOptions) -> IngestCliReport {
    let started = std::time::Instant::now();
    let make_err = |dataset_uri: String, detail: String| IngestCliReport {
        ok: false,
        dataset_uri,
        deidentified: opts.deidentify,
        deid_profile: opts.deidentify.then(|| opts.deid_profile.as_str().to_string()),
        files_discovered: 0,
        batches: 0,
        series_ingested: 0,
        frames_ingested: 0,
        bytes_read: 0,
        series_version: None,
        frames_version: None,
        latency_ms: started.elapsed().as_millis() as u64,
        detail: sanitize_secret_text(detail, opts.deid_salt.as_deref()),
    };

    let deid_cfg = if opts.deidentify {
        let deid_opts = DeidCliOptions {
            paths: Vec::new(),
            output_dir: None,
            profile: opts.deid_profile,
            policy_path: opts.deid_policy_path.clone(),
            salt: opts.deid_salt.clone(),
            uid_root: opts.deid_uid_root.clone(),
            allow_default_salt: opts.allow_default_salt,
            dry_run: true,
            json: opts.json,
            mask_pixel_rects: Vec::new(),
            auto_mask_burned_in_banner_pct: None,
        };
        match build_deid_cli_config(&deid_opts) {
            Ok(cfg) => Some(cfg),
            Err(err) => return make_err(opts.dataset_uri.clone(), err),
        }
    } else {
        None
    };

    let files = match collect_send_dicom_paths(&opts.paths) {
        Ok(f) => f,
        Err(err) => return make_err(opts.dataset_uri.clone(), err),
    };

    let (storage_scheme, storage_options) = build_storage_options_from_env();
    let store = if let Some(ref wh_uri) = opts.warehouse_uri {
        match DicomLanceStore::from_warehouse_uri(
            wh_uri,
            &storage_scheme,
            opts.tenant_slug.as_deref(),
            storage_options,
            opts.register_lance_namespace,
        ) {
            Ok(st) => st,
            Err(err) => return make_err(wh_uri.clone(), err.to_string()),
        }
    } else {
        let resolved_uri = translate_storage_uri(&opts.dataset_uri, &storage_scheme);
        match DicomLanceStore::from_uri(&resolved_uri) {
            Ok(st) => {
                let mut st = st.with_storage_options(storage_options);
                if opts.register_lance_namespace {
                    let root = format!("{}/lance", st.root_uri().trim_end_matches('/'));
                    st = st.with_lance_namespace_registration(root, None);
                }
                st
            }
            Err(err) => return make_err(resolved_uri, err.to_string()),
        }
    };

    let resolved_uri = store.root_uri().to_string();
    let batch_size = opts.batch_size.clamp(1, 4096);
    let files_discovered = files.len();
    let mut batches = 0usize;
    let mut series_ingested = 0usize;
    let mut frames_ingested = 0usize;
    let mut bytes_read = 0u64;

    for chunk in files.chunks(batch_size) {
        let mut raw_files: Vec<bytes::Bytes> = Vec::with_capacity(chunk.len());
        for p in chunk {
            match tokio::fs::read(p).await {
                Ok(b) => {
                    bytes_read = bytes_read.saturating_add(b.len() as u64);
                    raw_files.push(bytes::Bytes::from(b));
                }
                Err(e) => {
                    return make_err(
                        resolved_uri,
                        format!("failed reading {}: {e}", p.display()),
                    );
                }
            }
        }
        let deid_clone = deid_cfg.clone();
        let parsed = match tokio::task::spawn_blocking(move || {
            crate::dicom_ingest::parse_dicom_instances_with_deid(&raw_files, deid_clone.as_ref())
        })
        .await
        {
            Ok(Ok(items)) => items,
            Ok(Err(e)) => return make_err(resolved_uri, format!("failed parsing DICOM batch: {e}")),
            Err(e) => return make_err(resolved_uri, format!("DICOM parse task failed: {e}")),
        };
        match store.ingest(&parsed).await {
            Ok(rep) => {
                batches += 1;
                series_ingested += rep.series_ingested;
                frames_ingested += rep.frames_ingested;
            }
            Err(e) => return make_err(resolved_uri, format!("failed ingesting into Lance: {e}")),
        }
    }

    let (series_version, frames_version) = match store.get_stats().await {
        Ok(stats) => (
            stats.series_dataset.exists.then_some(stats.series_dataset.version),
            stats.frames_dataset.exists.then_some(stats.frames_dataset.version),
        ),
        Err(_) => (None, None),
    };

    IngestCliReport {
        ok: true,
        dataset_uri: resolved_uri,
        deidentified: opts.deidentify,
        deid_profile: opts.deidentify.then(|| opts.deid_profile.as_str().to_string()),
        files_discovered,
        batches,
        series_ingested,
        frames_ingested,
        bytes_read,
        series_version,
        frames_version,
        latency_ms: started.elapsed().as_millis() as u64,
        detail: format!(
            "ingested {series_ingested} series / {frames_ingested} frame(s) across {batches} batch(es)"
        ),
    }
}

fn print_ingest_usage() {
    println!(
        "Tomo v{} — Offline DICOM-to-Lance v2.2 Batch Ingestor\n\n\
         USAGE:\n  tomo ingest [OPTIONS] <PATH>...\n\n\
         ARGS:\n  \
           <PATH>...                  One or more DICOM Part-10 files or directories (walked recursively)\n\n\
         OPTIONS:\n  \
           --dataset-uri <URI>        Local path or s3:// / gs:// / az:// Lance URI (default: ./data)\n  \
           --data-dir <PATH>          Alias for --dataset-uri\n  \
           --warehouse-uri <URI>      Lance warehouse root URI (supports storage:// translation)\n  \
           --tenant-slug <SLUG>       Tenant slug for per-tenant warehouse layout (tenant_<slug>)\n  \
           --register-lance-namespace Opt-in DirectoryNamespace __manifest table registration\n  \
           --deidentify               Apply deterministic PS3.15 de-identification during ingest\n  \
           --profile <NAME>           basic | retain_longitudinal_dates | retain_safe_private | research_custom\n  \
           --policy <PATH>            Optional JSON de-ID policy file (alias: --deid-policy)\n  \
           --salt <SECRET>            Secret salt for deterministic de-ID (env: DEID_SALT)\n  \
           --uid-root <ROOT>          Custom remapped UID root (env: DEID_UID_ROOT)\n  \
           --allow-default-salt       Allow built-in default salt for non-production tests/demos\n  \
           --batch-size <N>           DICOM files per parse/ingest batch, 1..=4096 (default: 256)\n  \
           --json                     Emit structured zero-PHI JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

async fn run_ingest_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut opts = IngestCliOptions {
        paths: Vec::new(),
        dataset_uri: default_dataset_uri(),
        warehouse_uri: std::env::var("LANCE_WAREHOUSE_URI")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        tenant_slug: std::env::var("TENANT_SLUG")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        register_lance_namespace: parse_bool_env("REGISTER_LANCE_NAMESPACE").unwrap_or(false),
        deidentify: false,
        deid_profile: DeidProfile::Basic,
        deid_policy_path: None,
        deid_salt: std::env::var("DEID_SALT")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        deid_uid_root: std::env::var("DEID_UID_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        allow_default_salt: false,
        batch_size: 256,
        json: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_ingest_usage();
                return Ok(());
            }
            "--data-dir" | "--dataset-uri" => {
                i += 1;
                opts.dataset_uri = args
                    .get(i)
                    .ok_or("missing value after --data-dir / --dataset-uri")?
                    .clone();
            }
            "--warehouse-uri" => {
                i += 1;
                opts.warehouse_uri = Some(
                    args.get(i)
                        .ok_or("missing value after --warehouse-uri")?
                        .clone(),
                );
            }
            "--tenant-slug" => {
                i += 1;
                opts.tenant_slug = Some(
                    args.get(i)
                        .ok_or("missing value after --tenant-slug")?
                        .clone(),
                );
            }
            "--register-lance-namespace" => {
                opts.register_lance_namespace = true;
            }
            "--deidentify" => {
                opts.deidentify = true;
            }
            "--profile" => {
                i += 1;
                let raw = args.get(i).ok_or("missing value after --profile")?;
                opts.deid_profile = DeidProfile::parse(raw)?;
            }
            "--policy" | "--deid-policy" => {
                i += 1;
                opts.deid_policy_path = Some(PathBuf::from(
                    args.get(i)
                        .ok_or("missing value after --policy / --deid-policy")?,
                ));
            }
            "--salt" => {
                i += 1;
                opts.deid_salt = Some(args.get(i).ok_or("missing value after --salt")?.clone());
            }
            "--uid-root" => {
                i += 1;
                opts.deid_uid_root = Some(
                    args.get(i)
                        .ok_or("missing value after --uid-root")?
                        .clone(),
                );
            }
            "--allow-default-salt" => {
                opts.allow_default_salt = true;
            }
            "--batch-size" => {
                i += 1;
                opts.batch_size = args
                    .get(i)
                    .ok_or("missing value after --batch-size")?
                    .parse()?;
            }
            "--json" => {
                opts.json = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown ingest option: {other}").into());
            }
            positional => {
                opts.paths.push(PathBuf::from(positional));
            }
        }
        i += 1;
    }

    if opts.paths.is_empty() {
        print_ingest_usage();
        return Err("missing <PATH>... arguments".into());
    }

    let report = run_ingest_offline(&opts).await;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "INGEST -> {}: {} series / {} frames ({} files, {} batch(es), deid={}) [{}ms]: {}",
            report.dataset_uri,
            report.series_ingested,
            report.frames_ingested,
            report.files_discovered,
            report.batches,
            report.deidentified,
            report.latency_ms,
            report.detail
        );
    }

    if report.ok {
        Ok(())
    } else {
        Err(report.detail.into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportKind {
    Series,
    Frames,
    Nifti,
}

impl ExportKind {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "series" => Ok(Self::Series),
            "frames" | "frame" => Ok(Self::Frames),
            "nifti" | "nii" => Ok(Self::Nifti),
            other => Err(format!(
                "unsupported export kind {other:?}; expected series, frames, or nifti"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Series => "series",
            Self::Frames => "frames",
            Self::Nifti => "nifti",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportCliOptions {
    pub dataset_uri: String,
    pub warehouse_uri: Option<String>,
    pub tenant_slug: Option<String>,
    pub kind: ExportKind,
    pub format: Option<String>,
    pub output_path: PathBuf,
    pub version: Option<u64>,
    pub study_uid: Option<String>,
    pub series_uid: Option<String>,
    pub modality: Option<String>,
    pub patient_id: Option<String>,
    pub cohort_tag: Option<String>,
    pub limit: Option<usize>,
    pub no_gzip: bool,
    pub json: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExportCliReport {
    pub ok: bool,
    pub kind: String,
    pub format: String,
    pub dataset_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset_version: Option<u64>,
    pub output_path: String,
    pub rows_exported: usize,
    pub bytes_written: u64,
    pub latency_ms: u64,
    pub detail: String,
}

/// Offline exporter writing Lance v2.2 cohorts (Parquet, Arrow IPC, CSV, NDJSON, JSON) or 3D NIfTI-1 volumes.
pub async fn run_export_offline(opts: &ExportCliOptions) -> ExportCliReport {
    let started = std::time::Instant::now();
    let make_err = |dataset_uri: String, fmt: String, detail: String| ExportCliReport {
        ok: false,
        kind: opts.kind.as_str().to_string(),
        format: fmt,
        dataset_uri,
        dataset_version: None,
        output_path: opts.output_path.display().to_string(),
        rows_exported: 0,
        bytes_written: 0,
        latency_ms: started.elapsed().as_millis() as u64,
        detail,
    };

    let (storage_scheme, storage_options) = build_storage_options_from_env();
    let store = if let Some(ref wh_uri) = opts.warehouse_uri {
        match DicomLanceStore::from_warehouse_uri(
            wh_uri,
            &storage_scheme,
            opts.tenant_slug.as_deref(),
            storage_options,
            false,
        ) {
            Ok(st) => st,
            Err(err) => {
                return make_err(
                    wh_uri.clone(),
                    opts.format.clone().unwrap_or_default(),
                    err.to_string(),
                );
            }
        }
    } else {
        let resolved_uri = translate_storage_uri(&opts.dataset_uri, &storage_scheme);
        match DicomLanceStore::from_uri(&resolved_uri) {
            Ok(st) => st.with_storage_options(storage_options),
            Err(err) => {
                return make_err(
                    resolved_uri,
                    opts.format.clone().unwrap_or_default(),
                    err.to_string(),
                );
            }
        }
    };

    let resolved_uri = store.root_uri().to_string();
    let (fmt_label, dataset_version, rows_exported, bytes): (String, Option<u64>, usize, Vec<u8>) =
        match opts.kind {
            ExportKind::Series => {
                let raw_fmt = opts.format.as_deref().unwrap_or("parquet");
                let fmt = match crate::export::negotiate_cohort_format(Some(raw_fmt), None) {
                    Ok(f) => f,
                    Err(e) => return make_err(resolved_uri, raw_fmt.to_string(), e),
                };
                let (ver, mut rows) = match store
                    .query_series_rows_at_version(
                        opts.version,
                        opts.study_uid.as_deref(),
                        opts.modality.as_deref(),
                        opts.patient_id.as_deref(),
                    )
                    .await
                {
                    Ok(pair) => pair,
                    Err(e) => return make_err(resolved_uri, fmt.as_str().to_string(), e.to_string()),
                };
                if let Some(tag) = opts
                    .cohort_tag
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    rows.retain(|r| r.cohort_tags.iter().any(|t| t.eq_ignore_ascii_case(tag)));
                }
                if let Some(limit) = opts.limit {
                    rows.truncate(limit.clamp(1, 100_000));
                }
                let encoded = match fmt {
                    crate::export::CohortFormat::Csv => {
                        Ok(crate::export::format_series_cohort_csv(&rows).into_bytes())
                    }
                    crate::export::CohortFormat::Ndjson => {
                        crate::export::format_cohort_ndjson(&rows)
                            .map(String::into_bytes)
                            .map_err(|e| e.to_string())
                    }
                    crate::export::CohortFormat::Json => {
                        serde_json::to_vec_pretty(&rows).map_err(|e| e.to_string())
                    }
                    crate::export::CohortFormat::Parquet => {
                        crate::export::format_series_cohort_parquet(&rows)
                    }
                    crate::export::CohortFormat::ArrowIpc => {
                        crate::export::format_series_cohort_arrow_ipc(&rows)
                    }
                };
                let data = match encoded {
                    Ok(d) => d,
                    Err(e) => return make_err(resolved_uri, fmt.as_str().to_string(), e),
                };
                (fmt.as_str().to_string(), Some(ver), rows.len(), data)
            }
            ExportKind::Frames => {
                let raw_fmt = opts.format.as_deref().unwrap_or("parquet");
                let fmt = match crate::export::negotiate_cohort_format(Some(raw_fmt), None) {
                    Ok(f) => f,
                    Err(e) => return make_err(resolved_uri, raw_fmt.to_string(), e),
                };
                let (ver, rows) = match store
                    .query_frame_cohort_at_version(
                        opts.version,
                        opts.study_uid.as_deref(),
                        opts.series_uid.as_deref(),
                        opts.modality.as_deref(),
                        opts.limit.map(|n| n.clamp(1, 500_000)),
                    )
                    .await
                {
                    Ok(pair) => pair,
                    Err(e) => return make_err(resolved_uri, fmt.as_str().to_string(), e.to_string()),
                };
                let encoded = match fmt {
                    crate::export::CohortFormat::Csv => {
                        Ok(crate::export::format_frames_cohort_csv(&rows).into_bytes())
                    }
                    crate::export::CohortFormat::Ndjson => {
                        crate::export::format_cohort_ndjson(&rows)
                            .map(String::into_bytes)
                            .map_err(|e| e.to_string())
                    }
                    crate::export::CohortFormat::Json => {
                        serde_json::to_vec_pretty(&rows).map_err(|e| e.to_string())
                    }
                    crate::export::CohortFormat::Parquet => {
                        crate::export::format_frames_cohort_parquet(&rows)
                    }
                    crate::export::CohortFormat::ArrowIpc => {
                        crate::export::format_frames_cohort_arrow_ipc(&rows)
                    }
                };
                let data = match encoded {
                    Ok(d) => d,
                    Err(e) => return make_err(resolved_uri, fmt.as_str().to_string(), e),
                };
                (fmt.as_str().to_string(), Some(ver), rows.len(), data)
            }
            ExportKind::Nifti => {
                let gzip = !opts.no_gzip
                    && !matches!(
                        opts.format
                            .as_deref()
                            .map(|s| s.trim().to_ascii_lowercase())
                            .as_deref(),
                        Some("nii" | "uncompressed")
                    );
                let fmt_label = if gzip { "nii.gz" } else { "nii" }.to_string();
                let Some(study_uid) = opts
                    .study_uid
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return make_err(
                        resolved_uri,
                        fmt_label,
                        "NIfTI export requires --study-uid <UID>".to_string(),
                    );
                };
                let Some(series_uid) = opts
                    .series_uid
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return make_err(
                        resolved_uri,
                        fmt_label,
                        "NIfTI export requires --series-uid <UID>".to_string(),
                    );
                };
                let (_series, slices) = match store
                    .read_series_volume_for_nifti(study_uid, series_uid)
                    .await
                {
                    Ok(pair) => pair,
                    Err(e) => return make_err(resolved_uri, fmt_label, e.to_string()),
                };
                let slice_count = slices.len();
                let data = match tokio::task::spawn_blocking(move || {
                    crate::nifti::encode_nifti_volume(&slices, gzip)
                })
                .await
                {
                    Ok(Ok(buf)) => buf,
                    Ok(Err(e)) => return make_err(resolved_uri, fmt_label, e.to_string()),
                    Err(e) => {
                        return make_err(
                            resolved_uri,
                            fmt_label,
                            format!("NIfTI encoding task failed: {e}"),
                        );
                    }
                };
                (fmt_label, None, slice_count, data)
            }
        };

    if let Some(parent) = opts.output_path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                return make_err(
                    resolved_uri,
                    fmt_label,
                    format!("failed creating output directory {}: {e}", parent.display()),
                );
            }
        }
    }
    if let Err(e) = tokio::fs::write(&opts.output_path, &bytes).await {
        return make_err(
            resolved_uri,
            fmt_label,
            format!("failed writing {}: {e}", opts.output_path.display()),
        );
    }

    let bytes_written = bytes.len() as u64;
    ExportCliReport {
        ok: true,
        kind: opts.kind.as_str().to_string(),
        format: fmt_label.clone(),
        dataset_uri: resolved_uri,
        dataset_version,
        output_path: opts.output_path.display().to_string(),
        rows_exported,
        bytes_written,
        latency_ms: started.elapsed().as_millis() as u64,
        detail: format!(
            "exported {rows_exported} {} item(s) as {fmt_label} ({bytes_written} bytes)",
            opts.kind.as_str()
        ),
    }
}

fn print_export_usage() {
    println!(
        "Tomo v{} — Offline Lance Cohort & 3D NIfTI-1 Exporter\n\n\
         USAGE:\n  tomo export [OPTIONS]\n\n\
         OPTIONS:\n  \
           --dataset-uri <URI>        Local path or s3:// / gs:// / az:// Lance URI (default: ./data)\n  \
           --data-dir <PATH>          Alias for --dataset-uri\n  \
           --warehouse-uri <URI>      Lance warehouse root URI (supports storage:// translation)\n  \
           --tenant-slug <SLUG>       Tenant slug for per-tenant warehouse layout (tenant_<slug>)\n  \
           --kind <KIND>              series | frames | nifti (default: series)\n  \
           --format <FMT>             parquet | arrow | csv | ndjson | json | nii.gz | nii (default: parquet)\n  \
           -o, --output <PATH>        Output file path (required)\n  \
           --version <VER>            Optional Lance time-travel snapshot version (series/frames)\n  \
           --study-uid <UID>          Filter by StudyInstanceUID (required for nifti)\n  \
           --series-uid <UID>         Filter by SeriesInstanceUID (required for nifti)\n  \
           --modality <MOD>           Filter by modality (series/frames)\n  \
           --patient-id <ID>          Filter by PatientID (series)\n  \
           --tag <TAG>                Filter by cohort tag (series)\n  \
           --limit <N>                Maximum rows to export (series/frames)\n  \
           --no-gzip                  Write uncompressed .nii instead of .nii.gz (nifti)\n  \
           --json                     Emit structured zero-PHI JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

async fn run_export_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut output_path: Option<PathBuf> = None;
    let mut kind_explicit = false;
    let mut opts = ExportCliOptions {
        dataset_uri: default_dataset_uri(),
        warehouse_uri: std::env::var("LANCE_WAREHOUSE_URI")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        tenant_slug: std::env::var("TENANT_SLUG")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        kind: ExportKind::Series,
        format: None,
        output_path: PathBuf::new(),
        version: None,
        study_uid: None,
        series_uid: None,
        modality: None,
        patient_id: None,
        cohort_tag: None,
        limit: None,
        no_gzip: false,
        json: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_export_usage();
                return Ok(());
            }
            "--data-dir" | "--dataset-uri" => {
                i += 1;
                opts.dataset_uri = args
                    .get(i)
                    .ok_or("missing value after --data-dir / --dataset-uri")?
                    .clone();
            }
            "--warehouse-uri" => {
                i += 1;
                opts.warehouse_uri = Some(
                    args.get(i)
                        .ok_or("missing value after --warehouse-uri")?
                        .clone(),
                );
            }
            "--tenant-slug" => {
                i += 1;
                opts.tenant_slug = Some(
                    args.get(i)
                        .ok_or("missing value after --tenant-slug")?
                        .clone(),
                );
            }
            "--kind" => {
                i += 1;
                let raw = args.get(i).ok_or("missing value after --kind")?;
                opts.kind = ExportKind::parse(raw)?;
                kind_explicit = true;
            }
            "--format" => {
                i += 1;
                opts.format = Some(args.get(i).ok_or("missing value after --format")?.clone());
            }
            "-o" | "--output" => {
                i += 1;
                output_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after -o / --output")?,
                ));
            }
            "--version" => {
                i += 1;
                opts.version = Some(
                    args.get(i)
                        .ok_or("missing value after --version")?
                        .parse()?,
                );
            }
            "--study-uid" => {
                i += 1;
                opts.study_uid = Some(
                    args.get(i)
                        .ok_or("missing value after --study-uid")?
                        .clone(),
                );
            }
            "--series-uid" => {
                i += 1;
                opts.series_uid = Some(
                    args.get(i)
                        .ok_or("missing value after --series-uid")?
                        .clone(),
                );
            }
            "--modality" => {
                i += 1;
                opts.modality = Some(
                    args.get(i)
                        .ok_or("missing value after --modality")?
                        .clone(),
                );
            }
            "--patient-id" => {
                i += 1;
                opts.patient_id = Some(
                    args.get(i)
                        .ok_or("missing value after --patient-id")?
                        .clone(),
                );
            }
            "--tag" => {
                i += 1;
                opts.cohort_tag = Some(args.get(i).ok_or("missing value after --tag")?.clone());
            }
            "--limit" => {
                i += 1;
                opts.limit = Some(
                    args.get(i)
                        .ok_or("missing value after --limit")?
                        .parse()?,
                );
            }
            "--no-gzip" => {
                opts.no_gzip = true;
            }
            "--json" => {
                opts.json = true;
            }
            other => {
                return Err(format!("unknown export option: {other}").into());
            }
        }
        i += 1;
    }

    if !kind_explicit {
        if let Some(ref fmt) = opts.format {
            if matches!(
                fmt.trim().to_ascii_lowercase().as_str(),
                "nifti" | "nii" | "nii.gz"
            ) {
                opts.kind = ExportKind::Nifti;
            }
        }
    }

    let Some(out) = output_path else {
        print_export_usage();
        return Err("missing required -o / --output <PATH>".into());
    };
    opts.output_path = out;

    let report = run_export_offline(&opts).await;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "EXPORT [{}|{}] -> {}: {} rows ({} bytes) [{}ms]: {}",
            report.kind,
            report.format,
            report.output_path,
            report.rows_exported,
            report.bytes_written,
            report.latency_ms,
            report.detail
        );
    }

    if report.ok {
        Ok(())
    } else {
        Err(report.detail.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn startup_security_policy_rejects_static_tokens_when_disabled() {
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        assert!(validate_startup_security_policy(lo, true, true, false, true).is_err());
        assert!(validate_startup_security_policy(lo, true, false, false, true).is_ok());
        assert!(validate_startup_security_policy(lo, false, true, false, true).is_ok());
    }

    #[test]
    fn startup_security_policy_rejects_default_deid_salt_on_non_loopback() {
        let any_v4 = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let lo_v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let lo_v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);

        assert!(validate_startup_security_policy(any_v4, false, false, true, true).is_err());
        assert!(validate_startup_security_policy(any_v4, false, false, true, false).is_ok());
        assert!(validate_startup_security_policy(lo_v4, false, false, true, true).is_ok());
        assert!(validate_startup_security_policy(lo_v6, false, false, true, true).is_ok());
    }

    #[tokio::test]
    async fn doctor_report_verifies_lance_audit_and_detects_tampered_chain_or_bad_json() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let phantom_dir = tmp.path().join("phantoms");
        let audit_path = data_dir.join("audit.ndjson");

        let store = DicomLanceStore::new(&data_dir);
        let files = crate::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
        let raw_files: Vec<bytes::Bytes> = files
            .iter()
            .map(|p| bytes::Bytes::from(std::fs::read(p).unwrap()))
            .collect();
        let parsed = crate::dicom_ingest::parse_dicom_instances(&raw_files).unwrap();
        store.ingest(&parsed).await.unwrap();

        let sink = AuditSink::open(&audit_path).unwrap();
        sink.record("server_start", "ok", None, serde_json::json!({ "port": 8090 }));
        sink.record("study_ingested", "ok", None, serde_json::json!({ "series": 4 }));
        drop(sink);

        let peers_path = data_dir.join("gateway_peers.json");
        let reg = crate::peers::GatewayPeerRegistry::new(
            std::collections::BTreeMap::new(),
            Some(peers_path.clone()),
        )
        .unwrap();
        reg.upsert_runtime("PACS_TEST", "10.0.0.10:104").unwrap();

        let saved_sql = crate::sql::SavedSqlStore::new(Some(data_dir.join("saved_sql_queries.json")))
            .unwrap();
        saved_sql
            .create(crate::sql::CreateSavedSqlRequest {
                name: "Modality counts".to_string(),
                description: None,
                sql: "SELECT modality, COUNT(*) FROM dicom_series GROUP BY modality".to_string(),
            })
            .unwrap();

        let opts = DoctorOptions {
            dataset_uri: data_dir.display().to_string(),
            audit_log_path: Some(audit_path.clone()),
            spool_dir: None,
            worklist_path: None,
            json: true,
        };

        let report = build_doctor_report(&opts).await;
        assert!(report.ok, "expected healthy doctor report: {report:?}");
        assert_eq!(report.lance.status, "ok");
        assert_eq!(report.lance.series_rows, 4);
        assert_eq!(report.lance.frames_rows, 128);
        assert_eq!(report.audit_chain.status, "ok");
        assert!(report.audit_chain.chain_valid);
        assert_eq!(report.audit_chain.total_entries, 2);
        assert_eq!(report.runtime_state.gateway_peers_status, "ok");
        assert_eq!(report.runtime_state.gateway_peers_count, 1);
        assert_eq!(report.runtime_state.saved_sql_status, "ok");
        assert_eq!(report.runtime_state.saved_sql_count, 1);

        // Tamper with audit log -> doctor must fail
        let orig_audit = std::fs::read_to_string(&audit_path).unwrap();
        let tampered = orig_audit.replacen("8090", "9999", 1);
        std::fs::write(&audit_path, &tampered).unwrap();
        let bad_audit = build_doctor_report(&opts).await;
        assert!(!bad_audit.ok);
        assert_eq!(bad_audit.audit_chain.status, "error");
        assert!(!bad_audit.audit_chain.chain_valid);

        // Restore audit log and corrupt gateway_peers.json -> doctor must fail
        std::fs::write(&audit_path, &orig_audit).unwrap();
        std::fs::write(&peers_path, "{ not valid json").unwrap();
        let bad_peers = build_doctor_report(&opts).await;
        assert!(!bad_peers.ok);
        assert_eq!(bad_peers.audit_chain.status, "ok");
        assert_eq!(bad_peers.runtime_state.gateway_peers_status, "error");
    }

    #[test]
    fn send_path_collection_and_stow_url_redaction() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();

        let f_dcm = root.join("nested/slice1.dcm");
        let f_ima = root.join("slice2.IMA");
        let f_noext = root.join("IM0003");
        std::fs::write(&f_dcm, b"dcm").unwrap();
        std::fs::write(&f_ima, b"ima").unwrap();
        std::fs::write(&f_noext, b"raw").unwrap();

        // Ignored files/dirs
        std::fs::write(root.join(".DS_Store"), b"x").unwrap();
        std::fs::write(root.join(".hidden/a.dcm"), b"x").unwrap();
        std::fs::write(root.join("DICOMDIR"), b"x").unwrap();
        std::fs::write(root.join("dicomdir"), b"x").unwrap();
        std::fs::write(root.join("notes.txt"), b"x").unwrap();
        std::fs::write(root.join("meta.json"), b"x").unwrap();

        let collected = collect_send_dicom_paths(&[root.to_path_buf(), f_dcm.clone()]).unwrap();
        let mut expected = vec![f_dcm, f_ima, f_noext];
        expected.sort();
        assert_eq!(collected, expected);

        let missing = root.join("does-not-exist.dcm");
        assert!(collect_send_dicom_paths(&[missing]).is_err());
        assert!(collect_send_dicom_paths(&[]).is_err());

        assert_eq!(
            redact_stow_url_for_report(
                "https://user:secret@pacs.example.org/dicomweb/studies?token=abc"
            ),
            "https://pacs.example.org/dicomweb/studies"
        );
    }

    #[test]
    fn deid_cli_guards_salt_and_disjoint_output_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let input_dir = tmp.path().join("input");
        let phantom_dir = tmp.path().join("phantoms");
        std::fs::create_dir_all(&input_dir).unwrap();
        let generated = crate::phantom::generate_phantom_dicom_files(&phantom_dir).unwrap();
        let sample_file = input_dir.join("slice-0.dcm");
        std::fs::copy(&generated[0], &sample_file).unwrap();

        // 1. Missing salt fails closed unless allow_default_salt is explicitly set
        let missing_salt = run_deid_offline(&DeidCliOptions {
            paths: vec![sample_file.clone()],
            output_dir: Some(tmp.path().join("out-missing-salt")),
            profile: DeidProfile::Basic,
            policy_path: None,
            salt: None,
            uid_root: None,
            allow_default_salt: false,
            dry_run: false,
            json: true,
            mask_pixel_rects: Vec::new(),
            auto_mask_burned_in_banner_pct: None,
        });
        assert!(!missing_salt.ok);
        assert!(missing_salt.detail.contains("default salt"));

        // 2. Output equal to, inside, or parent of input must be rejected
        for bad_out in [
            input_dir.clone(),
            input_dir.join("nested-out"),
            tmp.path().to_path_buf(),
        ] {
            let res = run_deid_offline(&DeidCliOptions {
                paths: vec![input_dir.clone()],
                output_dir: Some(bad_out.clone()),
                profile: DeidProfile::Basic,
                policy_path: None,
                salt: Some("unit-test-salt-secret".to_string()),
                uid_root: None,
                allow_default_salt: false,
                dry_run: false,
                json: true,
                mask_pixel_rects: Vec::new(),
                auto_mask_burned_in_banner_pct: None,
            });
            assert!(
                !res.ok,
                "expected disjoint guard failure for output {}",
                bad_out.display()
            );
            assert!(res.detail.contains("must not equal"));
            assert!(!res.detail.contains("unit-test-salt-secret"));
        }

        // 3. UID path sanitizer blocks traversal and non-UID characters
        assert_eq!(
            sanitize_uid_path_component("../evil/1.2.3", "fallback"),
            "fallback"
        );
        assert_eq!(sanitize_uid_path_component("..", "fallback"), "fallback");
        assert_eq!(sanitize_uid_path_component(".", "fallback"), "fallback");
        assert_eq!(sanitize_uid_path_component("", "fallback"), "fallback");
        assert_eq!(
            sanitize_uid_path_component("2.25.12345_a-b", "fallback"),
            "2.25.12345_a-b"
        );

        // 4. --dry-run succeeds without creating output directory or writing bytes
        let dry_out = tmp.path().join("dry-run-never-created");
        let dry_report = run_deid_offline(&DeidCliOptions {
            paths: vec![sample_file],
            output_dir: Some(dry_out.clone()),
            profile: DeidProfile::Basic,
            policy_path: None,
            salt: None,
            uid_root: None,
            allow_default_salt: true,
            dry_run: true,
            json: true,
            mask_pixel_rects: Vec::new(),
            auto_mask_burned_in_banner_pct: None,
        });
        assert!(dry_report.ok, "expected dry-run success: {dry_report:?}");
        assert!(dry_report.dry_run);
        assert!(dry_report.uses_default_salt);
        assert_eq!(dry_report.files_processed, 1);
        assert_eq!(dry_report.bytes_written, 0);
        assert!(!dry_out.exists());
    }

    #[test]
    fn find_query_builder_levels_and_phi_redaction() {
        assert_eq!(FindLevel::parse("patient").unwrap(), FindLevel::Patient);
        assert_eq!(FindLevel::parse("STUDY").unwrap(), FindLevel::Study);
        assert_eq!(FindLevel::parse("Series").unwrap(), FindLevel::Series);
        assert_eq!(FindLevel::parse("instance").unwrap(), FindLevel::Image);
        assert!(FindLevel::parse("invalid").is_err());

        assert_eq!(
            FindLevel::Patient.sop_class_uid(),
            crate::dimse::PATIENT_ROOT_QR_FIND_UID
        );
        assert_eq!(
            FindLevel::Study.sop_class_uid(),
            crate::dimse::STUDY_ROOT_QR_FIND_UID
        );
        assert_eq!(
            FindLevel::Series.sop_class_uid(),
            crate::dimse::STUDY_ROOT_QR_FIND_UID
        );
        assert_eq!(
            FindLevel::Image.sop_class_uid(),
            crate::dimse::STUDY_ROOT_QR_FIND_UID
        );

        let study_opts = FindOptions {
            target: "127.0.0.1:11112".to_string(),
            calling_ae: "TOMO_FIND".to_string(),
            called_ae: "TOMO".to_string(),
            level: FindLevel::Study,
            patient_id: Some("MRN-1".to_string()),
            patient_name: None,
            accession_number: None,
            study_uid: None,
            series_uid: None,
            sop_uid: None,
            study_date: None,
            modality: Some("CT".to_string()),
            study_description: None,
            series_description: None,
            body_part: None,
            ca_cert_path: None,
            client_cert_path: None,
            client_key_path: None,
            timeout_secs: 15,
            limit: None,
            redact_phi: true,
            json: true,
        };
        let study_q = build_cli_cfind_query(&study_opts);
        assert_eq!(
            study_q
                .element(dicom_dictionary_std::tags::QUERY_RETRIEVE_LEVEL)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "STUDY"
        );
        assert_eq!(
            study_q
                .element(dicom_dictionary_std::tags::MODALITIES_IN_STUDY)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "CT"
        );
        assert!(study_q
            .element_opt(dicom_dictionary_std::tags::MODALITY)
            .unwrap()
            .is_none());

        let mut series_opts = study_opts;
        series_opts.level = FindLevel::Series;
        let series_q = build_cli_cfind_query(&series_opts);
        assert_eq!(
            series_q
                .element(dicom_dictionary_std::tags::MODALITY)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "CT"
        );

        let mut ds = dicom_object::InMemDicomObject::new_empty();
        ds.put_element(dicom_core::DataElement::new(
            dicom_dictionary_std::tags::QUERY_RETRIEVE_LEVEL,
            dicom_core::VR::CS,
            dicom_core::PrimitiveValue::from("STUDY"),
        ));
        ds.put_element(dicom_core::DataElement::new(
            dicom_dictionary_std::tags::PATIENT_ID,
            dicom_core::VR::LO,
            dicom_core::PrimitiveValue::from("SECRET-MRN"),
        ));
        ds.put_element(dicom_core::DataElement::new(
            dicom_dictionary_std::tags::PATIENT_NAME,
            dicom_core::VR::PN,
            dicom_core::PrimitiveValue::from("DOE^JANE"),
        ));
        ds.put_element(dicom_core::DataElement::new(
            dicom_dictionary_std::tags::ACCESSION_NUMBER,
            dicom_core::VR::SH,
            dicom_core::PrimitiveValue::from("ACC-999"),
        ));
        ds.put_element(dicom_core::DataElement::new(
            dicom_dictionary_std::tags::STUDY_INSTANCE_UID,
            dicom_core::VR::UI,
            dicom_core::PrimitiveValue::from("1.2.3.4"),
        ));
        ds.put_element(dicom_core::DataElement::new(
            dicom_dictionary_std::tags::MODALITIES_IN_STUDY,
            dicom_core::VR::CS,
            dicom_core::PrimitiveValue::from("CT\\SR"),
        ));
        ds.put_element(dicom_core::DataElement::new(
            dicom_dictionary_std::tags::NUMBER_OF_STUDY_RELATED_SERIES,
            dicom_core::VR::IS,
            dicom_core::PrimitiveValue::from("3"),
        ));

        let redacted = find_match_from_dataset(&ds, true);
        assert!(redacted.patient_id.is_none());
        assert!(redacted.patient_name.is_none());
        assert!(redacted.accession_number.is_none());
        assert_eq!(redacted.study_instance_uid.as_deref(), Some("1.2.3.4"));
        assert_eq!(redacted.modalities_in_study.as_deref(), Some("CT\\SR"));
        assert_eq!(redacted.number_of_study_related_series, Some(3));

        let full = find_match_from_dataset(&ds, false);
        assert_eq!(full.patient_id.as_deref(), Some("SECRET-MRN"));
        assert_eq!(full.patient_name.as_deref(), Some("DOE^JANE"));
        assert_eq!(full.accession_number.as_deref(), Some("ACC-999"));
    }

    #[test]
    fn get_level_inference_and_uid_validation() {
        assert!(crate::dimse::DEFAULT_C_GET_STORAGE_SOP_CLASSES.len() <= 60);
        assert_eq!(GetLevel::parse("study").unwrap(), GetLevel::Study);
        assert_eq!(GetLevel::parse("SERIES").unwrap(), GetLevel::Series);
        assert_eq!(GetLevel::parse("instance").unwrap(), GetLevel::Image);
        assert!(GetLevel::parse("patient").is_err());

        let base = |study: &str, series: Option<&str>, sop: Option<&str>, level: Option<GetLevel>| {
            GetOptions {
                target: "127.0.0.1:11112".to_string(),
                output_dir: PathBuf::from("/tmp/out"),
                calling_ae: "TOMO_GET".to_string(),
                called_ae: "TOMO".to_string(),
                level,
                study_uid: study.to_string(),
                series_uid: series.map(str::to_string),
                sop_uid: sop.map(str::to_string),
                ca_cert_path: None,
                client_cert_path: None,
                client_key_path: None,
                timeout_secs: 60,
                json: true,
            }
        };

        // Missing study_uid fails
        assert!(resolve_get_level_and_query(&base("", None, None, None)).is_err());

        // Auto-inference
        let (lvl_st, q_st) = resolve_get_level_and_query(&base("1.2.3", None, None, None)).unwrap();
        assert_eq!(lvl_st, GetLevel::Study);
        assert_eq!(
            q_st.element(dicom_dictionary_std::tags::QUERY_RETRIEVE_LEVEL)
                .unwrap()
                .to_str()
                .unwrap()
                .trim(),
            "STUDY"
        );

        let (lvl_sr, _) =
            resolve_get_level_and_query(&base("1.2.3", Some("1.2.3.1"), None, None)).unwrap();
        assert_eq!(lvl_sr, GetLevel::Series);

        let (lvl_im, _) =
            resolve_get_level_and_query(&base("1.2.3", Some("1.2.3.1"), Some("1.2.3.1.1"), None))
                .unwrap();
        assert_eq!(lvl_im, GetLevel::Image);

        // Missing required UIDs for Series / Image fail
        assert!(resolve_get_level_and_query(&base("1.2.3", None, None, Some(GetLevel::Series)))
            .is_err());
        assert!(resolve_get_level_and_query(&base(
            "1.2.3",
            Some("1.2.3.1"),
            None,
            Some(GetLevel::Image)
        ))
        .is_err());
        assert!(
            resolve_get_level_and_query(&base("1.2.3", None, Some("1.2.3.1.1"), None)).is_err()
        );
    }

    #[test]
    fn dump_file_redacts_phi_filters_tags_and_summarizes_pixels() {
        let tmp = tempfile::tempdir().unwrap();
        let phantoms = crate::phantom::generate_phantom_dicom_files(tmp.path()).unwrap();
        let sample = phantoms[0].clone();

        let redacted = run_dump_file(&DumpOptions {
            path: sample.clone(),
            filter_tags: Vec::new(),
            redact_phi: true,
            max_depth: 6,
            json: true,
        });
        assert!(redacted.ok, "expected dump success: {redacted:?}");
        assert!(redacted.phi_redacted);
        let meta = redacted.meta.expect("meta summary present");
        assert!(!meta.transfer_syntax_uid.is_empty());
        assert!(meta.rows.unwrap_or(0) > 0);
        assert!(meta.columns.unwrap_or(0) > 0);
        let pname = redacted
            .elements
            .iter()
            .find(|e| e.keyword == "PatientName")
            .expect("PatientName present");
        assert_eq!(pname.value, "[REDACTED]");
        let pid = redacted
            .elements
            .iter()
            .find(|e| e.keyword == "PatientID")
            .expect("PatientID present");
        assert_eq!(pid.value, "[REDACTED]");
        if let Some(px) = redacted.elements.iter().find(|e| e.keyword == "PixelData") {
            assert!(
                px.value.starts_with("<binary ") || px.value.starts_with("<encapsulated "),
                "unexpected PixelData summary: {}",
                px.value
            );
        }

        let filtered = run_dump_file(&DumpOptions {
            path: sample,
            filter_tags: vec![dicom_dictionary_std::tags::MODALITY],
            redact_phi: false,
            max_depth: 6,
            json: true,
        });
        assert!(filtered.ok);
        assert_eq!(filtered.elements.len(), 1);
        assert_eq!(filtered.elements[0].keyword, "Modality");
    }

    #[tokio::test]
    async fn ingest_cli_guards_default_salt_when_deidentify_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let phantoms = crate::phantom::generate_phantom_dicom_files(&tmp.path().join("p")).unwrap();
        let report = run_ingest_offline(&IngestCliOptions {
            paths: vec![phantoms[0].clone()],
            dataset_uri: tmp.path().join("lake").display().to_string(),
            warehouse_uri: None,
            tenant_slug: None,
            register_lance_namespace: false,
            deidentify: true,
            deid_profile: DeidProfile::Basic,
            deid_policy_path: None,
            deid_salt: None,
            deid_uid_root: None,
            allow_default_salt: false,
            batch_size: 64,
            json: true,
        })
        .await;
        assert!(!report.ok);
        assert!(report.detail.contains("default salt"));
        assert!(!tmp.path().join("lake").exists());
    }

    #[tokio::test]
    async fn export_kind_parsing_and_nifti_requires_study_and_series_uids() {
        assert_eq!(ExportKind::parse("series").unwrap(), ExportKind::Series);
        assert_eq!(ExportKind::parse("FRAMES").unwrap(), ExportKind::Frames);
        assert_eq!(ExportKind::parse("nifti").unwrap(), ExportKind::Nifti);
        assert_eq!(ExportKind::parse("nii").unwrap(), ExportKind::Nifti);
        assert!(ExportKind::parse("invalid").is_err());

        let tmp = tempfile::tempdir().unwrap();
        let no_study = run_export_offline(&ExportCliOptions {
            dataset_uri: tmp.path().display().to_string(),
            warehouse_uri: None,
            tenant_slug: None,
            kind: ExportKind::Nifti,
            format: Some("nii.gz".to_string()),
            output_path: tmp.path().join("out.nii.gz"),
            version: None,
            study_uid: None,
            series_uid: Some("1.2.3.1".to_string()),
            modality: None,
            patient_id: None,
            cohort_tag: None,
            limit: None,
            no_gzip: false,
            json: true,
        })
        .await;
        assert!(!no_study.ok);
        assert!(no_study.detail.contains("study-uid"));

        let no_series = run_export_offline(&ExportCliOptions {
            dataset_uri: tmp.path().display().to_string(),
            warehouse_uri: None,
            tenant_slug: None,
            kind: ExportKind::Nifti,
            format: Some("nii.gz".to_string()),
            output_path: tmp.path().join("out.nii.gz"),
            version: None,
            study_uid: Some("1.2.3".to_string()),
            series_uid: None,
            modality: None,
            patient_id: None,
            cohort_tag: None,
            limit: None,
            no_gzip: false,
            json: true,
        })
        .await;
        assert!(!no_series.ok);
        assert!(no_series.detail.contains("series-uid"));
    }
}
