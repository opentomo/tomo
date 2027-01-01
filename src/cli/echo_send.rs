use std::path::{Path, PathBuf};

use crate::dimse::{validate_ae_title, DimseOutboundTlsConfig};
use crate::stow_client::parse_stow_destination_uri;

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

pub(super) async fn run_echo_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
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
            report.calling_ae, report.called_ae, report.target, report.latency_ms, report.detail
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
        let entry = entry.map_err(|e| format!("failed reading entry in {}: {e}", dir.display()))?;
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

pub(super) fn redact_stow_url_for_report(http_url: &str) -> String {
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

pub(super) fn sanitize_secret_text(text: String, secret: Option<&str>) -> String {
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
        detail = format!("C-STORE completed with {files_failed} non-zero status response(s)");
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

pub(super) async fn run_send_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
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
