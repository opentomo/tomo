use std::collections::BTreeMap;
use std::fmt::Write;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crate::store::StoreStats;

pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";
pub const LATENCY_BUCKETS_SECS: &[f64] = &[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5];

/// Escapes backslash, double-quote, and newline characters for Prometheus label values.
pub fn escape_prom_label_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

/// Normalizes HTTP paths into fixed, low-cardinality Prometheus route labels (never embedding DICOM UIDs).
pub fn classify_http_route(path: &str) -> &'static str {
    match path {
        "/healthz" => "/healthz",
        "/metrics" => "/metrics",
        "/api/openapi.json" => "/api/openapi.json",
        "/api/docs" => "/api/docs",
        "/api/events" => "/api/events",
        "/api/stats" => "/api/stats",
        "/api/audit" => "/api/audit",
        "/api/deid/preview" => "/api/deid/preview",
        "/api/cache/invalidate" => "/api/cache/invalidate",
        "/api/datasets/versions" => "/api/datasets/versions",
        "/api/export/series" => "/api/export/series",
        "/api/export/frames" => "/api/export/frames",
        "/api/search" => "/api/search",
        "/api/tags/bulk" => "/api/tags/bulk",
        "/api/search/by-image" => "/api/search/by-image",
        "/api/sql" => "/api/sql",
        "/api/maintenance/compact" => "/api/maintenance/compact",
        "/api/maintenance/reembed" => "/api/maintenance/reembed",
        "/api/maintenance/retention" => "/api/maintenance/retention",
        "/api/jobs" => "/api/jobs",
        "/api/ingest/seed-phantoms" => "/api/ingest/seed-phantoms",
        "/api/ingest/upload" => "/api/ingest/upload",
        "/api/ingest/directory" => "/api/ingest/directory",
        "/dicomweb/studies" => "/dicomweb/studies",
        "/dicomweb/series" => "/dicomweb/series",
        "/dicomweb/instances" => "/dicomweb/instances",
        "/dicomweb/workitems" => "/dicomweb/workitems",
        "/api/workitems" => "/api/workitems",
        "/fhir/metadata" => "/fhir/metadata",
        "/fhir/ImagingStudy" => "/fhir/ImagingStudy",
        "/fhir/DiagnosticReport" => "/fhir/DiagnosticReport",
        "/wado" => "/wado",
        p if p.starts_with("/dicomweb/workitems/") => {
            if p.ends_with("/state") {
                "/dicomweb/workitems/{uid}/state"
            } else if p.ends_with("/cancelrequest") {
                "/dicomweb/workitems/{uid}/cancelrequest"
            } else {
                "/dicomweb/workitems/{uid}"
            }
        }
        p if p.starts_with("/api/workitems/") => {
            if p.ends_with("/state") {
                "/api/workitems/{uid}/state"
            } else if p.ends_with("/cancel") {
                "/api/workitems/{uid}/cancel"
            } else {
                "/api/workitems/{uid}"
            }
        }
        p if p.starts_with("/fhir/ImagingStudy/") => "/fhir/ImagingStudy/{id}",
        p if p.starts_with("/fhir/DiagnosticReport/") => "/fhir/DiagnosticReport/{id}",
        p if p.starts_with("/api/jobs/") => {
            if p.ends_with("/cancel") {
                "/api/jobs/{id}/cancel"
            } else {
                "/api/jobs/{id}"
            }
        }
        "/api/webhooks" => "/api/webhooks",
        p if p.starts_with("/api/webhooks/") => {
            if p.ends_with("/test") {
                "/api/webhooks/{id}/test"
            } else {
                "/api/webhooks/{id}"
            }
        }
        p if p.starts_with("/api/studies/") => {
            if p.ends_with("/frames-manifest") {
                "/api/studies/{study}/series/{series}/frames-manifest"
            } else if p.ends_with("/segmentations/nifti") {
                "/api/studies/{study}/series/{series}/segmentations/nifti"
            } else if p.ends_with("/segmentations") {
                "/api/studies/{study}/series/{series}/segmentations"
            } else if p.ends_with("/nifti") {
                "/api/studies/{study}/series/{series}/nifti"
            } else if p.ends_with("/measurements/sr") {
                "/api/studies/{study}/series/{series}/measurements/sr"
            } else if p.ends_with("/tags") {
                "/api/studies/{study}/series/{series}/tags"
            } else if p.ends_with("/similar") {
                "/api/studies/{study}/series/{series}/instances/{sop}/frames/{frame}/similar"
            } else if p.ends_with("/archive.zip") && p.contains("/series/") {
                "/api/studies/{study}/series/{series}/archive.zip"
            } else if p.ends_with("/archive.zip") {
                "/api/studies/{study}/archive.zip"
            } else if p.ends_with("/route") {
                "/api/studies/{study}/route"
            } else if p.contains("/series/") {
                "/api/studies/{study}/series/{series}"
            } else {
                "/api/studies/{study}"
            }
        }
        p if p.starts_with("/api/series/") && p.ends_with("/thumbnail") => {
            "/api/series/{study}/{series}/thumbnail"
        }
        p if p.starts_with("/dicomweb/studies/") => {
            if p.ends_with("/rendered") && p.contains("/frames/") {
                "/dicomweb/.../frames/{frames}/rendered"
            } else if p.contains("/frames/") {
                "/dicomweb/.../frames/{frames}"
            } else if p.contains("/bulkdata/") && p.contains("/instances/") {
                "/dicomweb/.../instances/{sop}/bulkdata/{tag}"
            } else if p.ends_with("/rendered") && p.contains("/instances/") {
                "/dicomweb/.../instances/{sop}/rendered"
            } else if p.ends_with("/rendered") {
                "/dicomweb/.../series/{series}/rendered"
            } else if p.ends_with("/thumbnail") && p.contains("/instances/") {
                "/dicomweb/.../instances/{sop}/thumbnail"
            } else if p.ends_with("/thumbnail") && p.contains("/series/") {
                "/dicomweb/.../series/{series}/thumbnail"
            } else if p.ends_with("/thumbnail") {
                "/dicomweb/studies/{study}/thumbnail"
            } else if p.ends_with("/metadata") && p.contains("/instances/") {
                "/dicomweb/.../instances/{sop}/metadata"
            } else if p.ends_with("/metadata") && p.contains("/series/") {
                "/dicomweb/.../series/{series}/metadata"
            } else if p.ends_with("/metadata") {
                "/dicomweb/studies/{study}/metadata"
            } else if p.contains("/instances/") {
                "/dicomweb/.../instances/{sop}"
            } else if p.ends_with("/instances") {
                "/dicomweb/.../instances"
            } else if p.ends_with("/series") {
                "/dicomweb/.../series"
            } else if p.contains("/series/") {
                "/dicomweb/.../series/{series}"
            } else {
                "/dicomweb/studies/{study}"
            }
        }
        _ => "/static",
    }
}

pub fn status_class_label(status_code: u16) -> &'static str {
    match status_code {
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    }
}

#[derive(Debug, Default)]
pub struct LatencyHistogram {
    buckets: [AtomicU64; 9],
    count: AtomicU64,
    sum_micros: AtomicU64,
}

impl LatencyHistogram {
    pub fn observe_duration(&self, duration: Duration) {
        let secs = duration.as_secs_f64();
        let micros = duration.as_micros().min(u64::MAX as u128) as u64;
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_micros.fetch_add(micros, Ordering::Relaxed);
        if let Some(idx) = LATENCY_BUCKETS_SECS.iter().position(|&bound| secs <= bound) {
            self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Returns `(cumulative_buckets, total_count, total_sum_secs)`.
    pub fn snapshot(&self) -> ([u64; 9], u64, f64) {
        let mut cumulative = [0u64; 9];
        let mut running = 0u64;
        for (idx, dst) in cumulative.iter_mut().enumerate() {
            running += self.buckets[idx].load(Ordering::Relaxed);
            *dst = running;
        }
        let total = self.count.load(Ordering::Relaxed).max(running);
        let sum_secs = self.sum_micros.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        (cumulative, total, sum_secs)
    }
}

pub struct DimseActiveGuard {
    metrics: Arc<AppMetrics>,
}

impl Drop for DimseActiveGuard {
    fn drop(&mut self) {
        self.metrics
            .dimse_assoc_active
            .fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct ActiveJobGuard {
    metrics: Arc<AppMetrics>,
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        self.metrics.jobs_active.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct SseClientGuard {
    metrics: Arc<AppMetrics>,
}

impl Drop for SseClientGuard {
    fn drop(&mut self) {
        self.metrics
            .sse_clients_active
            .fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub struct AppMetrics {
    started_at: Instant,
    http_requests: RwLock<BTreeMap<(String, &'static str, &'static str), u64>>,
    http_duration: LatencyHistogram,
    auth_failures_total: AtomicU64,
    auth_forbidden_total: AtomicU64,
    ingested_series_total: AtomicU64,
    ingested_frames_total: AtomicU64,
    wado_frames_bytes_total: AtomicU64,
    wado_part10_bytes_total: AtomicU64,
    studies_deleted_total: AtomicU64,
    series_deleted_total: AtomicU64,
    compactions_total: AtomicU64,
    reembeds_total: AtomicU64,
    jobs_active: AtomicI64,
    jobs_completed: RwLock<BTreeMap<(&'static str, &'static str), u64>>,
    dimse_assoc_accepted_total: AtomicU64,
    dimse_assoc_rejected_total: AtomicU64,
    dimse_assoc_active: AtomicI64,
    dimse_commands: RwLock<BTreeMap<(&'static str, &'static str), u64>>,
    dimse_c_get_instances_sent_total: AtomicU64,
    dimse_c_move_instances_sent_total: AtomicU64,
    study_routes: RwLock<BTreeMap<&'static str, u64>>,
    retention_runs: RwLock<BTreeMap<&'static str, u64>>,
    webhook_deliveries: RwLock<BTreeMap<(String, &'static str), u64>>,
    nifti_exports_total: AtomicU64,
    nifti_seg_imports_total: AtomicU64,
    fhir_requests_total: AtomicU64,
    ups_counts: [AtomicU64; 4],
    ups_transitions_total: RwLock<BTreeMap<(&'static str, &'static str), u64>>,
    sse_clients_active: AtomicI64,
    sse_events_sent_total: AtomicU64,
}

impl Default for AppMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl AppMetrics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            http_requests: RwLock::new(BTreeMap::new()),
            http_duration: LatencyHistogram::default(),
            auth_failures_total: AtomicU64::new(0),
            auth_forbidden_total: AtomicU64::new(0),
            ingested_series_total: AtomicU64::new(0),
            ingested_frames_total: AtomicU64::new(0),
            wado_frames_bytes_total: AtomicU64::new(0),
            wado_part10_bytes_total: AtomicU64::new(0),
            studies_deleted_total: AtomicU64::new(0),
            series_deleted_total: AtomicU64::new(0),
            compactions_total: AtomicU64::new(0),
            reembeds_total: AtomicU64::new(0),
            jobs_active: AtomicI64::new(0),
            jobs_completed: RwLock::new(BTreeMap::new()),
            dimse_assoc_accepted_total: AtomicU64::new(0),
            dimse_assoc_rejected_total: AtomicU64::new(0),
            dimse_assoc_active: AtomicI64::new(0),
            dimse_commands: RwLock::new(BTreeMap::new()),
            dimse_c_get_instances_sent_total: AtomicU64::new(0),
            dimse_c_move_instances_sent_total: AtomicU64::new(0),
            study_routes: RwLock::new(BTreeMap::new()),
            retention_runs: RwLock::new(BTreeMap::new()),
            webhook_deliveries: RwLock::new(BTreeMap::new()),
            nifti_exports_total: AtomicU64::new(0),
            nifti_seg_imports_total: AtomicU64::new(0),
            fhir_requests_total: AtomicU64::new(0),
            ups_counts: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            ups_transitions_total: RwLock::new(BTreeMap::new()),
            sse_clients_active: AtomicI64::new(0),
            sse_events_sent_total: AtomicU64::new(0),
        }
    }

    pub fn record_http_request(
        &self,
        method: &str,
        route: &'static str,
        status_code: u16,
        duration: Duration,
    ) {
        self.http_duration.observe_duration(duration);
        let status_class = status_class_label(status_code);
        if let Ok(mut map) = self.http_requests.write() {
            let key = (method.to_ascii_uppercase(), route, status_class);
            *map.entry(key).or_insert(0) += 1;
        }
    }

    pub fn record_auth_failure(&self) {
        self.auth_failures_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_auth_forbidden(&self) {
        self.auth_forbidden_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_ingest(&self, series: usize, frames: usize) {
        self.ingested_series_total
            .fetch_add(series as u64, Ordering::Relaxed);
        self.ingested_frames_total
            .fetch_add(frames as u64, Ordering::Relaxed);
    }

    pub fn record_wado_frames_bytes(&self, bytes: u64) {
        self.wado_frames_bytes_total
            .fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn record_wado_part10_bytes(&self, bytes: u64) {
        self.wado_part10_bytes_total
            .fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn record_study_deleted(&self) {
        self.studies_deleted_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_series_deleted(&self) {
        self.series_deleted_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_compaction(&self) {
        self.compactions_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_reembed(&self) {
        self.reembeds_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn enter_active_job(self: &Arc<Self>) -> ActiveJobGuard {
        self.jobs_active.fetch_add(1, Ordering::Relaxed);
        ActiveJobGuard {
            metrics: Arc::clone(self),
        }
    }

    pub fn record_job_outcome(&self, kind: &'static str, status: &'static str) {
        if let Ok(mut map) = self.jobs_completed.write() {
            *map.entry((kind, status)).or_insert(0) += 1;
        }
    }

    pub fn record_dimse_rejected(&self) {
        self.dimse_assoc_rejected_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn enter_dimse_association(self: &Arc<Self>) -> DimseActiveGuard {
        self.dimse_assoc_accepted_total
            .fetch_add(1, Ordering::Relaxed);
        self.dimse_assoc_active.fetch_add(1, Ordering::Relaxed);
        DimseActiveGuard {
            metrics: Arc::clone(self),
        }
    }

    pub fn record_dimse_command(&self, command: &'static str, outcome: &'static str) {
        if let Ok(mut map) = self.dimse_commands.write() {
            *map.entry((command, outcome)).or_insert(0) += 1;
        }
    }

    pub fn record_dimse_c_get_instance_sent(&self) {
        self.dimse_c_get_instances_sent_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_dimse_c_move_instance_sent(&self) {
        self.dimse_c_move_instances_sent_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_study_route(&self, outcome: &'static str) {
        if let Ok(mut map) = self.study_routes.write() {
            *map.entry(outcome).or_insert(0) += 1;
        }
    }

    pub fn record_retention_run(&self, mode: &'static str) {
        if let Ok(mut map) = self.retention_runs.write() {
            *map.entry(mode).or_insert(0) += 1;
        }
    }

    pub fn record_webhook_delivery(&self, event: &str, outcome: &'static str) {
        if let Ok(mut map) = self.webhook_deliveries.write() {
            let key = (event.to_string(), outcome);
            *map.entry(key).or_insert(0) += 1;
        }
    }

    pub fn record_nifti_export(&self) {
        self.nifti_exports_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_nifti_seg_import(&self) {
        self.nifti_seg_imports_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_fhir_request(&self) {
        self.fhir_requests_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_ups_counts(&self, scheduled: usize, in_progress: usize, completed: usize, canceled: usize) {
        self.ups_counts[0].store(scheduled as u64, Ordering::Relaxed);
        self.ups_counts[1].store(in_progress as u64, Ordering::Relaxed);
        self.ups_counts[2].store(completed as u64, Ordering::Relaxed);
        self.ups_counts[3].store(canceled as u64, Ordering::Relaxed);
    }

    pub fn record_ups_transition(&self, from: &'static str, to: &'static str) {
        if let Ok(mut map) = self.ups_transitions_total.write() {
            *map.entry((from, to)).or_insert(0) += 1;
        }
    }

    pub fn enter_sse_client(self: &Arc<Self>) -> SseClientGuard {
        self.sse_clients_active.fetch_add(1, Ordering::Relaxed);
        SseClientGuard {
            metrics: Arc::clone(self),
        }
    }

    pub fn record_sse_event_sent(&self) {
        self.sse_events_sent_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Renders all counters, gauges, and latency histograms in Prometheus text exposition format (`0.0.4`).
    pub fn render_prometheus(&self, stats: Option<&StoreStats>) -> String {
        let mut out = String::with_capacity(2048);

        let _ = writeln!(
            out,
            "# HELP dicom_lance_uptime_seconds Seconds since the dicom-lance process metrics registry initialized."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_uptime_seconds gauge");
        let _ = writeln!(
            out,
            "dicom_lance_uptime_seconds {:.3}",
            self.started_at.elapsed().as_secs_f64()
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_http_requests_total Total HTTP requests handled grouped by method, route template, and status class."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_http_requests_total counter");
        if let Ok(map) = self.http_requests.read() {
            for ((method, route, status), count) in map.iter() {
                let _ = writeln!(
                    out,
                    "dicom_lance_http_requests_total{{method=\"{}\",route=\"{}\",status=\"{}\"}} {count}",
                    escape_prom_label_value(method),
                    escape_prom_label_value(route),
                    escape_prom_label_value(status),
                );
            }
        }

        let (buckets, total_count, total_sum) = self.http_duration.snapshot();
        let _ = writeln!(
            out,
            "# HELP dicom_lance_http_request_duration_seconds HTTP request latency histogram in seconds."
        );
        let _ = writeln!(
            out,
            "# TYPE dicom_lance_http_request_duration_seconds histogram"
        );
        for (idx, bound) in LATENCY_BUCKETS_SECS.iter().enumerate() {
            let _ = writeln!(
                out,
                "dicom_lance_http_request_duration_seconds_bucket{{le=\"{bound}\"}} {}",
                buckets[idx]
            );
        }
        let _ = writeln!(
            out,
            "dicom_lance_http_request_duration_seconds_bucket{{le=\"+Inf\"}} {total_count}"
        );
        let _ = writeln!(
            out,
            "dicom_lance_http_request_duration_seconds_sum {total_sum:.6}"
        );
        let _ = writeln!(
            out,
            "dicom_lance_http_request_duration_seconds_count {total_count}"
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_auth_failures_total Total rejected HTTP Bearer authentication attempts."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_auth_failures_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_auth_failures_total {}",
            self.auth_failures_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_auth_forbidden_total Total HTTP requests rejected by scoped RBAC (403 Forbidden)."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_auth_forbidden_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_auth_forbidden_total {}",
            self.auth_forbidden_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_ingested_series_total Total DICOM series committed to Lance."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_ingested_series_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_ingested_series_total {}",
            self.ingested_series_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_ingested_frames_total Total DICOM frames committed to Lance Blob V2."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_ingested_frames_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_ingested_frames_total {}",
            self.ingested_frames_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_wado_streamed_bytes_total Total payload bytes streamed across WADO-RS endpoints."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_wado_streamed_bytes_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_wado_streamed_bytes_total{{kind=\"frames\"}} {}",
            self.wado_frames_bytes_total.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "dicom_lance_wado_streamed_bytes_total{{kind=\"part10\"}} {}",
            self.wado_part10_bytes_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_studies_deleted_total Total studies soft-deleted via API."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_studies_deleted_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_studies_deleted_total {}",
            self.studies_deleted_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_series_deleted_total Total individual series soft-deleted via API."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_series_deleted_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_series_deleted_total {}",
            self.series_deleted_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_compactions_total Total Lance compact_files lifecycle maintenance runs."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_compactions_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_compactions_total {}",
            self.compactions_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_reembeds_total Total in-place Lance embedding recomputation runs."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_reembeds_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_reembeds_total {}",
            self.reembeds_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_jobs_active Currently running or queued async maintenance jobs."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_jobs_active gauge");
        let _ = writeln!(
            out,
            "dicom_lance_jobs_active {}",
            self.jobs_active.load(Ordering::Relaxed).max(0)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_jobs_total Total async maintenance jobs completed by kind and outcome."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_jobs_total counter");
        if let Ok(map) = self.jobs_completed.read() {
            for ((kind, status), count) in map.iter() {
                let _ = writeln!(
                    out,
                    "dicom_lance_jobs_total{{kind=\"{kind}\",status=\"{status}\"}} {count}"
                );
            }
        }

        let _ = writeln!(
            out,
            "# HELP dicom_lance_dimse_associations_total Total DIMSE TCP associations handled by outcome."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_dimse_associations_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_dimse_associations_total{{outcome=\"accepted\"}} {}",
            self.dimse_assoc_accepted_total.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "dicom_lance_dimse_associations_total{{outcome=\"rejected\"}} {}",
            self.dimse_assoc_rejected_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_dimse_associations_active Currently open DIMSE SCP associations."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_dimse_associations_active gauge");
        let _ = writeln!(
            out,
            "dicom_lance_dimse_associations_active {}",
            self.dimse_assoc_active.load(Ordering::Relaxed).max(0)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_dimse_commands_total Total DIMSE-C commands processed by command and outcome."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_dimse_commands_total counter");
        if let Ok(map) = self.dimse_commands.read() {
            for ((command, outcome), count) in map.iter() {
                let _ = writeln!(
                    out,
                    "dicom_lance_dimse_commands_total{{command=\"{command}\",outcome=\"{outcome}\"}} {count}"
                );
            }
        }

        let _ = writeln!(
            out,
            "# HELP dicom_lance_dimse_c_get_instances_sent_total Total DICOM instances streamed to SCUs via C-GET sub-operations."
        );
        let _ = writeln!(
            out,
            "# TYPE dicom_lance_dimse_c_get_instances_sent_total counter"
        );
        let _ = writeln!(
            out,
            "dicom_lance_dimse_c_get_instances_sent_total {}",
            self.dimse_c_get_instances_sent_total
                .load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_dimse_c_move_instances_sent_total Total DICOM instances forwarded to MoveDestination AEs via C-MOVE."
        );
        let _ = writeln!(
            out,
            "# TYPE dicom_lance_dimse_c_move_instances_sent_total counter"
        );
        let _ = writeln!(
            out,
            "dicom_lance_dimse_c_move_instances_sent_total {}",
            self.dimse_c_move_instances_sent_total
                .load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_webhook_deliveries_total Total webhook deliveries by event and outcome."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_webhook_deliveries_total counter");
        if let Ok(map) = self.webhook_deliveries.read() {
            for ((event, outcome), count) in map.iter() {
                let ev_escaped = escape_prom_label_value(event);
                let _ = writeln!(
                    out,
                    "dicom_lance_webhook_deliveries_total{{event=\"{ev_escaped}\",outcome=\"{outcome}\"}} {count}"
                );
            }
        }

        let _ = writeln!(
            out,
            "# HELP dicom_lance_study_routes_total Total HTTP-triggered study PACS routing requests by outcome."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_study_routes_total counter");
        if let Ok(map) = self.study_routes.read() {
            for (outcome, count) in map.iter() {
                let _ = writeln!(
                    out,
                    "dicom_lance_study_routes_total{{outcome=\"{outcome}\"}} {count}"
                );
            }
        }

        let _ = writeln!(
            out,
            "# HELP dicom_lance_retention_runs_total Total study retention policy evaluations and runs by mode."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_retention_runs_total counter");
        if let Ok(map) = self.retention_runs.read() {
            for (mode, count) in map.iter() {
                let _ = writeln!(
                    out,
                    "dicom_lance_retention_runs_total{{mode=\"{mode}\"}} {count}"
                );
            }
        }

        let _ = writeln!(
            out,
            "# HELP dicom_lance_nifti_exports_total Total NIfTI-1 3D volume exports served."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_nifti_exports_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_nifti_exports_total {}",
            self.nifti_exports_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_nifti_seg_imports_total Total NIfTI-1 segmentation masks converted to DICOM SEG."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_nifti_seg_imports_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_nifti_seg_imports_total {}",
            self.nifti_seg_imports_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_fhir_requests_total Total HL7 FHIR R4 API requests handled."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_fhir_requests_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_fhir_requests_total {}",
            self.fhir_requests_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_ups_workitems Current DICOMweb UPS-RS workitems by ProcedureStepState."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_ups_workitems gauge");
        let ups_states = ["SCHEDULED", "IN PROGRESS", "COMPLETED", "CANCELED"];
        for (idx, state_lbl) in ups_states.iter().enumerate() {
            let _ = writeln!(
                out,
                "dicom_lance_ups_workitems{{state=\"{state_lbl}\"}} {}",
                self.ups_counts[idx].load(Ordering::Relaxed)
            );
        }

        let _ = writeln!(
            out,
            "# HELP dicom_lance_ups_transitions_total Total UPS-RS workitem lifecycle transitions."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_ups_transitions_total counter");
        if let Ok(map) = self.ups_transitions_total.read() {
            for ((from, to), count) in map.iter() {
                let _ = writeln!(
                    out,
                    "dicom_lance_ups_transitions_total{{from=\"{from}\",to=\"{to}\"}} {count}"
                );
            }
        }

        let _ = writeln!(
            out,
            "# HELP dicom_lance_sse_clients_active Currently connected SSE /api/events stream subscribers."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_sse_clients_active gauge");
        let _ = writeln!(
            out,
            "dicom_lance_sse_clients_active {}",
            self.sse_clients_active.load(Ordering::Relaxed).max(0)
        );

        let _ = writeln!(
            out,
            "# HELP dicom_lance_sse_events_sent_total Total live server-sent events published to EventHub."
        );
        let _ = writeln!(out, "# TYPE dicom_lance_sse_events_sent_total counter");
        let _ = writeln!(
            out,
            "dicom_lance_sse_events_sent_total {}",
            self.sse_events_sent_total.load(Ordering::Relaxed)
        );

        if let Some(st) = stats {
            let _ = writeln!(
                out,
                "# HELP dicom_lance_dataset_rows Live row counts in Lance v2.2 datasets."
            );
            let _ = writeln!(out, "# TYPE dicom_lance_dataset_rows gauge");
            let _ = writeln!(
                out,
                "dicom_lance_dataset_rows{{dataset=\"series\"}} {}",
                st.series_dataset.row_count
            );
            let _ = writeln!(
                out,
                "dicom_lance_dataset_rows{{dataset=\"frames\"}} {}",
                st.frames_dataset.row_count
            );

            let _ = writeln!(
                out,
                "# HELP dicom_lance_dataset_fragments Fragment counts in Lance v2.2 datasets."
            );
            let _ = writeln!(out, "# TYPE dicom_lance_dataset_fragments gauge");
            let _ = writeln!(
                out,
                "dicom_lance_dataset_fragments{{dataset=\"series\"}} {}",
                st.series_dataset.fragment_count
            );
            let _ = writeln!(
                out,
                "dicom_lance_dataset_fragments{{dataset=\"frames\"}} {}",
                st.frames_dataset.fragment_count
            );

            let _ = writeln!(
                out,
                "# HELP dicom_lance_dataset_version Latest committed manifest version per Lance dataset."
            );
            let _ = writeln!(out, "# TYPE dicom_lance_dataset_version gauge");
            let _ = writeln!(
                out,
                "dicom_lance_dataset_version{{dataset=\"series\"}} {}",
                st.series_dataset.version
            );
            let _ = writeln!(
                out,
                "dicom_lance_dataset_version{{dataset=\"frames\"}} {}",
                st.frames_dataset.version
            );

            let _ = writeln!(
                out,
                "# HELP dicom_lance_dataset_cache_hits_total Cached Arc<Dataset> handle hits."
            );
            let _ = writeln!(out, "# TYPE dicom_lance_dataset_cache_hits_total counter");
            let _ = writeln!(
                out,
                "dicom_lance_dataset_cache_hits_total{{dataset=\"series\"}} {}",
                st.cache_hits_series
            );
            let _ = writeln!(
                out,
                "dicom_lance_dataset_cache_hits_total{{dataset=\"frames\"}} {}",
                st.cache_hits_frames
            );

            let _ = writeln!(
                out,
                "# HELP dicom_lance_stale_series_embeddings Series rows whose stored embedding_model differs from the active embedder."
            );
            let _ = writeln!(out, "# TYPE dicom_lance_stale_series_embeddings gauge");
            let _ = writeln!(
                out,
                "dicom_lance_stale_series_embeddings {}",
                st.embedding_provenance.stale_series_count
            );

            let _ = writeln!(
                out,
                "# HELP dicom_lance_stale_frames_embeddings Frame rows whose stored embedding_model differs from the active embedder."
            );
            let _ = writeln!(out, "# TYPE dicom_lance_stale_frames_embeddings gauge");
            let _ = writeln!(
                out,
                "dicom_lance_stale_frames_embeddings {}",
                st.embedding_provenance.stale_frames_count
            );
        }

        out
    }
}

pub fn audit_auth_failure(method: &str, route: &str) {
    tracing::warn!(
        target: "audit",
        event = "auth_failure",
        method = %method,
        route = %route,
        "rejected unauthorized HTTP API/DICOMweb request"
    );
}

pub fn audit_auth_forbidden(method: &str, route: &str, actual_role: &str, required_role: &str) {
    tracing::warn!(
        target: "audit",
        event = "auth_forbidden",
        method = %method,
        route = %route,
        actual_role = %actual_role,
        required_role = %required_role,
        "rejected HTTP request with insufficient RBAC role"
    );
}

pub fn audit_directory_ingest_blocked(path: &str) {
    tracing::warn!(
        target: "audit",
        event = "directory_ingest_blocked",
        path = %path,
        "blocked server-side directory ingest request"
    );
}

pub fn audit_ingest(source: &str, deidentify: bool, series: usize, frames: usize) {
    tracing::info!(
        target: "audit",
        event = "ingest",
        source = %source,
        deidentify = deidentify,
        series = series,
        frames = frames,
        "committed DICOM ingest to Lance"
    );
}

pub fn audit_study_deleted(study_uid: &str, series_deleted: u64, frames_deleted: u64) {
    tracing::info!(
        target: "audit",
        event = "study_deleted",
        study_instance_uid = %study_uid,
        series_deleted = series_deleted,
        frames_deleted = frames_deleted,
        "deleted DICOM study from Lance"
    );
}

pub fn audit_series_deleted(
    study_uid: &str,
    series_uid: &str,
    series_deleted: u64,
    frames_deleted: u64,
) {
    tracing::info!(
        target: "audit",
        event = "series_deleted",
        study_instance_uid = %study_uid,
        series_instance_uid = %series_uid,
        series_deleted = series_deleted,
        frames_deleted = frames_deleted,
        "deleted DICOM series from Lance"
    );
}

pub fn audit_compaction(series_ver: u64, frames_ver: u64, bytes_removed: u64) {
    tracing::info!(
        target: "audit",
        event = "lance_compaction",
        series_version = series_ver,
        frames_version = frames_ver,
        bytes_removed = bytes_removed,
        "completed Lance compaction and cleanup"
    );
}

pub fn audit_dimse_association(peer: SocketAddr, calling_ae: &str, called_ae: &str, outcome: &str) {
    tracing::info!(
        target: "audit",
        event = "dimse_association",
        %peer,
        calling_ae = %calling_ae,
        called_ae = %called_ae,
        outcome = %outcome,
        "DIMSE association event"
    );
}

pub fn audit_dimse_command(
    peer: SocketAddr,
    calling_ae: &str,
    command: &str,
    outcome: &str,
    count: usize,
    deidentify: bool,
) {
    tracing::info!(
        target: "audit",
        event = "dimse_command",
        %peer,
        calling_ae = %calling_ae,
        command = %command,
        outcome = %outcome,
        count = count,
        deidentify = deidentify,
        "DIMSE command completed"
    );
}

pub fn audit_cohort_export(table: &str, format: &str, version: u64, rows: usize) {
    tracing::info!(
        target: "audit",
        event = "cohort_export",
        table = %table,
        format = %format,
        version = version,
        rows = rows,
        "served cohort metadata export"
    );
}

pub fn audit_reembed(
    embedder: &str,
    study_uid: Option<&str>,
    series: usize,
    frames: usize,
    duration_ms: u64,
) {
    tracing::info!(
        target: "audit",
        event = "lance_reembed",
        embedder = %embedder,
        study_instance_uid = study_uid.unwrap_or("*"),
        series = series,
        frames = frames,
        duration_ms = duration_ms,
        "completed in-place Lance re-embedding without pixel blob rewrite"
    );
}

pub fn audit_job_event(job_id: &str, kind: &str, status: &str, detail: &str) {
    tracing::info!(
        target: "audit",
        event = "async_maintenance_job",
        job_id = %job_id,
        kind = %kind,
        status = %status,
        detail = %detail,
        "async maintenance job state transition"
    );
}

pub fn audit_series_tags_updated(study_uid: &str, series_uid: &str, tags: &[String]) {
    tracing::info!(
        target: "audit",
        event = "series_tags_updated",
        study_instance_uid = %study_uid,
        series_instance_uid = %series_uid,
        tag_count = tags.len(),
        tags = %tags.join(","),
        "updated persistent cohort tags on series"
    );
}

pub fn audit_bulk_tags_updated(
    matched: usize,
    updated: usize,
    missing: usize,
    added: &[String],
    removed: &[String],
) {
    tracing::info!(
        target: "audit",
        event = "bulk_tags_updated",
        series_matched = matched,
        series_updated = updated,
        series_missing = missing,
        added = %added.join(","),
        removed = %removed.join(","),
        "bulk updated persistent cohort tags across matching series"
    );
}

pub fn audit_study_archive_export(
    study_uid: &str,
    instances: usize,
    bytes: usize,
    deidentified: bool,
) {
    tracing::info!(
        target: "audit",
        event = "study_archive_export",
        study_instance_uid = %study_uid,
        instances = instances,
        bytes = bytes,
        deidentified = deidentified,
        "exported study DICOM Part-10 ZIP archive"
    );
}

pub fn audit_series_archive_export(
    study_uid: &str,
    series_uid: &str,
    instances: usize,
    bytes: usize,
    deidentified: bool,
) {
    tracing::info!(
        target: "audit",
        event = "series_archive_export",
        study_instance_uid = %study_uid,
        series_instance_uid = %series_uid,
        instances = instances,
        bytes = bytes,
        deidentified = deidentified,
        "exported series DICOM Part-10 ZIP archive"
    );
}

pub fn audit_study_routed(
    study_uid: &str,
    series_uid: Option<&str>,
    destination_ae: &str,
    instances_sent: usize,
    instances_failed: usize,
    outcome: &str,
) {
    tracing::info!(
        target: "audit",
        event = "study_routed",
        study_instance_uid = %study_uid,
        series_instance_uid = series_uid.unwrap_or("*"),
        destination_ae = %destination_ae,
        instances_sent = instances_sent,
        instances_failed = instances_failed,
        outcome = %outcome,
        "routed study instances to remote DIMSE destination via C-STORE"
    );
}

pub fn audit_retention_run(
    dry_run: bool,
    cutoff_date: &str,
    matched: usize,
    deleted_studies: usize,
    protected: usize,
) {
    tracing::info!(
        target: "audit",
        event = "retention_policy_run",
        dry_run = dry_run,
        cutoff_date = %cutoff_date,
        matched_studies = matched,
        deleted_studies = deleted_studies,
        protected_by_tags = protected,
        "evaluated study retention policy"
    );
}
