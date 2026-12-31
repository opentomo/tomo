use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::auth::AuthContext;

pub const GENESIS_PREV_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuditEntry {
    pub seq: u64,
    pub timestamp_unix_ms: u64,
    pub event: String,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_fingerprint: Option<String>,
    pub details: serde_json::Value,
    pub prev_hash: String,
    pub entry_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditTailReport {
    pub enabled: bool,
    pub path: Option<String>,
    pub chain_valid: bool,
    pub total_entries: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub entries: Vec<AuditEntry>,
}

fn canonicalize_json(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => serde_json::to_string(s).unwrap_or_default(),
        serde_json::Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(canonicalize_json).collect();
            format!("[{}]", parts.join(","))
        }
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<&str, &serde_json::Value> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(k, v)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonicalize_json(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

fn format_sha256_hex(bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

#[allow(clippy::too_many_arguments)]
pub fn compute_entry_hash(
    seq: u64,
    timestamp_unix_ms: u64,
    event: &str,
    outcome: &str,
    actor_role: Option<&str>,
    actor_fingerprint: Option<&str>,
    details: &serde_json::Value,
    prev_hash: &str,
) -> String {
    let payload = format!(
        "{{\"seq\":{},\"timestamp_unix_ms\":{},\"event\":{},\"outcome\":{},\"actor_role\":{},\"actor_fingerprint\":{},\"details\":{},\"prev_hash\":{}}}",
        seq,
        timestamp_unix_ms,
        serde_json::to_string(event).unwrap_or_default(),
        serde_json::to_string(outcome).unwrap_or_default(),
        serde_json::to_string(&actor_role).unwrap_or_else(|_| "null".to_string()),
        serde_json::to_string(&actor_fingerprint).unwrap_or_else(|_| "null".to_string()),
        canonicalize_json(details),
        serde_json::to_string(prev_hash).unwrap_or_default(),
    );
    format_sha256_hex(payload.as_bytes())
}

pub fn verify_audit_chain(entries: &[AuditEntry]) -> Result<(), String> {
    let mut expected_prev = GENESIS_PREV_HASH.to_string();

    for (expected_seq, entry) in (1u64..).zip(entries.iter()) {
        if entry.seq != expected_seq {
            return Err(format!(
                "sequence mismatch: expected seq {}, found {}",
                expected_seq, entry.seq
            ));
        }
        if entry.prev_hash != expected_prev {
            return Err(format!(
                "chain break at seq {}: expected prev_hash {}, found {}",
                entry.seq, expected_prev, entry.prev_hash
            ));
        }
        let expected_hash = compute_entry_hash(
            entry.seq,
            entry.timestamp_unix_ms,
            &entry.event,
            &entry.outcome,
            entry.actor_role.as_deref(),
            entry.actor_fingerprint.as_deref(),
            &entry.details,
            &entry.prev_hash,
        );
        if entry.entry_hash != expected_hash {
            return Err(format!(
                "hash mismatch at seq {}: expected {}, found {}",
                entry.seq, expected_hash, entry.entry_hash
            ));
        }
        expected_prev = entry.entry_hash.clone();
    }

    Ok(())
}

/// Streams an audit NDJSON file line-by-line verifying sequence numbers and SHA-256 chaining
/// in O(1) memory while retaining only the last `limit` entries.
pub fn verify_and_tail_audit_file(
    path: &Path,
    limit: usize,
) -> Result<(usize, Vec<AuditEntry>), String> {
    if !path.exists() {
        return Ok((0, Vec::new()));
    }
    let file = File::open(path).map_err(|e| format!("failed opening audit log: {e}"))?;
    let reader = BufReader::new(file);
    let mut expected_prev = GENESIS_PREV_HASH.to_string();
    let mut expected_seq = 1u64;
    let mut total = 0usize;
    let mut tail: VecDeque<AuditEntry> = VecDeque::with_capacity(limit.min(500));

    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res.map_err(|e| format!("failed reading audit line {}: {e}", idx + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: AuditEntry = serde_json::from_str(trimmed)
            .map_err(|e| format!("invalid JSON on audit line {}: {e}", idx + 1))?;
        if entry.seq != expected_seq {
            return Err(format!(
                "sequence mismatch: expected seq {}, found {}",
                expected_seq, entry.seq
            ));
        }
        if entry.prev_hash != expected_prev {
            return Err(format!(
                "chain break at seq {}: expected prev_hash {}, found {}",
                entry.seq, expected_prev, entry.prev_hash
            ));
        }
        let expected_hash = compute_entry_hash(
            entry.seq,
            entry.timestamp_unix_ms,
            &entry.event,
            &entry.outcome,
            entry.actor_role.as_deref(),
            entry.actor_fingerprint.as_deref(),
            &entry.details,
            &entry.prev_hash,
        );
        if entry.entry_hash != expected_hash {
            return Err(format!(
                "hash mismatch at seq {}: expected {}, found {}",
                entry.seq, expected_hash, entry.entry_hash
            ));
        }
        expected_prev = entry.entry_hash.clone();
        expected_seq += 1;
        total += 1;
        if limit > 0 {
            if tail.len() == limit {
                tail.pop_front();
            }
            tail.push_back(entry);
        }
    }
    Ok((total, tail.into_iter().collect()))
}

pub fn verify_audit_file(path: &Path) -> Result<usize, String> {
    verify_and_tail_audit_file(path, 0).map(|(count, _)| count)
}

struct AuditFileState {
    writer: BufWriter<File>,
    next_seq: u64,
    prev_hash: String,
    current_bytes: u64,
}

pub struct AuditSink {
    path: Option<PathBuf>,
    state: Option<Mutex<AuditFileState>>,
    stdout_json: bool,
    max_bytes: Option<u64>,
}

fn is_redacted_phi_key(key: &str) -> bool {
    matches!(
        key,
        "patient_id"
            | "patient_name"
            | "accession_number"
            | "study_date"
            | "study_time"
            | "study_description"
            | "series_description"
            | "device_serial_number"
            | "sr_text"
    )
}

fn is_raw_uid_key(key: &str) -> bool {
    matches!(
        key,
        "study_instance_uid"
            | "series_instance_uid"
            | "sop_instance_uid"
            | "referenced_series_uid"
            | "pr_series_instance_uid"
            | "pr_sop_instance_uid"
            | "sc_series_instance_uid"
            | "sc_sop_instance_uid"
            | "study_uids"
    )
}

fn sanitize_uid_value(val: &serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::String(s) => serde_json::Value::String(format_sha256_hex(s.as_bytes())),
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|v| match v {
                    serde_json::Value::String(s) => {
                        serde_json::Value::String(format_sha256_hex(s.as_bytes()))
                    }
                    other => sanitize_audit_details_zero_phi(other),
                })
                .collect(),
        ),
        other => sanitize_audit_details_zero_phi(other),
    }
}

/// Strips HIPAA Safe-Harbor identifiers and converts raw DICOM UIDs into `<key>_sha256` digests
/// for zero-PHI structured stdout audit logs.
pub fn sanitize_audit_details_zero_phi(details: &serde_json::Value) -> serde_json::Value {
    match details {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if is_redacted_phi_key(k) {
                    out.insert(k.clone(), serde_json::Value::String("[REDACTED]".to_string()));
                } else if is_raw_uid_key(k) {
                    out.insert(format!("{k}_sha256"), sanitize_uid_value(v));
                } else {
                    out.insert(k.clone(), sanitize_audit_details_zero_phi(v));
                }
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(sanitize_audit_details_zero_phi).collect())
        }
        other => other.clone(),
    }
}

/// Formats a zero-PHI structured JSON audit log line for container stdout collectors.
pub fn format_stdout_audit_json(
    timestamp_unix_ms: u64,
    event: &str,
    outcome: &str,
    actor: Option<&AuthContext>,
    details: &serde_json::Value,
) -> String {
    let record = serde_json::json!({
        "audit_tier": "structured_stdout",
        "timestamp_unix_ms": timestamp_unix_ms,
        "event": event,
        "outcome": outcome,
        "actor_role": actor.map(|a| a.role.as_str()),
        "actor_fingerprint": actor.and_then(|a| a.actor_fingerprint.as_deref()),
        "details": sanitize_audit_details_zero_phi(details),
    });
    serde_json::to_string(&record).unwrap_or_default()
}

impl AuditSink {
    pub fn noop() -> Self {
        Self {
            path: None,
            state: None,
            stdout_json: false,
            max_bytes: None,
        }
    }

    pub fn stdout_json_only() -> Self {
        Self {
            path: None,
            state: None,
            stdout_json: true,
            max_bytes: None,
        }
    }

    pub fn with_stdout_json(mut self, enabled: bool) -> Self {
        self.stdout_json = enabled;
        self
    }

    /// Enables size-based audit log rotation when `max_bytes` is `Some(n)` with `n > 0`.
    pub fn with_max_bytes(mut self, max_bytes: Option<u64>) -> Self {
        self.max_bytes = max_bytes.filter(|&n| n > 0);
        self
    }

    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }

        let (_, last_tail) = verify_and_tail_audit_file(&path, 1)
            .map_err(|msg| io::Error::new(io::ErrorKind::InvalidData, msg))?;

        let (next_seq, prev_hash) = match last_tail.last() {
            Some(last) => (last.seq + 1, last.entry_hash.clone()),
            None => (1, GENESIS_PREV_HASH.to_string()),
        };
        let current_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path: Some(path),
            state: Some(Mutex::new(AuditFileState {
                writer: BufWriter::new(file),
                next_seq,
                prev_hash,
                current_bytes,
            })),
            stdout_json: false,
            max_bytes: None,
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.state.is_some() || self.stdout_json
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn record(
        &self,
        event: &str,
        outcome: &str,
        actor: Option<&AuthContext>,
        details: serde_json::Value,
    ) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        if self.stdout_json {
            let line = format_stdout_audit_json(now_ms, event, outcome, actor, &details);
            if !line.is_empty() {
                let mut stdout = io::stdout().lock();
                let _ = writeln!(stdout, "{line}");
            }
        }

        let Some(lock) = &self.state else {
            return;
        };
        let Ok(mut guard) = lock.lock() else {
            tracing::error!(event, "audit sink mutex poisoned");
            return;
        };

        if let (Some(max_bytes), Some(active_path)) = (self.max_bytes, &self.path) {
            if guard.current_bytes >= max_bytes && guard.next_seq > 1 {
                if let Err(err) = self.rotate_locked(&mut guard, active_path, now_ms) {
                    tracing::error!(%err, event, "failed rotating audit log segment");
                }
            }
        }

        let seq = guard.next_seq;
        let prev_hash = guard.prev_hash.clone();
        let actor_role = actor.map(|a| a.role.as_str().to_string());
        let actor_fingerprint = actor.and_then(|a| a.actor_fingerprint.clone());

        let entry_hash = compute_entry_hash(
            seq,
            now_ms,
            event,
            outcome,
            actor_role.as_deref(),
            actor_fingerprint.as_deref(),
            &details,
            &prev_hash,
        );

        let entry = AuditEntry {
            seq,
            timestamp_unix_ms: now_ms,
            event: event.to_string(),
            outcome: outcome.to_string(),
            actor_role,
            actor_fingerprint,
            details,
            prev_hash,
            entry_hash: entry_hash.clone(),
        };

        match serde_json::to_string(&entry) {
            Ok(line) => {
                if let Err(err) = writeln!(guard.writer, "{line}").and_then(|()| guard.writer.flush())
                {
                    tracing::error!(%err, event, seq, "failed persisting durable audit entry");
                    return;
                }
                guard.current_bytes += (line.len() + 1) as u64;
                guard.next_seq = seq + 1;
                guard.prev_hash = entry_hash;
            }
            Err(err) => {
                tracing::error!(%err, event, "failed serializing audit entry");
            }
        }
    }

    fn rotate_locked(
        &self,
        guard: &mut AuditFileState,
        active_path: &Path,
        now_ms: u64,
    ) -> io::Result<()> {
        guard.writer.flush()?;
        let stem = active_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("audit");
        let ext = active_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("ndjson");
        let parent = active_path.parent().unwrap_or_else(|| Path::new("."));

        let mut archive_name = format!("{stem}.{now_ms}.{ext}");
        let mut archive_path = parent.join(&archive_name);
        let mut suffix = 1u32;
        while archive_path.exists() {
            archive_name = format!("{stem}.{now_ms}-{suffix}.{ext}");
            archive_path = parent.join(&archive_name);
            suffix += 1;
        }

        let prev_seq = guard.next_seq.saturating_sub(1);
        let prev_tail_hash = guard.prev_hash.clone();
        std::fs::rename(active_path, &archive_path)?;

        let new_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(active_path)?;
        guard.writer = BufWriter::new(new_file);
        guard.next_seq = 1;
        guard.prev_hash = GENESIS_PREV_HASH.to_string();
        guard.current_bytes = 0;

        let details = serde_json::json!({
            "rotated_from_seq": prev_seq,
            "rotated_from_hash": prev_tail_hash,
            "archive_file": archive_name,
        });
        let checkpoint_hash = compute_entry_hash(
            1,
            now_ms,
            "audit_log_rotated",
            "ok",
            None,
            None,
            &details,
            GENESIS_PREV_HASH,
        );
        let checkpoint = AuditEntry {
            seq: 1,
            timestamp_unix_ms: now_ms,
            event: "audit_log_rotated".to_string(),
            outcome: "ok".to_string(),
            actor_role: None,
            actor_fingerprint: None,
            details,
            prev_hash: GENESIS_PREV_HASH.to_string(),
            entry_hash: checkpoint_hash.clone(),
        };
        if let Ok(line) = serde_json::to_string(&checkpoint) {
            writeln!(guard.writer, "{line}").and_then(|()| guard.writer.flush())?;
            guard.current_bytes += (line.len() + 1) as u64;
            guard.next_seq = 2;
            guard.prev_hash = checkpoint_hash;
        }
        Ok(())
    }

    pub fn read_tail_and_verify(&self, limit: usize) -> AuditTailReport {
        let Some(path) = &self.path else {
            return AuditTailReport {
                enabled: false,
                path: None,
                chain_valid: true,
                total_entries: 0,
                error: None,
                entries: Vec::new(),
            };
        };

        let path_str = Some(path.to_string_lossy().to_string());
        if let Some(lock) = &self.state {
            if let Ok(mut guard) = lock.lock() {
                let _ = guard.writer.flush();
            }
        }

        let capped = limit.clamp(1, 500);
        match verify_and_tail_audit_file(path, capped) {
            Ok((total, entries)) => AuditTailReport {
                enabled: true,
                path: path_str,
                chain_valid: true,
                total_entries: total,
                error: None,
                entries,
            },
            Err(err) => AuditTailReport {
                enabled: true,
                path: path_str,
                chain_valid: false,
                total_entries: 0,
                error: Some(err),
                entries: Vec::new(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Role;

    #[test]
    fn stdout_audit_formatter_redacts_phi_and_hashes_raw_uids() {
        let details = serde_json::json!({
            "study_instance_uid": "1.2.840.99.1",
            "series_instance_uid": "1.2.840.99.1.2",
            "patient_id": "PAT-PHI-123",
            "patient_name": "Doe^Secret",
            "device_serial_number": "SN-4242",
            "modality": "CT",
            "sop_count": 20
        });
        let actor = AuthContext {
            role: Role::Annotate,
            actor_fingerprint: Some("oidc:abcdef012345".to_string()),
            auth_enabled: true,
        };
        let line = format_stdout_audit_json(
            1_765_600_000_000,
            "sc_created",
            "ok",
            Some(&actor),
            &details,
        );
        for forbidden in ["1.2.840.99.1", "PAT-PHI-123", "Doe^Secret", "SN-4242"] {
            assert!(
                !line.contains(forbidden),
                "stdout audit leaked sensitive token {forbidden:?}: {line}"
            );
        }
        let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["audit_tier"], "structured_stdout");
        assert_eq!(parsed["actor_role"], "annotate");
        assert_eq!(parsed["details"]["patient_id"], "[REDACTED]");
        assert_eq!(parsed["details"]["modality"], "CT");
        assert!(parsed["details"]["study_instance_uid_sha256"]
            .as_str()
            .unwrap()
            .len()
            == 64);
    }

    #[test]
    fn streaming_audit_verification_detects_tamper_and_rotation_links_segments() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("audit.ndjson");

        // Trigger rotation with a small byte threshold (1 entry fits, second triggers rotation).
        let sink = AuditSink::open(&path).unwrap().with_max_bytes(Some(250));
        for i in 0..4 {
            sink.record(
                "test_event",
                "ok",
                None,
                serde_json::json!({ "idx": i, "pad": "x".repeat(64) }),
            );
        }

        // Archived segment(s) must exist and every segment must independently verify.
        let mut rotated_files: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|d| d.path()))
            .filter(|p| p != &path && p.extension().and_then(|s| s.to_str()) == Some("ndjson"))
            .collect();
        rotated_files.sort();
        assert!(!rotated_files.is_empty(), "expected at least one rotated audit file");

        for seg in &rotated_files {
            verify_audit_file(seg).expect("archived audit segment must verify cleanly");
        }
        let active_report = sink.read_tail_and_verify(10);
        assert!(active_report.chain_valid, "active segment must verify cleanly");
        assert!(active_report
            .entries
            .iter()
            .any(|e| e.event == "audit_log_rotated"));

        // Verify the latest active rotation checkpoint links to an archived segment tail hash.
        let first_active = &active_report.entries[0];
        assert_eq!(first_active.event, "audit_log_rotated");
        let archive_name = first_active.details["archive_file"].as_str().unwrap();
        let archive_path = dir.path().join(archive_name);
        let (_, archive_tail) = verify_and_tail_audit_file(&archive_path, 1).unwrap();
        assert_eq!(
            first_active.details["rotated_from_hash"].as_str().unwrap(),
            archive_tail[0].entry_hash
        );

        // Tamper detection on streaming verification.
        let raw = std::fs::read_to_string(&path).unwrap();
        let tampered = raw.replacen("audit_log_rotated", "audit_log_tamperd", 1);
        std::fs::write(&path, tampered).unwrap();
        assert!(verify_audit_file(&path).is_err());
    }
}
