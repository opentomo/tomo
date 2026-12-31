use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::metrics::AppMetrics;
use crate::store::SeriesSummary;

static NEXT_UPS_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum UpsState {
    #[serde(rename = "SCHEDULED")]
    Scheduled,
    #[serde(rename = "IN PROGRESS")]
    InProgress,
    #[serde(rename = "COMPLETED")]
    Completed,
    #[serde(rename = "CANCELED")]
    Canceled,
}

impl UpsState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "SCHEDULED",
            Self::InProgress => "IN PROGRESS",
            Self::Completed => "COMPLETED",
            Self::Canceled => "CANCELED",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, UpsError> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "SCHEDULED" => Ok(Self::Scheduled),
            "IN PROGRESS" | "IN_PROGRESS" | "INPROGRESS" => Ok(Self::InProgress),
            "COMPLETED" => Ok(Self::Completed),
            "CANCELED" | "CANCELLED" => Ok(Self::Canceled),
            other => Err(UpsError::BadRequest(format!(
                "invalid UPS ProcedureStepState {other:?}: expected SCHEDULED, IN PROGRESS, COMPLETED, or CANCELED"
            ))),
        }
    }

    pub fn is_open(self) -> bool {
        matches!(self, Self::Scheduled | Self::InProgress)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpsPriority {
    #[serde(rename = "HIGH")]
    High,
    #[serde(rename = "MEDIUM")]
    Medium,
    #[serde(rename = "LOW")]
    Low,
}

impl UpsPriority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "HIGH",
            Self::Medium => "MEDIUM",
            Self::Low => "LOW",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, UpsError> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "HIGH" | "STAT" => Ok(Self::High),
            "MEDIUM" | "ROUTINE" => Ok(Self::Medium),
            "LOW" => Ok(Self::Low),
            other => Err(UpsError::BadRequest(format!(
                "invalid UPS priority {other:?}: expected HIGH, MEDIUM, or LOW"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsWorkitem {
    pub workitem_uid: String,
    pub state: UpsState,
    pub transaction_uid: Option<String>,
    pub priority: UpsPriority,
    pub procedure_step_label: String,
    pub worklist_label: String,
    pub study_instance_uid: String,
    pub series_instance_uid: Option<String>,
    pub patient_id: String,
    pub patient_name: String,
    pub modality: String,
    pub assigned_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accession_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_date: Option<String>,
    pub output_summary: Option<String>,
    pub cancellation_reason: Option<String>,
    pub created_at_unix_secs: u64,
    pub updated_at_unix_secs: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreateUpsWorkitemRequest {
    pub workitem_uid: Option<String>,
    pub priority: Option<String>,
    pub procedure_step_label: Option<String>,
    pub worklist_label: Option<String>,
    pub study_instance_uid: Option<String>,
    pub series_instance_uid: Option<String>,
    pub patient_id: Option<String>,
    pub patient_name: Option<String>,
    pub modality: Option<String>,
    pub assigned_to: Option<String>,
    #[serde(default)]
    pub accession_number: Option<String>,
    #[serde(default)]
    pub scheduled_date: Option<String>,
}

/// Performed Procedure Step Status (DICOM PS3.3 C.4.14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MppsStatus {
    #[serde(rename = "IN PROGRESS")]
    InProgress,
    #[serde(rename = "COMPLETED")]
    Completed,
    #[serde(rename = "DISCONTINUED")]
    Discontinued,
}

impl MppsStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "IN PROGRESS",
            Self::Completed => "COMPLETED",
            Self::Discontinued => "DISCONTINUED",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, MppsError> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "IN PROGRESS" | "IN_PROGRESS" | "INPROGRESS" => Ok(Self::InProgress),
            "COMPLETED" => Ok(Self::Completed),
            "DISCONTINUED" => Ok(Self::Discontinued),
            other => Err(MppsError::InvalidStatus(format!(
                "invalid MPPS PerformedProcedureStepStatus {other:?}; expected IN PROGRESS, COMPLETED, or DISCONTINUED"
            ))),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MppsPerformedSeries {
    pub series_instance_uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub performing_physician: Option<String>,
    #[serde(default)]
    pub referenced_instance_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MppsRecord {
    pub mpps_uid: String,
    pub status: MppsStatus,
    pub calling_ae: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub station_ae: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patient_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patient_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_instance_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accession_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_procedure_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procedure_step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procedure_step_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<String>,
    #[serde(default)]
    pub performed_series: Vec<MppsPerformedSeries>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_workitem_uid: Option<String>,
    pub created_at_unix_secs: u64,
    pub updated_at_unix_secs: u64,
}

#[derive(Debug, Clone, Default)]
pub struct CreateMppsRequest {
    pub mpps_uid: Option<String>,
    pub status: Option<MppsStatus>,
    pub calling_ae: String,
    pub station_ae: Option<String>,
    pub modality: Option<String>,
    pub patient_id: Option<String>,
    pub patient_name: Option<String>,
    pub study_instance_uid: Option<String>,
    pub accession_number: Option<String>,
    pub requested_procedure_id: Option<String>,
    pub scheduled_step_id: Option<String>,
    pub procedure_step_id: Option<String>,
    pub procedure_step_description: Option<String>,
    pub start_date: Option<String>,
    pub start_time: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateMppsRequest {
    pub status: Option<MppsStatus>,
    pub end_date: Option<String>,
    pub end_time: Option<String>,
    pub performed_series: Vec<MppsPerformedSeries>,
}

#[derive(Debug, thiserror::Error)]
pub enum MppsError {
    #[error("duplicate MPPS SOP Instance UID: {0}")]
    DuplicateUid(String),
    #[error("MPPS instance not found: {0}")]
    NotFound(String),
    #[error("MPPS instance is already finalized: {0}")]
    AlreadyFinalized(String),
    #[error("{0}")]
    InvalidStatus(String),
    #[error("MPPS persistence error: {0}")]
    Io(String),
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChangeUpsStateRequest {
    pub state: String,
    pub transaction_uid: Option<String>,
    pub assigned_to: Option<String>,
    pub output_summary: Option<String>,
    pub cancellation_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpsFilter {
    pub state: Option<UpsState>,
    pub priority: Option<UpsPriority>,
    pub worklist_label: Option<String>,
    pub study_instance_uid: Option<String>,
    pub patient_id: Option<String>,
    pub modality: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum UpsError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn next_uid() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let seq = NEXT_UPS_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("2.25.{nanos}{seq}")
}

fn validate_uid_token(raw: &str, field: &str) -> Result<String, UpsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return Err(UpsError::BadRequest(format!(
            "invalid DICOM UID in {field}: {trimmed:?}"
        )));
    }
    Ok(trimmed.to_string())
}

#[derive(Debug)]
pub struct UpsWorklist {
    items: RwLock<BTreeMap<String, UpsWorkitem>>,
    persist_path: Option<PathBuf>,
    mpps: RwLock<BTreeMap<String, MppsRecord>>,
    mpps_persist_path: Option<PathBuf>,
    auto_enqueue: bool,
    auto_label: String,
    metrics: Arc<AppMetrics>,
}

impl UpsWorklist {
    pub fn noop() -> Self {
        Self::new(None, false, "AI_TRIAGE".to_string(), Arc::new(AppMetrics::new()))
            .expect("in-memory UPS worklist never fails initialization")
    }

    pub fn new(
        persist_path: Option<PathBuf>,
        auto_enqueue: bool,
        auto_label: String,
        metrics: Arc<AppMetrics>,
    ) -> Result<Self, UpsError> {
        let mut initial = BTreeMap::new();
        if let Some(path) = persist_path.as_deref() {
            if path.exists() {
                let raw = std::fs::read_to_string(path).map_err(|e| {
                    UpsError::BadRequest(format!(
                        "failed reading persisted worklist {}: {e}",
                        path.display()
                    ))
                })?;
                if !raw.trim().is_empty() {
                    let loaded: Vec<UpsWorkitem> = serde_json::from_str(&raw).map_err(|e| {
                        UpsError::BadRequest(format!(
                            "invalid JSON in persisted worklist {}: {e}",
                            path.display()
                        ))
                    })?;
                    for item in loaded {
                        initial.insert(item.workitem_uid.clone(), item);
                    }
                }
            }
        }
        let mpps_persist_path = persist_path
            .as_ref()
            .map(|p| p.with_file_name("mpps_records.json"));
        let mut initial_mpps = BTreeMap::new();
        if let Some(mp_path) = mpps_persist_path.as_deref() {
            if mp_path.exists() {
                let raw = std::fs::read_to_string(mp_path).map_err(|e| {
                    UpsError::BadRequest(format!(
                        "failed reading persisted MPPS records {}: {e}",
                        mp_path.display()
                    ))
                })?;
                if !raw.trim().is_empty() {
                    let loaded: Vec<MppsRecord> = serde_json::from_str(&raw).map_err(|e| {
                        UpsError::BadRequest(format!(
                            "invalid JSON in persisted MPPS records {}: {e}",
                            mp_path.display()
                        ))
                    })?;
                    for rec in loaded {
                        initial_mpps.insert(rec.mpps_uid.clone(), rec);
                    }
                }
            }
        }
        let clean_label = {
            let t = auto_label.trim();
            if t.is_empty() {
                "AI_TRIAGE".to_string()
            } else {
                t.to_string()
            }
        };
        let list = Self {
            items: RwLock::new(initial),
            persist_path,
            mpps: RwLock::new(initial_mpps),
            mpps_persist_path,
            auto_enqueue,
            auto_label: clean_label,
            metrics,
        };
        list.sync_metrics();
        Ok(list)
    }

    fn persist_mpps_locked(&self, map: &BTreeMap<String, MppsRecord>) -> Result<(), MppsError> {
        let Some(path) = self.mpps_persist_path.as_deref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    MppsError::Io(format!(
                        "failed creating MPPS dir {}: {e}",
                        parent.display()
                    ))
                })?;
            }
        }
        let records: Vec<&MppsRecord> = map.values().collect();
        let json = serde_json::to_vec_pretty(&records)
            .map_err(|e| MppsError::Io(format!("failed serializing MPPS records: {e}")))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(|e| {
            MppsError::Io(format!("failed writing MPPS temp file {}: {e}", tmp.display()))
        })?;
        std::fs::rename(&tmp, path).map_err(|e| {
            MppsError::Io(format!("failed committing MPPS file {}: {e}", path.display()))
        })?;
        Ok(())
    }

    pub fn create_mpps(&self, req: CreateMppsRequest) -> Result<MppsRecord, MppsError> {
        let status = req.status.unwrap_or(MppsStatus::InProgress);
        if status != MppsStatus::InProgress {
            return Err(MppsError::InvalidStatus(format!(
                "MPPS N-CREATE requires status IN PROGRESS, got {}",
                status.as_str()
            )));
        }
        let mpps_uid = req
            .mpps_uid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(next_uid);
        let now = now_unix_secs();

        // Check duplicate UID first before mutating worklist state.
        {
            let mpps_guard = self.mpps.read().expect("MPPS lock poisoned");
            if mpps_guard.contains_key(&mpps_uid) {
                return Err(MppsError::DuplicateUid(mpps_uid));
            }
        }

        // Auto-link & transition a matching SCHEDULED UPS workitem to IN PROGRESS.
        let mut linked_workitem_uid = None;
        {
            let mut items_guard = self.items.write().expect("UPS worklist lock poisoned");
            let req_proc_id = req.requested_procedure_id.as_deref().map(str::trim);
            let sched_step_id = req.scheduled_step_id.as_deref().map(str::trim);
            let study_uid = req
                .study_instance_uid
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let matched_uid = items_guard
                .values()
                .find(|w| {
                    w.state == UpsState::Scheduled
                        && (req_proc_id.is_some_and(|id| !id.is_empty() && w.workitem_uid == id)
                            || sched_step_id
                                .is_some_and(|id| !id.is_empty() && w.workitem_uid == id)
                            || study_uid.is_some_and(|su| w.study_instance_uid == su))
                })
                .map(|w| w.workitem_uid.clone());

            if let Some(wuid) = matched_uid {
                if let Some(item) = items_guard.get_mut(&wuid) {
                    item.state = UpsState::InProgress;
                    item.transaction_uid = Some(mpps_uid.clone());
                    item.updated_at_unix_secs = now;
                    linked_workitem_uid = Some(wuid);
                    let _ = self.persist_locked(&items_guard);
                    self.metrics.record_ups_transition(
                        UpsState::Scheduled.as_str(),
                        UpsState::InProgress.as_str(),
                    );
                }
            }
        }
        if linked_workitem_uid.is_some() {
            self.sync_metrics();
        }

        let record = MppsRecord {
            mpps_uid: mpps_uid.clone(),
            status,
            calling_ae: req.calling_ae,
            station_ae: req.station_ae,
            modality: req.modality,
            patient_id: req.patient_id,
            patient_name: req.patient_name,
            study_instance_uid: req.study_instance_uid,
            accession_number: req.accession_number,
            requested_procedure_id: req.requested_procedure_id,
            scheduled_step_id: req.scheduled_step_id,
            procedure_step_id: req.procedure_step_id,
            procedure_step_description: req.procedure_step_description,
            start_date: req.start_date,
            start_time: req.start_time,
            end_date: None,
            end_time: None,
            performed_series: Vec::new(),
            linked_workitem_uid,
            created_at_unix_secs: now,
            updated_at_unix_secs: now,
        };

        let mut mpps_guard = self.mpps.write().expect("MPPS lock poisoned");
        if mpps_guard.contains_key(&mpps_uid) {
            return Err(MppsError::DuplicateUid(mpps_uid));
        }
        mpps_guard.insert(mpps_uid, record.clone());
        self.persist_mpps_locked(&mpps_guard)?;
        Ok(record)
    }

    pub fn update_mpps(
        &self,
        mpps_uid: &str,
        update: UpdateMppsRequest,
    ) -> Result<MppsRecord, MppsError> {
        let now = now_unix_secs();
        let updated = {
            let mut mpps_guard = self.mpps.write().expect("MPPS lock poisoned");
            let Some(existing) = mpps_guard.get_mut(mpps_uid) else {
                return Err(MppsError::NotFound(mpps_uid.to_string()));
            };
            if matches!(existing.status, MppsStatus::Completed | MppsStatus::Discontinued) {
                return Err(MppsError::AlreadyFinalized(mpps_uid.to_string()));
            }
            if let Some(new_status) = update.status {
                existing.status = new_status;
            }
            if update.end_date.is_some() {
                existing.end_date = update.end_date;
            }
            if update.end_time.is_some() {
                existing.end_time = update.end_time;
            }
            if !update.performed_series.is_empty() {
                existing.performed_series = update.performed_series;
            }
            existing.updated_at_unix_secs = now;
            let snap = existing.clone();
            self.persist_mpps_locked(&mpps_guard)?;
            snap
        };

        if matches!(updated.status, MppsStatus::Completed | MppsStatus::Discontinued) {
            let mut transitioned = false;
            {
                let mut items_guard = self.items.write().expect("UPS worklist lock poisoned");
                let target_uid = updated
                    .linked_workitem_uid
                    .clone()
                    .or_else(|| {
                        items_guard
                            .values()
                            .find(|w| {
                                w.state == UpsState::InProgress
                                    && (w.transaction_uid.as_deref() == Some(mpps_uid)
                                        || updated
                                            .study_instance_uid
                                            .as_deref()
                                            .is_some_and(|su| !su.is_empty() && w.study_instance_uid == su))
                            })
                            .map(|w| w.workitem_uid.clone())
                    });
                if let Some(wuid) = target_uid {
                    if let Some(item) = items_guard.get_mut(&wuid) {
                        if item.state == UpsState::InProgress {
                            let new_state = match updated.status {
                                MppsStatus::Completed => UpsState::Completed,
                                MppsStatus::Discontinued => {
                                    item.cancellation_reason =
                                        Some("MPPS DISCONTINUED".to_string());
                                    UpsState::Canceled
                                }
                                MppsStatus::InProgress => UpsState::InProgress,
                            };
                            item.state = new_state;
                            item.updated_at_unix_secs = now;
                            let _ = self.persist_locked(&items_guard);
                            self.metrics.record_ups_transition(
                                UpsState::InProgress.as_str(),
                                new_state.as_str(),
                            );
                            transitioned = true;
                        }
                    }
                }
            }
            if transitioned {
                self.sync_metrics();
            }
        }

        Ok(updated)
    }

    pub fn get_mpps(&self, mpps_uid: &str) -> Option<MppsRecord> {
        self.mpps
            .read()
            .expect("MPPS lock poisoned")
            .get(mpps_uid)
            .cloned()
    }

    pub fn list_mpps(&self, status: Option<MppsStatus>) -> Vec<MppsRecord> {
        let mut out: Vec<MppsRecord> = self
            .mpps
            .read()
            .expect("MPPS lock poisoned")
            .values()
            .filter(|r| status.is_none_or(|st| r.status == st))
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.updated_at_unix_secs
                .cmp(&a.updated_at_unix_secs)
                .then_with(|| a.mpps_uid.cmp(&b.mpps_uid))
        });
        out
    }

    pub fn auto_enqueue_enabled(&self) -> bool {
        self.auto_enqueue
    }

    pub fn auto_label(&self) -> &str {
        &self.auto_label
    }

    fn persist_locked(&self, map: &BTreeMap<String, UpsWorkitem>) -> Result<(), UpsError> {
        let Some(path) = self.persist_path.as_deref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    UpsError::BadRequest(format!(
                        "failed creating worklist dir {}: {e}",
                        parent.display()
                    ))
                })?;
            }
        }
        let ordered: Vec<&UpsWorkitem> = map.values().collect();
        let json_bytes = serde_json::to_vec_pretty(&ordered).map_err(|e| {
            UpsError::BadRequest(format!("failed serializing UPS worklist: {e}"))
        })?;
        let tmp_path = path.with_extension("json.tmp");
        std::fs::write(&tmp_path, json_bytes).map_err(|e| {
            UpsError::BadRequest(format!(
                "failed writing temp worklist {}: {e}",
                tmp_path.display()
            ))
        })?;
        std::fs::rename(&tmp_path, path).map_err(|e| {
            UpsError::BadRequest(format!(
                "failed persisting worklist {}: {e}",
                path.display()
            ))
        })?;
        Ok(())
    }

    fn sync_metrics(&self) {
        if let Ok(guard) = self.items.read() {
            Self::update_metrics_from_map(&self.metrics, &guard);
        }
    }

    fn update_metrics_from_map(metrics: &AppMetrics, map: &BTreeMap<String, UpsWorkitem>) {
        let mut scheduled = 0usize;
        let mut in_progress = 0usize;
        let mut completed = 0usize;
        let mut canceled = 0usize;
        for item in map.values() {
            match item.state {
                UpsState::Scheduled => scheduled += 1,
                UpsState::InProgress => in_progress += 1,
                UpsState::Completed => completed += 1,
                UpsState::Canceled => canceled += 1,
            }
        }
        metrics.set_ups_counts(scheduled, in_progress, completed, canceled);
    }

    pub fn open_count(&self) -> usize {
        self.items
            .read()
            .map(|guard| guard.values().filter(|w| w.state.is_open()).count())
            .unwrap_or(0)
    }

    pub fn list(&self, filter: &UpsFilter) -> Vec<UpsWorkitem> {
        let Ok(guard) = self.items.read() else {
            return Vec::new();
        };
        let mut out: Vec<UpsWorkitem> = guard
            .values()
            .filter(|w| {
                if let Some(st) = filter.state {
                    if w.state != st {
                        return false;
                    }
                }
                if let Some(pr) = filter.priority {
                    if w.priority != pr {
                        return false;
                    }
                }
                if let Some(lbl) = filter.worklist_label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if !w.worklist_label.eq_ignore_ascii_case(lbl) {
                        return false;
                    }
                }
                if let Some(study) = filter.study_instance_uid.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if w.study_instance_uid != study {
                        return false;
                    }
                }
                if let Some(pid) = filter.patient_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if !w.patient_id.to_ascii_lowercase().contains(&pid.to_ascii_lowercase()) {
                        return false;
                    }
                }
                if let Some(m) = filter.modality.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if !w.modality.eq_ignore_ascii_case(m) {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.created_at_unix_secs
                .cmp(&a.created_at_unix_secs)
                .then_with(|| a.workitem_uid.cmp(&b.workitem_uid))
        });
        out
    }

    pub fn get(&self, workitem_uid: &str) -> Option<UpsWorkitem> {
        let key = workitem_uid.trim();
        self.items
            .read()
            .ok()
            .and_then(|guard| guard.get(key).cloned())
    }

    pub fn create(&self, req: CreateUpsWorkitemRequest) -> Result<UpsWorkitem, UpsError> {
        let workitem_uid = match req.workitem_uid.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(uid) => validate_uid_token(uid, "workitem_uid")?,
            None => next_uid(),
        };
        let study_instance_uid = req
            .study_instance_uid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| UpsError::BadRequest("study_instance_uid is required".to_string()))?
            .to_string();
        let series_instance_uid = req
            .series_instance_uid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let priority = match req.priority.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => UpsPriority::parse(raw)?,
            None => UpsPriority::Medium,
        };
        let procedure_step_label = req
            .procedure_step_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("AI Inference & Clinical Review")
            .to_string();
        let worklist_label = req
            .worklist_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.auto_label)
            .to_string();

        let now = now_unix_secs();
        let item = UpsWorkitem {
            workitem_uid: workitem_uid.clone(),
            state: UpsState::Scheduled,
            transaction_uid: None,
            priority,
            procedure_step_label,
            worklist_label,
            study_instance_uid,
            series_instance_uid,
            patient_id: req.patient_id.unwrap_or_default().trim().to_string(),
            patient_name: req.patient_name.unwrap_or_default().trim().to_string(),
            modality: req
                .modality
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("OT")
                .to_string(),
            assigned_to: req
                .assigned_to
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            accession_number: req
                .accession_number
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            scheduled_date: req
                .scheduled_date
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            output_summary: None,
            cancellation_reason: None,
            created_at_unix_secs: now,
            updated_at_unix_secs: now,
        };

        let mut guard = self
            .items
            .write()
            .map_err(|_| UpsError::BadRequest("worklist lock poisoned".to_string()))?;
        if guard.contains_key(&workitem_uid) {
            return Err(UpsError::Conflict(format!(
                "UPS workitem {workitem_uid} already exists"
            )));
        }
        guard.insert(workitem_uid, item.clone());
        self.persist_locked(&guard)?;
        Self::update_metrics_from_map(&self.metrics, &guard);
        self.metrics
            .record_ups_transition("NONE", UpsState::Scheduled.as_str());
        Ok(item)
    }

    pub fn auto_enqueue_for_series_rows(&self, series_rows: &[SeriesSummary]) -> Vec<UpsWorkitem> {
        if !self.auto_enqueue || series_rows.is_empty() {
            return Vec::new();
        }
        let mut created = Vec::new();
        let Ok(mut guard) = self.items.write() else {
            return Vec::new();
        };

        let now = now_unix_secs();
        for ser in series_rows {
            if ser.modality.eq_ignore_ascii_case("SR")
                || ser.modality.eq_ignore_ascii_case("SEG")
                || ser.modality.eq_ignore_ascii_case("PR")
            {
                continue;
            }
            let already_open = guard.values().any(|existing| {
                existing.state.is_open()
                    && existing.study_instance_uid == ser.study_instance_uid
                    && existing.worklist_label.eq_ignore_ascii_case(&self.auto_label)
            });
            if already_open {
                continue;
            }
            let uid = next_uid();
            let item = UpsWorkitem {
                workitem_uid: uid.clone(),
                state: UpsState::Scheduled,
                transaction_uid: None,
                priority: UpsPriority::Medium,
                procedure_step_label: if ser.series_description.trim().is_empty() {
                    format!("{} Review & AI Triage", ser.modality)
                } else {
                    ser.series_description.clone()
                },
                worklist_label: self.auto_label.clone(),
                study_instance_uid: ser.study_instance_uid.clone(),
                series_instance_uid: Some(ser.series_instance_uid.clone()),
                patient_id: ser.patient_id.clone(),
                patient_name: ser.patient_name.clone(),
                modality: ser.modality.clone(),
                assigned_to: None,
                accession_number: (!ser.accession_number.trim().is_empty())
                    .then(|| ser.accession_number.clone()),
                scheduled_date: (!ser.study_date.trim().is_empty())
                    .then(|| ser.study_date.clone()),
                output_summary: None,
                cancellation_reason: None,
                created_at_unix_secs: now,
                updated_at_unix_secs: now,
            };
            guard.insert(uid, item.clone());
            self.metrics
                .record_ups_transition("AUTO", UpsState::Scheduled.as_str());
            created.push(item);
        }

        if !created.is_empty() {
            let _ = self.persist_locked(&guard);
            Self::update_metrics_from_map(&self.metrics, &guard);
        }
        created
    }

    pub fn change_state(
        &self,
        workitem_uid: &str,
        req: ChangeUpsStateRequest,
        require_explicit_txn_uid: bool,
    ) -> Result<UpsWorkitem, UpsError> {
        let target = UpsState::parse(&req.state)?;
        let key = workitem_uid.trim();
        let mut guard = self
            .items
            .write()
            .map_err(|_| UpsError::BadRequest("worklist lock poisoned".to_string()))?;
        let current = guard
            .get(key)
            .cloned()
            .ok_or_else(|| UpsError::NotFound(format!("UPS workitem not found: {key}")))?;

        let prev_state = current.state;
        let req_txn = req
            .transaction_uid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut updated = current.clone();
        match (prev_state, target) {
            (UpsState::Scheduled, UpsState::InProgress) => {
                let txn = match req_txn {
                    Some(uid) => validate_uid_token(uid, "TransactionUID")?,
                    None if require_explicit_txn_uid => {
                        return Err(UpsError::BadRequest(
                            "TransactionUID (0008,1195) is required to transition SCHEDULED -> IN PROGRESS"
                                .to_string(),
                        ))
                    }
                    None => next_uid(),
                };
                updated.state = UpsState::InProgress;
                updated.transaction_uid = Some(txn);
            }
            (UpsState::Scheduled, UpsState::Canceled) => {
                updated.state = UpsState::Canceled;
                updated.transaction_uid = None;
            }
            (UpsState::Scheduled, UpsState::Completed) => {
                return Err(UpsError::Conflict(
                    "cannot transition directly from SCHEDULED to COMPLETED without IN PROGRESS"
                        .to_string(),
                ));
            }
            (UpsState::Scheduled, UpsState::Scheduled) => {}
            (UpsState::InProgress, UpsState::Completed)
            | (UpsState::InProgress, UpsState::Canceled)
            | (UpsState::InProgress, UpsState::InProgress) => {
                let expected = current.transaction_uid.as_deref().unwrap_or("");
                let provided = req_txn.ok_or_else(|| {
                    UpsError::Conflict(
                        "TransactionUID (0008,1195) is required while workitem is IN PROGRESS"
                            .to_string(),
                    )
                })?;
                if expected != provided {
                    return Err(UpsError::Conflict(format!(
                        "TransactionUID mismatch for workitem {key}"
                    )));
                }
                updated.state = target;
            }
            (UpsState::InProgress, UpsState::Scheduled) => {
                return Err(UpsError::Conflict(
                    "cannot revert IN PROGRESS workitem back to SCHEDULED".to_string(),
                ));
            }
            (UpsState::Completed, _) | (UpsState::Canceled, _) => {
                return Err(UpsError::Conflict(format!(
                    "UPS workitem {key} is already in terminal state {}",
                    prev_state.as_str()
                )));
            }
        }

        if let Some(assignee) = req
            .assigned_to
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            updated.assigned_to = Some(assignee.to_string());
        }
        if let Some(summary) = req
            .output_summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            updated.output_summary = Some(summary.to_string());
        }
        if let Some(reason) = req
            .cancellation_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            updated.cancellation_reason = Some(reason.to_string());
        }
        updated.updated_at_unix_secs = now_unix_secs();

        guard.insert(key.to_string(), updated.clone());
        self.persist_locked(&guard)?;
        Self::update_metrics_from_map(&self.metrics, &guard);
        self.metrics
            .record_ups_transition(prev_state.as_str(), target.as_str());
        Ok(updated)
    }

    /// Handles a UPS-RS cancel request (`POST /dicomweb/workitems/{uid}/cancelrequest`).
    /// Returns `(pending_owner_ack, updated_item)` where `pending_owner_ack == true` corresponds to `202 Accepted`.
    pub fn cancel_request(
        &self,
        workitem_uid: &str,
        reason: Option<&str>,
    ) -> Result<(bool, UpsWorkitem), UpsError> {
        let key = workitem_uid.trim();
        let mut guard = self
            .items
            .write()
            .map_err(|_| UpsError::BadRequest("worklist lock poisoned".to_string()))?;
        let current = guard
            .get(key)
            .cloned()
            .ok_or_else(|| UpsError::NotFound(format!("UPS workitem not found: {key}")))?;

        let mut updated = current.clone();
        if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
            updated.cancellation_reason = Some(r.to_string());
        } else if updated.cancellation_reason.is_none() {
            updated.cancellation_reason = Some("Requested cancellation".to_string());
        }
        updated.updated_at_unix_secs = now_unix_secs();

        let pending_ack = match current.state {
            UpsState::Scheduled => {
                updated.state = UpsState::Canceled;
                self.metrics
                    .record_ups_transition("SCHEDULED", UpsState::Canceled.as_str());
                false
            }
            UpsState::InProgress => true,
            UpsState::Completed | UpsState::Canceled => {
                return Err(UpsError::Conflict(format!(
                    "cannot cancel workitem {key} in terminal state {}",
                    current.state.as_str()
                )));
            }
        };

        guard.insert(key.to_string(), updated.clone());
        self.persist_locked(&guard)?;
        Self::update_metrics_from_map(&self.metrics, &guard);
        Ok((pending_ack, updated))
    }

    pub fn delete(&self, workitem_uid: &str) -> Result<UpsWorkitem, UpsError> {
        let key = workitem_uid.trim();
        let mut guard = self
            .items
            .write()
            .map_err(|_| UpsError::BadRequest("worklist lock poisoned".to_string()))?;
        let removed = guard
            .remove(key)
            .ok_or_else(|| UpsError::NotFound(format!("UPS workitem not found: {key}")))?;
        self.persist_locked(&guard)?;
        Self::update_metrics_from_map(&self.metrics, &guard);
        Ok(removed)
    }
}

fn dicom_json_tag(vr: &str, value: &str) -> Value {
    json!({
        "vr": vr,
        "Value": [value],
    })
}

/// Converts a `UpsWorkitem` into PS3.18 DICOM+JSON attributes.
pub fn workitem_to_dicom_json(item: &UpsWorkitem) -> Value {
    let mut map = Map::new();
    map.insert(
        "00080018".to_string(),
        dicom_json_tag("UI", &item.workitem_uid),
    );
    map.insert(
        "00741000".to_string(),
        dicom_json_tag("CS", item.state.as_str()),
    );
    map.insert(
        "00741200".to_string(),
        dicom_json_tag("CS", item.priority.as_str()),
    );
    map.insert(
        "00741202".to_string(),
        dicom_json_tag("LO", &item.worklist_label),
    );
    map.insert(
        "00741204".to_string(),
        dicom_json_tag("LO", &item.procedure_step_label),
    );
    map.insert(
        "0020000D".to_string(),
        dicom_json_tag("UI", &item.study_instance_uid),
    );
    if let Some(series_uid) = &item.series_instance_uid {
        map.insert("0020000E".to_string(), dicom_json_tag("UI", series_uid));
    }
    if !item.patient_id.is_empty() {
        map.insert(
            "00100020".to_string(),
            dicom_json_tag("LO", &item.patient_id),
        );
    }
    if !item.patient_name.is_empty() {
        map.insert(
            "00100010".to_string(),
            json!({
                "vr": "PN",
                "Value": [{ "Alphabetic": item.patient_name }]
            }),
        );
    }
    if !item.modality.is_empty() {
        map.insert("00080060".to_string(), dicom_json_tag("CS", &item.modality));
    }
    if let Some(txn) = &item.transaction_uid {
        map.insert("00081195".to_string(), dicom_json_tag("UI", txn));
    }
    Value::Object(map)
}

fn dicom_json_first_str(obj: &Map<String, Value>, tag: &str) -> Option<String> {
    let entry = obj.get(tag)?;
    let first = entry.get("Value")?.as_array()?.first()?;
    if let Some(s) = first.as_str() {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    } else if let Some(pn) = first.get("Alphabetic").and_then(|v| v.as_str()) {
        let t = pn.trim();
        (!t.is_empty()).then(|| t.to_string())
    } else {
        None
    }
}

/// Parses a PS3.18 DICOM+JSON workitem payload OR simplified JSON object into `CreateUpsWorkitemRequest`.
pub fn parse_create_ups_payload(
    val: &Value,
    query_uid: Option<&str>,
) -> Result<CreateUpsWorkitemRequest, UpsError> {
    if let Some(arr) = val.as_array() {
        let first = arr.first().ok_or_else(|| {
            UpsError::BadRequest("empty DICOM+JSON workitem array".to_string())
        })?;
        return parse_create_ups_payload(first, query_uid);
    }
    let obj = val
        .as_object()
        .ok_or_else(|| UpsError::BadRequest("workitem payload must be a JSON object".to_string()))?;

    let is_dicom_json = obj.contains_key("0020000D")
        || obj.contains_key("00741000")
        || obj.contains_key("00741200")
        || obj.contains_key("00741204")
        || obj.contains_key("00080018");

    if is_dicom_json {
        Ok(CreateUpsWorkitemRequest {
            workitem_uid: query_uid
                .map(str::to_string)
                .or_else(|| dicom_json_first_str(obj, "00080018")),
            priority: dicom_json_first_str(obj, "00741200"),
            procedure_step_label: dicom_json_first_str(obj, "00741204"),
            worklist_label: dicom_json_first_str(obj, "00741202"),
            study_instance_uid: dicom_json_first_str(obj, "0020000D"),
            series_instance_uid: dicom_json_first_str(obj, "0020000E"),
            patient_id: dicom_json_first_str(obj, "00100020"),
            patient_name: dicom_json_first_str(obj, "00100010"),
            modality: dicom_json_first_str(obj, "00080060"),
            assigned_to: None,
            accession_number: dicom_json_first_str(obj, "00080050"),
            scheduled_date: None,
        })
    } else {
        let mut req: CreateUpsWorkitemRequest = serde_json::from_value(val.clone())
            .map_err(|e| UpsError::BadRequest(format!("invalid workitem JSON: {e}")))?;
        if let Some(q_uid) = query_uid.map(str::trim).filter(|s| !s.is_empty()) {
            req.workitem_uid = Some(q_uid.to_string());
        }
        Ok(req)
    }
}

/// Parses a PS3.18 DICOM+JSON state change payload OR JSON `ChangeUpsStateRequest`.
pub fn parse_ups_state_change_payload(val: &Value) -> Result<ChangeUpsStateRequest, UpsError> {
    if let Some(arr) = val.as_array() {
        let first = arr.first().ok_or_else(|| {
            UpsError::BadRequest("empty DICOM+JSON state change array".to_string())
        })?;
        return parse_ups_state_change_payload(first);
    }
    let obj = val.as_object().ok_or_else(|| {
        UpsError::BadRequest("state change payload must be a JSON object".to_string())
    })?;
    if obj.contains_key("00741000") || obj.contains_key("00081195") {
        let state = dicom_json_first_str(obj, "00741000").ok_or_else(|| {
            UpsError::BadRequest("missing ProcedureStepState (0074,1000)".to_string())
        })?;
        let transaction_uid = dicom_json_first_str(obj, "00081195");
        let cancellation_reason = dicom_json_first_str(obj, "00741238");
        Ok(ChangeUpsStateRequest {
            state,
            transaction_uid,
            assigned_to: None,
            output_summary: None,
            cancellation_reason,
        })
    } else {
        serde_json::from_value(val.clone())
            .map_err(|e| UpsError::BadRequest(format!("invalid state change JSON: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ups_state_machine_enforces_transaction_uid_and_terminal_states() {
        let list = UpsWorklist::noop();
        let created = list
            .create(CreateUpsWorkitemRequest {
                study_instance_uid: Some("1.2.826.0.1.3680043.10.5432.1001".to_string()),
                priority: Some("HIGH".to_string()),
                procedure_step_label: Some("AI Nodule Detection".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(created.state, UpsState::Scheduled);
        assert_eq!(list.open_count(), 1);

        // Cannot jump straight from SCHEDULED -> COMPLETED
        assert!(matches!(
            list.change_state(
                &created.workitem_uid,
                ChangeUpsStateRequest {
                    state: "COMPLETED".to_string(),
                    transaction_uid: Some("1.2.3.4".to_string()),
                    ..Default::default()
                },
                true,
            ),
            Err(UpsError::Conflict(_))
        ));

        // Transition SCHEDULED -> IN PROGRESS with explicit TransactionUID
        let in_prog = list
            .change_state(
                &created.workitem_uid,
                ChangeUpsStateRequest {
                    state: "IN PROGRESS".to_string(),
                    transaction_uid: Some("2.25.999".to_string()),
                    assigned_to: Some("monai-worker".to_string()),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        assert_eq!(in_prog.state, UpsState::InProgress);
        assert_eq!(in_prog.transaction_uid.as_deref(), Some("2.25.999"));

        // Wrong TransactionUID rejected with 409 Conflict
        assert!(matches!(
            list.change_state(
                &created.workitem_uid,
                ChangeUpsStateRequest {
                    state: "COMPLETED".to_string(),
                    transaction_uid: Some("2.25.111".to_string()),
                    ..Default::default()
                },
                true,
            ),
            Err(UpsError::Conflict(_))
        ));

        // Matching TransactionUID completes cleanly
        let done = list
            .change_state(
                &created.workitem_uid,
                ChangeUpsStateRequest {
                    state: "COMPLETED".to_string(),
                    transaction_uid: Some("2.25.999".to_string()),
                    output_summary: Some("Found 1 RUL nodule (SEG ingested)".to_string()),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        assert_eq!(done.state, UpsState::Completed);
        assert_eq!(list.open_count(), 0);
    }

    #[test]
    fn ups_persistence_reloads_cleanly_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ups.json");
        let list = UpsWorklist::new(
            Some(path.clone()),
            true,
            "AI_TRIAGE".to_string(),
            Arc::new(AppMetrics::new()),
        )
        .unwrap();
        let item = list
            .create(CreateUpsWorkitemRequest {
                workitem_uid: Some("2.25.4242".to_string()),
                study_instance_uid: Some("1.2.3".to_string()),
                patient_id: Some("PAT-9".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(item.workitem_uid, "2.25.4242");

        let reloaded = UpsWorklist::new(
            Some(path),
            true,
            "AI_TRIAGE".to_string(),
            Arc::new(AppMetrics::new()),
        )
        .unwrap();
        let fetched = reloaded.get("2.25.4242").unwrap();
        assert_eq!(fetched.patient_id, "PAT-9");
        let dcm = workitem_to_dicom_json(&fetched);
        let reparsed = parse_create_ups_payload(&dcm, None).unwrap();
        assert_eq!(reparsed.study_instance_uid.as_deref(), Some("1.2.3"));
    }

    #[test]
    fn mpps_lifecycle_persists_syncs_worklist_and_blocks_post_finalization_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ups.json");
        let list = UpsWorklist::new(
            Some(path.clone()),
            false,
            "AI_TRIAGE".to_string(),
            Arc::new(AppMetrics::new()),
        )
        .unwrap();

        let item = list
            .create(CreateUpsWorkitemRequest {
                workitem_uid: Some("2.25.88001".to_string()),
                study_instance_uid: Some("1.2.826.0.1.88001".to_string()),
                patient_id: Some("PAT-MPPS".to_string()),
                modality: Some("CT".to_string()),
                accession_number: Some("ACC-88001".to_string()),
                scheduled_date: Some("20261231".to_string()),
                assigned_to: Some("CT_01".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(item.state, UpsState::Scheduled);

        let rec = list
            .create_mpps(CreateMppsRequest {
                mpps_uid: Some("2.25.99001".to_string()),
                status: Some(MppsStatus::InProgress),
                calling_ae: "CT_01".to_string(),
                station_ae: Some("CT_01".to_string()),
                modality: Some("CT".to_string()),
                study_instance_uid: Some("1.2.826.0.1.88001".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rec.linked_workitem_uid.as_deref(), Some("2.25.88001"));
        assert_eq!(list.get("2.25.88001").unwrap().state, UpsState::InProgress);

        // Reload from disk and verify both UPS workitem and MPPS record persisted.
        let reloaded = UpsWorklist::new(
            Some(path),
            false,
            "AI_TRIAGE".to_string(),
            Arc::new(AppMetrics::new()),
        )
        .unwrap();
        assert_eq!(reloaded.get_mpps("2.25.99001").unwrap().status, MppsStatus::InProgress);

        let completed = reloaded
            .update_mpps(
                "2.25.99001",
                UpdateMppsRequest {
                    status: Some(MppsStatus::Completed),
                    end_date: Some("20261231".to_string()),
                    performed_series: vec![MppsPerformedSeries {
                        series_instance_uid: "1.2.826.0.1.88001.1".to_string(),
                        referenced_instance_count: 16,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(completed.status, MppsStatus::Completed);
        assert_eq!(reloaded.get("2.25.88001").unwrap().state, UpsState::Completed);

        // Finalized MPPS rejects further updates.
        assert!(matches!(
            reloaded.update_mpps(
                "2.25.99001",
                UpdateMppsRequest {
                    status: Some(MppsStatus::Discontinued),
                    ..Default::default()
                },
            ),
            Err(MppsError::AlreadyFinalized(_))
        ));
    }
}
