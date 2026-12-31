use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Mutex};

use crate::dimse::{
    parse_move_destination_uri, send_c_store_part10_batch_to_resolved_target,
    DimseOutboundTlsConfig, DIMSE_STATUS_SUCCESS,
};
use crate::metrics::AppMetrics;
use crate::spool::{is_sha256_hex, sha256_hex};
use crate::stow_client::{parse_stow_destination_uri, send_stow_rs_part10_batch};

static NEXT_JOB_SEQ: AtomicU64 = AtomicU64::new(1);

const DEFAULT_MAX_ATTEMPTS: u32 = 5;
const DEFAULT_BASE_BACKOFF_MS: u64 = 1_000;
const DEFAULT_MAX_BACKOFF_MS: u64 = 60_000;
const DEFAULT_SCAN_INTERVAL_MS: u64 = 500;
const DEFAULT_MAX_HISTORY_ENTRIES: usize = 200;
const STATUS_RECENT_LIMIT: usize = 50;
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum OutboundQueueError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub struct OutboundQueueConfig {
    pub queue_dir: PathBuf,
    pub max_attempts: u32,
    pub base_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub scan_interval_ms: u64,
    pub max_history_entries: usize,
}

impl Default for OutboundQueueConfig {
    fn default() -> Self {
        Self {
            queue_dir: PathBuf::from("./outbound-queue"),
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            base_backoff_ms: DEFAULT_BASE_BACKOFF_MS,
            max_backoff_ms: DEFAULT_MAX_BACKOFF_MS,
            scan_interval_ms: DEFAULT_SCAN_INTERVAL_MS,
            max_history_entries: DEFAULT_MAX_HISTORY_ENTRIES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboundJobState {
    Pending,
    Retrying,
    Delivered,
    DeadLetter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboundTransport {
    StowRs,
    DimseCStore,
}

/// Zero-PHI persisted record for an outbound writeback delivery job.
///
/// Raw DICOM UIDs and bearer tokens are never persisted to disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundJobRecord {
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    pub study_uid_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_uid_sha256: Option<String>,
    pub destination_ae: String,
    pub destination_endpoint: String,
    pub transport: OutboundTransport,
    pub state: OutboundJobState,
    pub attempts: u32,
    pub max_attempts: u32,
    pub instance_count: usize,
    pub payload_bytes: u64,
    pub next_attempt_at_ms: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundQueueStatus {
    pub enabled: bool,
    pub queue_dir: String,
    pub pending: usize,
    pub retrying: usize,
    pub delivered: usize,
    pub dead_letter: usize,
    pub recent_jobs: Vec<OutboundJobRecord>,
}

#[derive(Debug, Clone)]
pub struct EnqueueOutboundParams {
    pub idempotency_key: Option<String>,
    pub study_instance_uid: String,
    pub series_instance_uid: Option<String>,
    pub destination_ae: String,
    pub destination_endpoint: String,
    pub transport: OutboundTransport,
    pub bearer_token: Option<String>,
    pub part10_files: Vec<Vec<u8>>,
}

struct OutboundQueueInner {
    jobs: BTreeMap<String, OutboundJobRecord>,
    /// Bearer tokens live strictly in memory for the lifetime of the process and are never persisted.
    ephemeral_tokens: HashMap<String, String>,
    /// Job IDs currently undergoing delivery to prevent duplicate concurrent attempts.
    in_flight: HashSet<String>,
}

/// Durable file-backed WAL queue for asynchronous outbound DICOM writebacks (STOW-RS and DIMSE C-STORE).
pub struct OutboundQueue {
    config: OutboundQueueConfig,
    local_ae: String,
    outbound_tls: Option<DimseOutboundTlsConfig>,
    metrics: Option<Arc<AppMetrics>>,
    inner: Mutex<OutboundQueueInner>,
}

impl std::fmt::Debug for OutboundQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboundQueue")
            .field("queue_dir", &self.config.queue_dir)
            .field("local_ae", &self.local_ae)
            .field("max_attempts", &self.config.max_attempts)
            .finish()
    }
}

impl OutboundQueue {
    pub fn open(
        config: OutboundQueueConfig,
        local_ae: String,
        outbound_tls: Option<DimseOutboundTlsConfig>,
        metrics: Option<Arc<AppMetrics>>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<Arc<Self>, OutboundQueueError> {
        let jobs_dir = config.queue_dir.join("jobs");
        let payloads_dir = config.queue_dir.join("payloads");
        fs::create_dir_all(&jobs_dir)?;
        fs::create_dir_all(&payloads_dir)?;

        let mut loaded_jobs = BTreeMap::new();
        for entry in fs::read_dir(&jobs_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let bytes = fs::read(&path)?;
            let record: OutboundJobRecord = serde_json::from_slice(&bytes)?;
            loaded_jobs.insert(record.job_id.clone(), record);
        }

        let initial_depth = count_active(&loaded_jobs);
        if let Some(ref m) = metrics {
            m.set_outbound_retry_queue_depth(initial_depth);
        }

        let queue = Arc::new(Self {
            config,
            local_ae,
            outbound_tls,
            metrics,
            inner: Mutex::new(OutboundQueueInner {
                jobs: loaded_jobs,
                ephemeral_tokens: HashMap::new(),
                in_flight: HashSet::new(),
            }),
        });

        if queue.config.scan_interval_ms > 0 {
            let worker_q = Arc::clone(&queue);
            let interval_dur = Duration::from_millis(queue.config.scan_interval_ms);
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval_dur);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                        }
                        _ = ticker.tick() => {
                            worker_q.process_due_once().await;
                        }
                    }
                }
            });
        }

        Ok(queue)
    }

    /// Looks up an active (non-`dead_letter`) outbound job matching `idempotency_key`.
    pub async fn find_idempotent(&self, idempotency_key: &str) -> Option<OutboundJobRecord> {
        let key = idempotency_key.trim();
        if key.is_empty() {
            return None;
        }
        let guard = self.inner.lock().await;
        guard
            .jobs
            .values()
            .find(|j| {
                j.idempotency_key.as_deref() == Some(key)
                    && j.state != OutboundJobState::DeadLetter
            })
            .cloned()
    }

    /// Enqueues a durable outbound delivery job.
    ///
    /// Returns `(record, true)` without duplicating payload files when a non-`dead_letter` job
    /// already exists with the same `idempotency_key`.
    pub async fn enqueue(
        &self,
        params: EnqueueOutboundParams,
    ) -> Result<(OutboundJobRecord, bool), OutboundQueueError> {
        if params.part10_files.is_empty() {
            return Err(OutboundQueueError::Invalid(
                "at least one DICOM Part-10 instance is required".to_string(),
            ));
        }

        let clean_key = params
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let sanitized_endpoint = match params.transport {
            OutboundTransport::StowRs => {
                let parsed = parse_stow_destination_uri(&params.destination_endpoint)
                    .map_err(OutboundQueueError::Invalid)?;
                redact_stow_url(&parsed.http_url)?
            }
            OutboundTransport::DimseCStore => {
                let trimmed = params.destination_endpoint.trim();
                parse_move_destination_uri(trimmed).map_err(|e| {
                    OutboundQueueError::Invalid(format!("invalid DIMSE endpoint: {e}"))
                })?;
                trimmed.to_string()
            }
        };

        {
            let guard = self.inner.lock().await;
            if let Some(ref key) = clean_key {
                if let Some(existing) = guard
                    .jobs
                    .values()
                    .find(|j| {
                        j.idempotency_key.as_deref() == Some(key.as_str())
                            && j.state != OutboundJobState::DeadLetter
                    })
                {
                    return Ok((existing.clone(), true));
                }
            }
        }

        let now = now_ms();
        let seq = NEXT_JOB_SEQ.fetch_add(1, Ordering::Relaxed);
        let job_id = format!("out-{now}-{seq}");
        let payload_bytes: u64 = params.part10_files.iter().map(|f| f.len() as u64).sum();
        let instance_count = params.part10_files.len();

        let record = OutboundJobRecord {
            job_id: job_id.clone(),
            idempotency_key: clean_key,
            study_uid_sha256: normalize_uid_sha256(&params.study_instance_uid),
            series_uid_sha256: params
                .series_instance_uid
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(normalize_uid_sha256),
            destination_ae: params.destination_ae.trim().to_string(),
            destination_endpoint: sanitized_endpoint,
            transport: params.transport,
            state: OutboundJobState::Pending,
            attempts: 0,
            max_attempts: self.config.max_attempts.max(1),
            instance_count,
            payload_bytes,
            next_attempt_at_ms: now,
            created_at_ms: now,
            updated_at_ms: now,
            last_error: None,
        };

        let queue_dir = self.config.queue_dir.clone();
        let record_for_disk = record.clone();
        let files = params.part10_files;
        tokio::task::spawn_blocking(move || -> Result<(), OutboundQueueError> {
            let job_payload_dir = payload_dir_for(&queue_dir, &record_for_disk.job_id);
            fs::create_dir_all(&job_payload_dir)?;
            for (idx, bytes) in files.iter().enumerate() {
                let target = job_payload_dir.join(format!("{idx:06}.dcm"));
                write_atomic(&target, bytes)?;
            }
            persist_job_record(&queue_dir, &record_for_disk)?;
            Ok(())
        })
        .await
        .map_err(|e| OutboundQueueError::Invalid(format!("outbound persist task failed: {e}")))??;

        let existing_opt = {
            let mut guard = self.inner.lock().await;
            if let Some(ref key) = record.idempotency_key {
                if let Some(existing) = guard
                    .jobs
                    .values()
                    .find(|j| {
                        j.idempotency_key.as_deref() == Some(key.as_str())
                            && j.state != OutboundJobState::DeadLetter
                    })
                    .cloned()
                {
                    Some(existing)
                } else {
                    if let Some(tok) = params
                        .bearer_token
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                    {
                        guard.ephemeral_tokens.insert(job_id.clone(), tok);
                    }
                    guard.jobs.insert(job_id.clone(), record.clone());
                    self.prune_delivered_history(&mut guard.jobs);
                    if let Some(ref m) = self.metrics {
                        m.set_outbound_retry_queue_depth(count_active(&guard.jobs));
                    }
                    None
                }
            } else {
                if let Some(tok) = params
                    .bearer_token
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                {
                    guard.ephemeral_tokens.insert(job_id.clone(), tok);
                }
                guard.jobs.insert(job_id.clone(), record.clone());
                self.prune_delivered_history(&mut guard.jobs);
                if let Some(ref m) = self.metrics {
                    m.set_outbound_retry_queue_depth(count_active(&guard.jobs));
                }
                None
            }
        };
        if let Some(existing) = existing_opt {
            let queue_dir = self.config.queue_dir.clone();
            let orphan_id = job_id;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = fs::remove_file(job_file_for(&queue_dir, &orphan_id));
                let _ = fs::remove_dir_all(payload_dir_for(&queue_dir, &orphan_id));
            })
            .await;
            return Ok((existing, true));
        }

        Ok((record, false))
    }

    /// Attempts delivery for all due `pending` or `retrying` jobs once.
    /// Returns the number of jobs attempted.
    pub async fn process_due_once(&self) -> usize {
        let now = now_ms();
        let due: Vec<(OutboundJobRecord, Option<String>)> = {
            let mut guard = self.inner.lock().await;
            let selected: Vec<(OutboundJobRecord, Option<String>)> = guard
                .jobs
                .values()
                .filter(|j| {
                    matches!(
                        j.state,
                        OutboundJobState::Pending | OutboundJobState::Retrying
                    ) && j.next_attempt_at_ms <= now
                        && !guard.in_flight.contains(&j.job_id)
                })
                .map(|j| {
                    let tok = guard
                        .ephemeral_tokens
                        .get(&j.job_id)
                        .cloned()
                        .or_else(|| {
                            (j.transport == OutboundTransport::StowRs)
                                .then(|| resolve_env_stow_bearer_token(&j.destination_ae))
                                .flatten()
                        });
                    (j.clone(), tok)
                })
                .collect();
            for (job, _) in &selected {
                guard.in_flight.insert(job.job_id.clone());
            }
            selected
        };

        let attempted = due.len();
        for (job, token) in due {
            let outcome = self.deliver_single_job(&job, token.as_deref()).await;
            self.apply_delivery_outcome(&job.job_id, outcome).await;
        }
        attempted
    }

    /// Re-queues a `dead_letter` job back to `pending` for immediate retry.
    pub async fn retry_job(&self, job_id: &str) -> Result<OutboundJobRecord, OutboundQueueError> {
        let clean_id = validate_job_id(job_id)?;
        let now = now_ms();
        let updated = {
            let mut guard = self.inner.lock().await;
            let Some(job) = guard.jobs.get_mut(&clean_id) else {
                return Err(OutboundQueueError::NotFound(format!(
                    "unknown outbound job: {clean_id}"
                )));
            };
            if job.state != OutboundJobState::DeadLetter {
                return Err(OutboundQueueError::Conflict(format!(
                    "outbound job {clean_id} is not in dead_letter state"
                )));
            }
            job.state = OutboundJobState::Pending;
            job.attempts = 0;
            job.next_attempt_at_ms = now;
            job.updated_at_ms = now;
            job.last_error = None;
            let snapshot = job.clone();
            persist_job_record(&self.config.queue_dir, &snapshot)?;
            let depth = count_active(&guard.jobs);
            if let Some(ref m) = self.metrics {
                m.set_outbound_retry_queue_depth(depth);
            }
            snapshot
        };
        Ok(updated)
    }

    pub async fn status_snapshot(&self) -> OutboundQueueStatus {
        let guard = self.inner.lock().await;
        let mut pending = 0usize;
        let mut retrying = 0usize;
        let mut delivered = 0usize;
        let mut dead_letter = 0usize;
        for job in guard.jobs.values() {
            match job.state {
                OutboundJobState::Pending => pending += 1,
                OutboundJobState::Retrying => retrying += 1,
                OutboundJobState::Delivered => delivered += 1,
                OutboundJobState::DeadLetter => dead_letter += 1,
            }
        }
        let mut recent_jobs: Vec<OutboundJobRecord> = guard.jobs.values().cloned().collect();
        recent_jobs.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| b.job_id.cmp(&a.job_id))
        });
        recent_jobs.truncate(STATUS_RECENT_LIMIT);

        OutboundQueueStatus {
            enabled: true,
            queue_dir: self.config.queue_dir.display().to_string(),
            pending,
            retrying,
            delivered,
            dead_letter,
            recent_jobs,
        }
    }

    async fn deliver_single_job(
        &self,
        job: &OutboundJobRecord,
        bearer_token: Option<&str>,
    ) -> Result<(), String> {
        let queue_dir = self.config.queue_dir.clone();
        let job_id = job.job_id.clone();
        let files = tokio::task::spawn_blocking(move || load_payload_files(&queue_dir, &job_id))
            .await
            .map_err(|e| format!("payload reader task failed: {e}"))?
            .map_err(|e| format!("failed reading staged outbound payloads: {e}"))?;
        if files.is_empty() {
            return Err("no staged Part-10 payload files remain for outbound job".to_string());
        }
        let slices: Vec<&[u8]> = files.iter().map(Vec::as_slice).collect();

        match job.transport {
            OutboundTransport::StowRs => {
                send_stow_rs_part10_batch(
                    &job.destination_endpoint,
                    &slices,
                    bearer_token,
                    DELIVERY_TIMEOUT,
                )
                .await
                .map(|_| ())
            }
            OutboundTransport::DimseCStore => {
                let parsed = parse_move_destination_uri(&job.destination_endpoint)
                    .map_err(|e| format!("invalid DIMSE endpoint: {e}"))?;
                let mut addrs = tokio::net::lookup_host(parsed.address.clone())
                    .await
                    .map_err(|e| format!("DNS lookup failed: {e}"))?;
                let addr = addrs
                    .next()
                    .ok_or_else(|| "no socket addresses resolved for DIMSE destination".to_string())?;
                drop(addrs);
                let statuses = send_c_store_part10_batch_to_resolved_target(
                    addr,
                    &parsed,
                    &self.local_ae,
                    &job.destination_ae,
                    &slices,
                    self.outbound_tls.as_ref(),
                )
                .await
                .map_err(|e| format!("DIMSE C-STORE delivery failed: {e}"))?;
                let failed = statuses
                    .iter()
                    .filter(|&&st| st != DIMSE_STATUS_SUCCESS)
                    .count();
                if failed > 0 {
                    return Err(format!(
                        "{failed} of {} DIMSE C-STORE instances returned non-success status",
                        statuses.len()
                    ));
                }
                Ok(())
            }
        }
    }

    async fn apply_delivery_outcome(&self, job_id: &str, outcome: Result<(), String>) {
        let now = now_ms();
        let cleanup_payload = {
            let mut guard = self.inner.lock().await;
            guard.in_flight.remove(job_id);
            let Some(job) = guard.jobs.get_mut(job_id) else {
                return;
            };
            job.attempts = job.attempts.saturating_add(1);
            job.updated_at_ms = now;

            let (label, cleanup, drop_token) = match outcome {
                Ok(()) => {
                    job.state = OutboundJobState::Delivered;
                    job.last_error = None;
                    ("delivered", true, true)
                }
                Err(err) => {
                    job.last_error = Some(err);
                    if job.attempts >= job.max_attempts {
                        job.state = OutboundJobState::DeadLetter;
                        ("dead_letter", false, true)
                    } else {
                        job.state = OutboundJobState::Retrying;
                        let shift = job.attempts.saturating_sub(1).min(30);
                        let backoff = self
                            .config
                            .base_backoff_ms
                            .saturating_mul(1u64 << shift)
                            .min(self.config.max_backoff_ms);
                        job.next_attempt_at_ms = now.saturating_add(backoff);
                        ("retrying", false, false)
                    }
                }
            };
            let _ = persist_job_record(&self.config.queue_dir, job);
            if drop_token {
                guard.ephemeral_tokens.remove(job_id);
            }
            self.prune_delivered_history(&mut guard.jobs);
            let depth = count_active(&guard.jobs);
            if let Some(ref m) = self.metrics {
                m.record_outbound_delivery(label);
                m.set_outbound_retry_queue_depth(depth);
            }
            cleanup
        };

        if cleanup_payload {
            let pdir = payload_dir_for(&self.config.queue_dir, job_id);
            let _ = tokio::task::spawn_blocking(move || fs::remove_dir_all(pdir)).await;
        }
    }

    fn prune_delivered_history(&self, jobs: &mut BTreeMap<String, OutboundJobRecord>) {
        let mut delivered: Vec<(u64, String)> = jobs
            .values()
            .filter(|j| j.state == OutboundJobState::Delivered)
            .map(|j| (j.updated_at_ms, j.job_id.clone()))
            .collect();
        if delivered.len() <= self.config.max_history_entries {
            return;
        }
        delivered.sort();
        let to_remove = delivered.len() - self.config.max_history_entries;
        for (_, id) in delivered.into_iter().take(to_remove) {
            jobs.remove(&id);
            let _ = fs::remove_file(job_file_for(&self.config.queue_dir, &id));
        }
    }
}

fn count_active(jobs: &BTreeMap<String, OutboundJobRecord>) -> usize {
    jobs.values()
        .filter(|j| matches!(j.state, OutboundJobState::Pending | OutboundJobState::Retrying))
        .count()
}

/// Converts a DICOM AE title into its environment variable key for restart-safe
/// STOW-RS bearer token lookup (`STOW_BEARER_TOKEN_<AE>`).
pub fn normalize_ae_env_key(ae_title: &str) -> String {
    let normalized: String = ae_title
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("STOW_BEARER_TOKEN_{normalized}")
}

/// Resolves a restart-safe outbound STOW-RS bearer token from the process environment:
/// checks `STOW_BEARER_TOKEN_<NORMALIZED_AE>` first, then `STOW_DEFAULT_BEARER_TOKEN`.
pub fn resolve_env_stow_bearer_token(destination_ae: &str) -> Option<String> {
    resolve_env_stow_bearer_token_with(destination_ae, |k| std::env::var(k).ok())
}

fn resolve_env_stow_bearer_token_with<F>(destination_ae: &str, lookup: F) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    let per_ae_key = normalize_ae_env_key(destination_ae);
    lookup(&per_ae_key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            lookup("STOW_DEFAULT_BEARER_TOKEN")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn normalize_uid_sha256(raw: &str) -> String {
    let trimmed = raw.trim();
    if is_sha256_hex(trimmed) {
        trimmed.to_ascii_lowercase()
    } else {
        sha256_hex(trimmed)
    }
}

fn validate_job_id(raw: &str) -> Result<String, OutboundQueueError> {
    let clean = raw.trim();
    if clean.is_empty()
        || !clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(OutboundQueueError::Invalid(format!(
            "invalid outbound job id: {raw:?}"
        )));
    }
    Ok(clean.to_string())
}

fn job_file_for(queue_dir: &Path, job_id: &str) -> PathBuf {
    queue_dir.join("jobs").join(format!("{job_id}.json"))
}

fn payload_dir_for(queue_dir: &Path, job_id: &str) -> PathBuf {
    queue_dir.join("payloads").join(job_id)
}

fn persist_job_record(queue_dir: &Path, record: &OutboundJobRecord) -> Result<(), OutboundQueueError> {
    let path = job_file_for(queue_dir, &record.job_id);
    let bytes = serde_json::to_vec_pretty(record)?;
    write_atomic(&path, &bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), OutboundQueueError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn load_payload_files(queue_dir: &Path, job_id: &str) -> Result<Vec<Vec<u8>>, OutboundQueueError> {
    let dir = payload_dir_for(queue_dir, job_id);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("dcm") {
            paths.push(path);
        }
    }
    paths.sort();
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        out.push(fs::read(p)?);
    }
    Ok(out)
}

fn redact_stow_url(http_url: &str) -> Result<String, OutboundQueueError> {
    let mut parsed = reqwest::Url::parse(http_url)
        .map_err(|e| OutboundQueueError::Invalid(format!("invalid STOW-RS URL: {e}")))?;
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::atomic::AtomicBool;
    use tokio::net::TcpListener;

    #[test]
    fn redacts_stow_url_credentials_and_query() {
        let redacted =
            redact_stow_url("https://user:secret@pacs.example.org/dicomweb/studies?token=abc#frag")
                .unwrap();
        assert_eq!(redacted, "https://pacs.example.org/dicomweb/studies");
    }

    #[test]
    fn normalize_uid_sha256_avoids_double_hashing() {
        let raw = "1.2.3.4.500";
        let digest = sha256_hex(raw);
        assert_eq!(normalize_uid_sha256(raw), digest);
        assert_eq!(normalize_uid_sha256(&digest.to_ascii_uppercase()), digest);
    }

    #[tokio::test]
    async fn idempotency_backoff_dead_letter_retry_and_restart_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let queue_dir = dir.path().join("outbound");
        let metrics = Arc::new(AppMetrics::new());

        let should_succeed = Arc::new(AtomicBool::new(false));
        let srv_ok = Arc::clone(&should_succeed);
        let app = Router::new().route(
            "/studies",
            post(move |_body: axum::body::Bytes| {
                let ok = Arc::clone(&srv_ok);
                async move {
                    if ok.load(Ordering::SeqCst) {
                        (StatusCode::OK, Json(serde_json::json!({})))
                    } else {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"error": "upstream down"})),
                        )
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = OutboundQueueConfig {
            queue_dir: queue_dir.clone(),
            max_attempts: 2,
            base_backoff_ms: 0,
            max_backoff_ms: 0,
            scan_interval_ms: 0, // manual tick for determinism
            max_history_entries: 10,
        };
        let (_tx, rx) = watch::channel(false);
        let queue = OutboundQueue::open(
            cfg.clone(),
            "TOMO_GW".to_string(),
            None,
            Some(Arc::clone(&metrics)),
            rx,
        )
        .unwrap();

        let endpoint = format!("http://{addr}/studies?api_key=should_be_redacted");
        let study_uid = "1.2.3.4.500";
        let (job, deduped) = queue
            .enqueue(EnqueueOutboundParams {
                idempotency_key: Some("idem-1".to_string()),
                study_instance_uid: study_uid.to_string(),
                series_instance_uid: None,
                destination_ae: "PARTNER_STOW".to_string(),
                destination_endpoint: endpoint.clone(),
                transport: OutboundTransport::StowRs,
                bearer_token: Some("super-secret-token".to_string()),
                part10_files: vec![b"DICM-FAKE-PAYLOAD".to_vec()],
            })
            .await
            .unwrap();
        assert!(!deduped);
        assert_eq!(job.state, OutboundJobState::Pending);
        assert_eq!(job.study_uid_sha256, sha256_hex(study_uid));
        assert!(!job.destination_endpoint.contains("should_be_redacted"));

        // Persisted JSON must never contain raw UID or bearer token.
        let disk_json = fs::read_to_string(job_file_for(&queue_dir, &job.job_id)).unwrap();
        assert!(!disk_json.contains(study_uid));
        assert!(!disk_json.contains("super-secret-token"));
        assert!(!disk_json.contains("should_be_redacted"));

        // Duplicate idempotency key returns existing job without re-enqueueing.
        let (dup, was_deduped) = queue
            .enqueue(EnqueueOutboundParams {
                idempotency_key: Some("idem-1".to_string()),
                study_instance_uid: study_uid.to_string(),
                series_instance_uid: None,
                destination_ae: "PARTNER_STOW".to_string(),
                destination_endpoint: endpoint,
                transport: OutboundTransport::StowRs,
                bearer_token: None,
                part10_files: vec![b"DICM-FAKE-PAYLOAD".to_vec()],
            })
            .await
            .unwrap();
        assert!(was_deduped);
        assert_eq!(dup.job_id, job.job_id);

        // Attempt 1 -> Retrying; Attempt 2 -> DeadLetter.
        assert_eq!(queue.process_due_once().await, 1);
        let snap1 = queue.status_snapshot().await;
        assert_eq!(snap1.retrying, 1);

        assert_eq!(queue.process_due_once().await, 1);
        let snap2 = queue.status_snapshot().await;
        assert_eq!(snap2.dead_letter, 1);
        assert_eq!(metrics.gateway_snapshot().outbound_retry_queue_depth, 0);

        // Re-open queue to simulate restart recovery of dead_letter job.
        drop(queue);
        let (_tx2, rx2) = watch::channel(false);
        let reopened = OutboundQueue::open(
            cfg,
            "TOMO_GW".to_string(),
            None,
            Some(Arc::clone(&metrics)),
            rx2,
        )
        .unwrap();
        let snap_reopen = reopened.status_snapshot().await;
        assert_eq!(snap_reopen.dead_letter, 1);

        // Flip upstream healthy, manually retry -> Delivered and payload directory deleted.
        should_succeed.store(true, Ordering::SeqCst);
        let retried = reopened.retry_job(&job.job_id).await.unwrap();
        assert_eq!(retried.state, OutboundJobState::Pending);
        assert_eq!(metrics.gateway_snapshot().outbound_retry_queue_depth, 1);

        assert_eq!(reopened.process_due_once().await, 1);
        let snap_done = reopened.status_snapshot().await;
        assert_eq!(snap_done.delivered, 1);
        assert_eq!(snap_done.dead_letter, 0);
        assert_eq!(metrics.gateway_snapshot().outbound_retry_queue_depth, 0);
        assert!(!payload_dir_for(&queue_dir, &job.job_id).exists());

        server_task.abort();
    }

    #[tokio::test]
    async fn concurrent_enqueue_deduplicates_and_in_flight_prevents_double_delivery() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().unwrap();
        let queue_dir = dir.path().join("outbound");
        let delivery_count = Arc::new(AtomicUsize::new(0));
        let srv_count = Arc::clone(&delivery_count);

        let app = Router::new().route(
            "/studies",
            post(move |_body: axum::body::Bytes| {
                let cnt = Arc::clone(&srv_count);
                async move {
                    cnt.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    (StatusCode::OK, Json(serde_json::json!({})))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = OutboundQueueConfig {
            queue_dir: queue_dir.clone(),
            max_attempts: 2,
            base_backoff_ms: 0,
            max_backoff_ms: 0,
            scan_interval_ms: 0,
            max_history_entries: 10,
        };
        let (_tx, rx) = watch::channel(false);
        let queue = OutboundQueue::open(cfg, "TOMO_GW".to_string(), None, None, rx).unwrap();
        let endpoint = format!("http://{addr}/studies");

        let mk_params = || EnqueueOutboundParams {
            idempotency_key: Some("race-idem-key".to_string()),
            study_instance_uid: "1.2.3.4.900".to_string(),
            series_instance_uid: None,
            destination_ae: "PARTNER_STOW".to_string(),
            destination_endpoint: endpoint.clone(),
            transport: OutboundTransport::StowRs,
            bearer_token: None,
            part10_files: vec![b"DICM-FAKE-PAYLOAD".to_vec()],
        };

        let (r1, r2) = tokio::join!(queue.enqueue(mk_params()), queue.enqueue(mk_params()));
        let (j1, d1) = r1.unwrap();
        let (j2, d2) = r2.unwrap();
        assert_eq!(j1.job_id, j2.job_id);
        assert_ne!(d1, d2, "exactly one concurrent enqueue must deduplicate");

        let job_files = fs::read_dir(queue_dir.join("jobs"))
            .unwrap()
            .filter_map(Result::ok)
            .count();
        let payload_dirs = fs::read_dir(queue_dir.join("payloads"))
            .unwrap()
            .filter_map(Result::ok)
            .count();
        assert_eq!(job_files, 1);
        assert_eq!(payload_dirs, 1);

        let (n1, n2) = tokio::join!(queue.process_due_once(), queue.process_due_once());
        assert_eq!(n1 + n2, 1, "in_flight guard must prevent double delivery");
        assert_eq!(delivery_count.load(Ordering::SeqCst), 1);

        server_task.abort();
    }

    #[test]
    fn stow_bearer_token_env_key_and_fallback_resolution() {
        assert_eq!(normalize_ae_env_key("pacs-west.01"), "STOW_BEARER_TOKEN_PACS_WEST_01");
        assert_eq!(normalize_ae_env_key(" AI_ROUTER "), "STOW_BEARER_TOKEN_AI_ROUTER");

        let tok = resolve_env_stow_bearer_token_with("pacs-west", |k| match k {
            "STOW_BEARER_TOKEN_PACS_WEST" => Some("  per-ae-secret  ".to_string()),
            "STOW_DEFAULT_BEARER_TOKEN" => Some("default-secret".to_string()),
            _ => None,
        });
        assert_eq!(tok.as_deref(), Some("per-ae-secret"));

        let fallback = resolve_env_stow_bearer_token_with("other_ae", |k| match k {
            "STOW_DEFAULT_BEARER_TOKEN" => Some("default-secret".to_string()),
            _ => None,
        });
        assert_eq!(fallback.as_deref(), Some("default-secret"));

        let none = resolve_env_stow_bearer_token_with("other_ae", |_| Some("   ".to_string()));
        assert_eq!(none, None);
    }
}
