use std::collections::BTreeSet;

use arrow_array::RecordBatch;
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};

use super::*;

impl DicomLanceStore {
    /// Evaluates policy-driven study retention against `dicom_series.lance`,
    /// preserving any study protected by `exclude_tags`, and optionally deleting
    /// and compacting expired studies.
    pub async fn apply_retention_policy(
        &self,
        policy: &RetentionPolicy,
    ) -> Result<RetentionReport, StoreError> {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let now_unix_days = now_secs.div_euclid(86_400);

        let cutoff_date = resolve_retention_cutoff_date(
            policy.older_than_date.as_deref(),
            policy.max_age_days,
            now_unix_days,
        )?;
        let excluded_tags = normalize_cohort_tags(&policy.exclude_tags)?;
        let modality_filter = policy
            .modality
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("ALL"))
            .map(ToString::to_string);
        if let Some(ref m) = modality_filter {
            validate_sql_literal(m, "modality")?;
        }

        let studies = if let Some(dataset) = self.get_series_dataset().await? {
            if dataset.count_rows(None).await? == 0 {
                Vec::new()
            } else {
                let mut scanner = dataset.scan();
                scanner.project(&Self::series_projection_for(&dataset))?;
                let batches: Vec<RecordBatch> =
                    scanner.try_into_stream().await?.try_collect().await?;
                Self::group_studies(Self::extract_series_rows(&batches, None, false))
            }
        } else {
            Vec::new()
        };

        let (candidates, protected_by_tags) = select_retention_candidates(
            &studies,
            &cutoff_date,
            modality_filter.as_deref(),
            &excluded_tags,
        );
        let matched_studies = candidates.len();

        let mut deleted_studies = 0usize;
        let mut deleted_series = 0u64;
        let mut deleted_frames = 0u64;
        let mut compacted = false;

        if !policy.dry_run {
            for cand in &candidates {
                let rep = self.delete_study(&cand.study_instance_uid).await?;
                deleted_studies += 1;
                deleted_series += rep.series_deleted;
                deleted_frames += rep.frames_deleted;
            }
            if policy.compact_after && deleted_studies > 0 {
                let opts = MaintenanceOptions {
                    retain_versions: policy.retain_versions.max(1),
                    delete_unverified: true,
                    ..MaintenanceOptions::default()
                };
                let _ = self.compact_and_cleanup(&opts).await?;
                compacted = true;
            }
        }

        Ok(RetentionReport {
            dry_run: policy.dry_run,
            cutoff_date,
            excluded_tags,
            matched_studies,
            protected_by_tags,
            deleted_studies,
            deleted_series,
            deleted_frames,
            compacted,
            candidates,
        })
    }
}

fn default_retention_dry_run() -> bool {
    true
}

fn default_retention_retain_versions() -> usize {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionPolicy {
    #[serde(default)]
    pub older_than_date: Option<String>,
    #[serde(default)]
    pub max_age_days: Option<u32>,
    #[serde(default)]
    pub modality: Option<String>,
    #[serde(default)]
    pub exclude_tags: Vec<String>,
    #[serde(default = "default_retention_dry_run")]
    pub dry_run: bool,
    #[serde(default)]
    pub compact_after: bool,
    #[serde(default = "default_retention_retain_versions")]
    pub retain_versions: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            older_than_date: None,
            max_age_days: None,
            modality: None,
            exclude_tags: Vec::new(),
            dry_run: true,
            compact_after: false,
            retain_versions: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionCandidate {
    pub study_instance_uid: String,
    pub patient_id: String,
    pub study_date: String,
    pub modalities: Vec<String>,
    pub series_count: usize,
    pub frame_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionReport {
    pub dry_run: bool,
    pub cutoff_date: String,
    pub excluded_tags: Vec<String>,
    pub matched_studies: usize,
    pub protected_by_tags: usize,
    pub deleted_studies: usize,
    pub deleted_series: u64,
    pub deleted_frames: u64,
    pub compacted: bool,
    pub candidates: Vec<RetentionCandidate>,
}

/// Converts Unix epoch day count to an 8-digit `YYYYMMDD` civil date using Howard Hinnant's algorithm.
pub fn civil_yyyymmdd_from_unix_days(days_since_epoch: i64) -> String {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}{m:02}{d:02}")
}

fn parse_valid_yyyymmdd(raw: &str) -> Result<String, StoreError> {
    let cleaned = raw.trim().replace('-', "");
    if cleaned.len() != 8 || !cleaned.bytes().all(|b| b.is_ascii_digit()) {
        return Err(StoreError::InvalidInput(format!(
            "invalid retention date {raw:?}: expected YYYYMMDD or YYYY-MM-DD"
        )));
    }
    let year: u32 = cleaned[0..4]
        .parse()
        .map_err(|_| StoreError::InvalidInput(format!("invalid retention year in {raw:?}")))?;
    let month: u32 = cleaned[4..6]
        .parse()
        .map_err(|_| StoreError::InvalidInput(format!("invalid retention month in {raw:?}")))?;
    let day: u32 = cleaned[6..8]
        .parse()
        .map_err(|_| StoreError::InvalidInput(format!("invalid retention day in {raw:?}")))?;
    if !(1900..=2999).contains(&year) || !(1..=12).contains(&month) {
        return Err(StoreError::InvalidInput(format!(
            "out-of-range retention date {raw:?}"
        )));
    }
    let is_leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap {
                29
            } else {
                28
            }
        }
        _ => unreachable!(),
    };
    if day < 1 || day > max_day {
        return Err(StoreError::InvalidInput(format!(
            "invalid calendar day in retention date {raw:?}"
        )));
    }
    Ok(cleaned)
}

/// Resolves the strict `YYYYMMDD` cutoff date from optional `older_than_date` and/or `max_age_days`.
pub fn resolve_retention_cutoff_date(
    older_than_date: Option<&str>,
    max_age_days: Option<u32>,
    now_unix_days: i64,
) -> Result<String, StoreError> {
    let explicit = older_than_date
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_valid_yyyymmdd)
        .transpose()?;
    let rolling =
        max_age_days.map(|days| civil_yyyymmdd_from_unix_days(now_unix_days - i64::from(days)));

    match (explicit, rolling) {
        (None, None) => Err(StoreError::InvalidInput(
            "retention policy requires older_than_date and/or max_age_days".to_string(),
        )),
        (Some(d), None) | (None, Some(d)) => Ok(d),
        (Some(d1), Some(d2)) => Ok(d1.min(d2)),
    }
}

/// Selects studies strictly older than `cutoff_yyyymmdd`, skipping any study protected by `exclude_tags`.
pub fn select_retention_candidates(
    studies: &[StudySummary],
    cutoff_yyyymmdd: &str,
    modality: Option<&str>,
    exclude_tags: &[String],
) -> (Vec<RetentionCandidate>, usize) {
    let exclude_set: BTreeSet<String> = exclude_tags
        .iter()
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mod_filter = modality
        .map(str::trim)
        .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("ALL"));

    let mut candidates = Vec::new();
    let mut protected_by_tags = 0usize;

    for study in studies {
        let normalized_date = study.study_date.trim().replace('-', "");
        if normalized_date.len() != 8
            || !normalized_date.bytes().all(|b| b.is_ascii_digit())
            || normalized_date.as_str() >= cutoff_yyyymmdd
        {
            continue;
        }
        if let Some(m) = mod_filter {
            if !study.modalities.iter().any(|sm| sm.eq_ignore_ascii_case(m)) {
                continue;
            }
        }
        if !exclude_set.is_empty()
            && study
                .series
                .iter()
                .any(|s| s.cohort_tags.iter().any(|t| exclude_set.contains(t)))
        {
            protected_by_tags += 1;
            continue;
        }

        let frame_count = study.series.iter().map(|s| i64::from(s.frame_count)).sum();
        candidates.push(RetentionCandidate {
            study_instance_uid: study.study_instance_uid.clone(),
            patient_id: study.patient_id.clone(),
            study_date: normalized_date,
            modalities: study.modalities.clone(),
            series_count: study.series.len(),
            frame_count,
        });
    }

    candidates.sort_by(|a, b| {
        a.study_date
            .cmp(&b.study_date)
            .then_with(|| a.study_instance_uid.cmp(&b.study_instance_uid))
    });
    (candidates, protected_by_tags)
}
