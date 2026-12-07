use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use crate::api::{
    parse_cors_origins, serve_with_config_metrics_audit_webhooks_and_shutdown, ServerConfig,
};
use crate::audit::AuditSink;
use crate::auth::{OidcConfig, Role};
use crate::deid::{DeidConfig, DeidPolicyFile, DeidProfile};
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
use crate::sql::{execute_lance_sql, format_batches, QueryFormat, QueryOptions};
use crate::store::DicomLanceStore;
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
        "Tomo (dicom-lance) v{} — Embedded Apache DataFusion SQL CLI\n\n\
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

    for flag in &raw_args {
        match flag.as_str() {
            "-V" | "--version" => {
                println!("tomo (dicom-lance) {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-h" | "--help" => {
                println!(
                    "Tomo (dicom-lance) v{} — Open Medical Imaging Lakehouse\n\n\
                     USAGE:\n  tomo [OPTIONS]          (or dicom-lance [OPTIONS])\n  tomo query [OPTIONS] <SQL>\n\n\
                     OPTIONS:\n  \
                       --host <ADDR>              HTTP bind address (default: 127.0.0.1)\n  \
                       --port <PORT>              HTTP/DICOMweb port (default: 8090)\n  \
                       --dataset-uri <URI>        Local path or s3:// / gs:// / az:// Lance URI (default: ./data)\n  \
                       --data-dir <PATH>          Alias for --dataset-uri\n  \
                       --seed-on-start            Seed built-in CT/SR/SEG + MR phantoms on boot\n  \
                       --dimse-port <PORT>        Enable DIMSE SCP TCP listener (e.g. 11112)\n  \
                       --dimse-ae-title <AE>      Local DIMSE AE Title (default: DICOMLANCE)\n  \
                       --dimse-move-dest <AE=H:P> Register C-MOVE / HTTP PACS destination (host:port or tls://host:port[?sni=host])\n  \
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
                       --audit-log <PATH>         Enable SHA-256 hash-chained NDJSON audit sink\n  \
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
                       -V, --version              Print version and exit\n  \
                       -h, --help                 Print help and exit",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            _ => {}
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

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
    let mut audit_log_path = std::env::var("AUDIT_LOG_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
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
        .unwrap_or_else(|| "DICOMLANCE".to_string());
    let mut dimse_strict_ae = parse_bool_env("DIMSE_STRICT_AE").unwrap_or(false);
    let mut dimse_move_dests = match std::env::var("DIMSE_MOVE_DESTINATIONS") {
        Ok(raw) => parse_move_destinations(&raw)?,
        Err(_) => std::collections::BTreeMap::new(),
    };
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
            "--audit-log" => {
                if let Some(v) = args.next() {
                    let trimmed = v.trim().to_string();
                    audit_log_path = (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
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
            "--dimse-move-dest" => {
                if let Some(v) = args.next() {
                    for (ae, dst) in parse_move_destinations(&v)? {
                        dimse_move_dests.insert(ae, dst);
                    }
                }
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
        ..default_deid
    };
    if let Some(profile_str) = deid_profile_raw {
        deid = deid.with_profile(DeidProfile::parse(&profile_str)?);
    }
    if let Some(policy_path) = deid_policy_path {
        let policy = DeidPolicyFile::load_from_path(&policy_path)?;
        policy.apply_to_config(&mut deid)?;
    }

    if !static_dir.exists() {
        let crate_dist = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/dist");
        if crate_dist.exists() {
            static_dir = crate_dist;
        }
    }

    let mut store = DicomLanceStore::from_uri(&dataset_uri)?;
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

    let validated_ae = if dimse_port.is_some() {
        Some(validate_ae_title(&dimse_ae_title)?)
    } else {
        None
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

    let oidc = oidc_issuer.map(|issuer| OidcConfig {
        issuer,
        audience: oidc_audience,
        jwks_url: oidc_jwks_url,
        role_claim: oidc_role_claim,
        default_role: oidc_default_role,
        jwks_cache_ttl_secs: oidc_jwks_ttl_secs,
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

    let server_config = ServerConfig {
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
        dimse_tls_enabled: dimse_tls.is_some(),
        dimse_outbound_tls: dimse_outbound_tls.clone(),
        dimse_move_destinations: dimse_move_dests.clone(),
        audit_log_path,
        webhooks: webhooks_cfg,
        ups_auto_enqueue,
        ups_auto_label,
        ups_worklist_path,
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
    let jobs = Arc::new(crate::jobs::JobManager::new());
    let audit = match &server_config.audit_log_path {
        Some(path) => Arc::new(AuditSink::open(path)?),
        None => Arc::new(AuditSink::noop()),
    };
    let webhooks = Arc::new(WebhookDispatcher::new(
        server_config.webhooks.clone(),
        Arc::clone(&metrics),
    ));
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

    let dimse_handle = if let (Some(d_port), Some(ae)) = (dimse_port, validated_ae) {
        let d_addr = SocketAddr::new(dimse_host.unwrap_or(host), d_port);
        let d_listener = tokio::net::TcpListener::bind(d_addr).await?;
        let d_store = Arc::clone(&store_arc);
        let d_metrics = Arc::clone(&metrics);
        let d_shutdown = shutdown_rx.clone();
        let d_cfg = DimseConfig {
            ae_title: ae.clone(),
            strict_ae_title: dimse_strict_ae,
            deid,
            move_destinations: dimse_move_dests.clone(),
            tls: dimse_tls.clone(),
            outbound_tls: dimse_outbound_tls.clone(),
            webhooks: Some(Arc::clone(&webhooks)),
            ..DimseConfig::default()
        };
        let d_audit = Arc::clone(&audit);
        tracing::info!(
            addr = %d_addr,
            ae_title = %ae,
            strict_ae = dimse_strict_ae,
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
    let serve_res = serve_with_config_metrics_audit_webhooks_and_shutdown(
        addr,
        store_arc,
        Some(static_dir),
        seed_on_start,
        server_config,
        metrics,
        jobs,
        audit,
        webhooks,
        shutdown_rx,
    )
    .await;

    let _ = shutdown_tx.send(true);
    if let Some(handle) = dimse_handle {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(12), handle).await;
    }
    serve_res
}
