use std::path::PathBuf;

use crate::deid::DeidProfile;
use crate::sql::{execute_lance_sql, format_batches, QueryFormat, QueryOptions};
use crate::store::{build_storage_options_from_env, translate_storage_uri, DicomLanceStore};

use super::deid::{build_deid_cli_config, DeidCliOptions};
use super::echo_send::{collect_send_dicom_paths, sanitize_secret_text};
use super::{default_dataset_uri, parse_bool_env};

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

pub(super) async fn run_query_subcommand(
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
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
        deid_profile: opts
            .deidentify
            .then(|| opts.deid_profile.as_str().to_string()),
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
                    return make_err(resolved_uri, format!("failed reading {}: {e}", p.display()));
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
            Ok(Err(e)) => {
                return make_err(resolved_uri, format!("failed parsing DICOM batch: {e}"))
            }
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
            stats
                .series_dataset
                .exists
                .then_some(stats.series_dataset.version),
            stats
                .frames_dataset
                .exists
                .then_some(stats.frames_dataset.version),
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

pub(super) async fn run_ingest_subcommand(
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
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
                opts.deid_uid_root =
                    Some(args.get(i).ok_or("missing value after --uid-root")?.clone());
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
                    Err(e) => {
                        return make_err(resolved_uri, fmt.as_str().to_string(), e.to_string())
                    }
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
                    Err(e) => {
                        return make_err(resolved_uri, fmt.as_str().to_string(), e.to_string())
                    }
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

pub(super) async fn run_export_subcommand(
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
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
                opts.modality = Some(args.get(i).ok_or("missing value after --modality")?.clone());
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
                opts.limit = Some(args.get(i).ok_or("missing value after --limit")?.parse()?);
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
