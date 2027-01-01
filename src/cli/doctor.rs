use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::metrics::AppMetrics;
use crate::store::{build_storage_options_from_env, translate_storage_uri, DicomLanceStore};
use crate::webhooks::WebhookDispatcher;

use super::{compiled_cargo_features, default_dataset_uri};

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
                    path: opts
                        .audit_log_path
                        .as_ref()
                        .map(|p| p.display().to_string()),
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
    let (gateway_peers_status, gateway_peers_count, gateway_peers_error) =
        match local_root.as_ref().map(|r| r.join("gateway_peers.json")) {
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

    let (webhooks_status, webhooks_count, webhooks_error) =
        match local_root.as_ref().map(|r| r.join("webhooks.json")) {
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

pub(super) async fn run_doctor_subcommand(
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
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
        println!(
            "  status:         {}",
            if report.ok { "OK" } else { "ERROR" }
        );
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
