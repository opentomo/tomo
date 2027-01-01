use std::path::{Path, PathBuf};

use crate::deid::{parse_pixel_mask_rect, DeidConfig, DeidPolicyFile, DeidProfile, PixelMaskRect};

use super::echo_send::{collect_send_dicom_paths, sanitize_secret_text};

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

pub(super) fn sanitize_uid_path_component(raw: &str, fallback: &str) -> String {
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

pub(super) fn build_deid_cli_config(opts: &DeidCliOptions) -> Result<DeidConfig, String> {
    let mut cfg = DeidConfig {
        enabled: true,
        ..DeidConfig::default()
    }
    .with_profile(opts.profile);

    if let Some(salt) = opts
        .salt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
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
        return make_err_report("missing required --output <DIR> (or pass --dry-run)".to_string());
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
            let out_dir = opts
                .output_dir
                .as_ref()
                .expect("validated non-empty output_dir");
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
                    first_error = Some(format!(
                        "failed writing de-identified file #{}: {e}",
                        idx + 1
                    ));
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

pub(super) async fn run_deid_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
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
                opts.uid_root = Some(args.get(i).ok_or("missing value after --uid-root")?.clone());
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
                let raw = args.get(i).ok_or(
                    "missing value after --mask-burned-in-pct / --deid-mask-burned-in-pct",
                )?;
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
