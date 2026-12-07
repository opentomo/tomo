use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::metrics::AppMetrics;

pub const MAX_WEBHOOK_TARGETS: usize = 16;
pub const MAX_WEBHOOK_DELIVERIES: usize = 100;
pub const DEFAULT_WEBHOOK_TIMEOUT_MS: u64 = 5_000;
pub const MAX_WEBHOOK_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_WEBHOOK_MAX_RETRIES: u32 = 3;
pub const MAX_WEBHOOK_RETRIES: u32 = 5;

pub const SUPPORTED_WEBHOOK_EVENTS: &[&str] = &[
    "study.ingested",
    "sr.created",
    "seg.imported",
    "study.deleted",
    "series.deleted",
    "retention.completed",
    "workitem.created",
    "workitem.updated",
    "webhook.test",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookTargetConfig {
    pub id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    pub events: Vec<String>,
    pub max_retries: u32,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicWebhookTarget {
    pub id: String,
    pub url: String,
    pub has_secret: bool,
    pub events: Vec<String>,
    pub max_retries: u32,
    pub timeout_ms: u64,
}

impl From<&WebhookTargetConfig> for PublicWebhookTarget {
    fn from(cfg: &WebhookTargetConfig) -> Self {
        Self {
            id: cfg.id.clone(),
            url: cfg.url.clone(),
            has_secret: cfg.secret.as_deref().is_some_and(|s| !s.is_empty()),
            events: cfg.events.clone(),
            max_retries: cfg.max_retries,
            timeout_ms: cfg.timeout_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WebhookDeliveryRecord {
    pub delivery_id: String,
    pub target_id: String,
    pub url: String,
    pub event: String,
    pub status_code: Option<u16>,
    pub attempts: u32,
    pub ok: bool,
    pub error: Option<String>,
    pub timestamp_unix_secs: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum WebhookError {
    #[error("{0}")]
    InvalidConfig(String),
    #[error("{0}")]
    NotFound(String),
    #[error("maximum number of webhook targets ({MAX_WEBHOOK_TARGETS}) reached")]
    TooManyTargets,
}

#[derive(Debug)]
struct WebhookDispatchItem {
    delivery_id: String,
    target: WebhookTargetConfig,
    event: String,
    payload: serde_json::Value,
}

/// Computes lowercase hex RFC 2104 HMAC-SHA256 over `payload` using `secret`.
pub fn hmac_sha256_hex(secret: &[u8], payload: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if secret.len() > BLOCK_SIZE {
        let hashed: [u8; 32] = Sha256::digest(secret).into();
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..secret.len()].copy_from_slice(secret);
    }

    let mut o_key_pad = [0x5cu8; BLOCK_SIZE];
    let mut i_key_pad = [0x36u8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        o_key_pad[i] ^= key_block[i];
        i_key_pad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(i_key_pad);
    inner.update(payload);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(o_key_pad);
    outer.update(inner_hash);
    let mac = outer.finalize();

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in mac {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn validate_webhook_url(raw: &str) -> Result<String, WebhookError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(WebhookError::InvalidConfig(
            "webhook url must be a non-empty http:// or https:// URL without whitespace"
                .to_string(),
        ));
    }
    let after_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .ok_or_else(|| {
            WebhookError::InvalidConfig(format!(
                "unsupported webhook scheme in {trimmed:?}: expected http:// or https://"
            ))
        })?;
    let host_port = after_scheme
        .split(&['/', '?', '#'][..])
        .next()
        .unwrap_or("");
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err(WebhookError::InvalidConfig(format!(
            "webhook url {trimmed:?} is missing a host"
        )));
    }
    Ok(trimmed.to_string())
}

pub fn validate_webhook_events(events: &[String]) -> Result<Vec<String>, WebhookError> {
    let mut normalized = Vec::new();
    let mut seen = BTreeSet::new();
    if events.is_empty() {
        for &ev in SUPPORTED_WEBHOOK_EVENTS {
            if ev != "webhook.test" {
                normalized.push(ev.to_string());
            }
        }
        return Ok(normalized);
    }

    for raw in events {
        let clean = raw.trim().to_ascii_lowercase();
        if clean.is_empty() {
            continue;
        }
        if clean == "*" {
            for &ev in SUPPORTED_WEBHOOK_EVENTS {
                if seen.insert(ev.to_string()) {
                    normalized.push(ev.to_string());
                }
            }
            continue;
        }
        if !SUPPORTED_WEBHOOK_EVENTS.contains(&clean.as_str()) {
            return Err(WebhookError::InvalidConfig(format!(
                "unsupported webhook event {raw:?}; supported: {}",
                SUPPORTED_WEBHOOK_EVENTS.join(", ")
            )));
        }
        if seen.insert(clean.clone()) {
            normalized.push(clean);
        }
    }

    if normalized.is_empty() {
        return Err(WebhookError::InvalidConfig(
            "at least one valid webhook event is required".to_string(),
        ));
    }
    Ok(normalized)
}

#[derive(Debug)]
pub struct WebhookDispatcher {
    targets: Arc<RwLock<Vec<WebhookTargetConfig>>>,
    deliveries: Arc<RwLock<VecDeque<WebhookDeliveryRecord>>>,
    next_id: AtomicU64,
    tx: Option<mpsc::Sender<WebhookDispatchItem>>,
    http: reqwest::Client,
}

impl WebhookDispatcher {
    pub fn noop() -> Self {
        Self {
            targets: Arc::new(RwLock::new(Vec::new())),
            deliveries: Arc::new(RwLock::new(VecDeque::new())),
            next_id: AtomicU64::new(1),
            tx: None,
            http: reqwest::Client::new(),
        }
    }

    pub fn new(initial_targets: Vec<WebhookTargetConfig>, metrics: Arc<AppMetrics>) -> Self {
        let targets = Arc::new(RwLock::new(initial_targets));
        let deliveries = Arc::new(RwLock::new(VecDeque::with_capacity(MAX_WEBHOOK_DELIVERIES)));
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(MAX_WEBHOOK_TIMEOUT_MS))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let tx = if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let (sender, mut receiver) = mpsc::channel::<WebhookDispatchItem>(256);
            let deliveries_bg = Arc::clone(&deliveries);
            let http_bg = http.clone();
            handle.spawn(async move {
                while let Some(item) = receiver.recv().await {
                    let rec = deliver_with_retries(&http_bg, &item).await;
                    metrics.record_webhook_delivery(
                        &rec.event,
                        if rec.ok { "success" } else { "failure" },
                    );
                    record_delivery(&deliveries_bg, rec);
                }
            });
            Some(sender)
        } else {
            None
        };

        Self {
            targets,
            deliveries,
            next_id: AtomicU64::new(1),
            tx,
            http,
        }
    }

    pub fn configured_count(&self) -> usize {
        self.targets.read().map(|g| g.len()).unwrap_or(0)
    }

    pub fn list_targets_public(&self) -> Vec<PublicWebhookTarget> {
        self.targets
            .read()
            .map(|g| g.iter().map(PublicWebhookTarget::from).collect())
            .unwrap_or_default()
    }

    pub fn list_deliveries(&self, limit: usize) -> Vec<WebhookDeliveryRecord> {
        let clamped = limit.clamp(1, MAX_WEBHOOK_DELIVERIES);
        self.deliveries
            .read()
            .map(|g| g.iter().rev().take(clamped).cloned().collect())
            .unwrap_or_default()
    }

    pub fn add_target(
        &self,
        url: &str,
        secret: Option<String>,
        events: Vec<String>,
        max_retries: Option<u32>,
        timeout_ms: Option<u64>,
    ) -> Result<PublicWebhookTarget, WebhookError> {
        let clean_url = validate_webhook_url(url)?;
        let clean_events = validate_webhook_events(&events)?;
        let clean_secret = secret
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let id_num = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cfg = WebhookTargetConfig {
            id: format!("wh-{id_num:04}"),
            url: clean_url,
            secret: clean_secret,
            events: clean_events,
            max_retries: max_retries
                .unwrap_or(DEFAULT_WEBHOOK_MAX_RETRIES)
                .min(MAX_WEBHOOK_RETRIES),
            timeout_ms: timeout_ms
                .unwrap_or(DEFAULT_WEBHOOK_TIMEOUT_MS)
                .clamp(500, MAX_WEBHOOK_TIMEOUT_MS),
        };
        let pub_view = PublicWebhookTarget::from(&cfg);
        let mut guard = self
            .targets
            .write()
            .map_err(|_| WebhookError::InvalidConfig("webhook registry poisoned".to_string()))?;
        if guard.len() >= MAX_WEBHOOK_TARGETS {
            return Err(WebhookError::TooManyTargets);
        }
        guard.push(cfg);
        Ok(pub_view)
    }

    pub fn remove_target(&self, id: &str) -> Result<PublicWebhookTarget, WebhookError> {
        let mut guard = self
            .targets
            .write()
            .map_err(|_| WebhookError::InvalidConfig("webhook registry poisoned".to_string()))?;
        let Some(pos) = guard.iter().position(|t| t.id == id) else {
            return Err(WebhookError::NotFound(format!("webhook not found: {id}")));
        };
        let removed = guard.remove(pos);
        Ok(PublicWebhookTarget::from(&removed))
    }

    /// Enqueues a signed/unsigned event delivery for every matching webhook target without blocking callers.
    pub fn dispatch_event(&self, event: &str, payload: serde_json::Value) {
        let Some(sender) = &self.tx else {
            return;
        };
        let matching: Vec<WebhookTargetConfig> = self
            .targets
            .read()
            .map(|g| {
                g.iter()
                    .filter(|t| t.events.iter().any(|ev| ev == event))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        for target in matching {
            let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
            let delivery_id = format!("dlv-{seq:06}");
            let envelope = serde_json::json!({
                "delivery_id": delivery_id,
                "event": event,
                "timestamp_unix_secs": unix_now_secs(),
                "data": payload,
            });
            let _ = sender.try_send(WebhookDispatchItem {
                delivery_id,
                target,
                event: event.to_string(),
                payload: envelope,
            });
        }
    }

    /// Synchronously sends a `"webhook.test"` ping to a registered target and records the outcome.
    pub async fn test_target(
        &self,
        id: &str,
        metrics: &AppMetrics,
    ) -> Result<WebhookDeliveryRecord, WebhookError> {
        let target = {
            let guard = self.targets.read().map_err(|_| {
                WebhookError::InvalidConfig("webhook registry poisoned".to_string())
            })?;
            guard
                .iter()
                .find(|t| t.id == id)
                .cloned()
                .ok_or_else(|| WebhookError::NotFound(format!("webhook not found: {id}")))?
        };
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let delivery_id = format!("dlv-{seq:06}");
        let item = WebhookDispatchItem {
            delivery_id: delivery_id.clone(),
            target,
            event: "webhook.test".to_string(),
            payload: serde_json::json!({
                "delivery_id": delivery_id,
                "event": "webhook.test",
                "timestamp_unix_secs": unix_now_secs(),
                "data": { "message": "Tomo webhook connectivity check" },
            }),
        };
        let rec = deliver_with_retries(&self.http, &item).await;
        metrics.record_webhook_delivery(&rec.event, if rec.ok { "success" } else { "failure" });
        record_delivery(&self.deliveries, rec.clone());
        Ok(rec)
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn record_delivery(
    ring: &Arc<RwLock<VecDeque<WebhookDeliveryRecord>>>,
    rec: WebhookDeliveryRecord,
) {
    if let Ok(mut guard) = ring.write() {
        if guard.len() >= MAX_WEBHOOK_DELIVERIES {
            guard.pop_front();
        }
        guard.push_back(rec);
    }
}

async fn deliver_with_retries(
    client: &reqwest::Client,
    item: &WebhookDispatchItem,
) -> WebhookDeliveryRecord {
    let body_bytes = serde_json::to_vec(&item.payload).unwrap_or_else(|_| b"{}".to_vec());
    let signature_header = item
        .target
        .secret
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!("sha256={}", hmac_sha256_hex(s.as_bytes(), &body_bytes)));

    let max_attempts = item.target.max_retries.saturating_add(1);
    let mut last_status: Option<u16> = None;
    let mut last_error: Option<String> = None;

    for attempt in 1..=max_attempts {
        let mut req = client
            .post(&item.target.url)
            .timeout(Duration::from_millis(item.target.timeout_ms))
            .header("Content-Type", "application/json")
            .header("X-Tomo-Event", &item.event)
            .header("X-Tomo-Delivery", &item.delivery_id);
        if let Some(ref sig) = signature_header {
            req = req.header("X-Tomo-Signature-256", sig);
        }

        match req.body(body_bytes.clone()).send().await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                last_status = Some(code);
                if resp.status().is_success() {
                    return WebhookDeliveryRecord {
                        delivery_id: item.delivery_id.clone(),
                        target_id: item.target.id.clone(),
                        url: item.target.url.clone(),
                        event: item.event.clone(),
                        status_code: Some(code),
                        attempts: attempt,
                        ok: true,
                        error: None,
                        timestamp_unix_secs: unix_now_secs(),
                    };
                }
                last_error = Some(format!("HTTP {code}"));
                let retryable = code == 429 || code >= 500;
                if !retryable || attempt == max_attempts {
                    return WebhookDeliveryRecord {
                        delivery_id: item.delivery_id.clone(),
                        target_id: item.target.id.clone(),
                        url: item.target.url.clone(),
                        event: item.event.clone(),
                        status_code: last_status,
                        attempts: attempt,
                        ok: false,
                        error: last_error,
                        timestamp_unix_secs: unix_now_secs(),
                    };
                }
            }
            Err(err) => {
                last_status = None;
                last_error = Some(err.to_string());
                if attempt == max_attempts {
                    return WebhookDeliveryRecord {
                        delivery_id: item.delivery_id.clone(),
                        target_id: item.target.id.clone(),
                        url: item.target.url.clone(),
                        event: item.event.clone(),
                        status_code: None,
                        attempts: attempt,
                        ok: false,
                        error: last_error,
                        timestamp_unix_secs: unix_now_secs(),
                    };
                }
            }
        }

        let backoff_ms = 50u64.saturating_mul(1u64 << (attempt - 1).min(4));
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
    }

    WebhookDeliveryRecord {
        delivery_id: item.delivery_id.clone(),
        target_id: item.target.id.clone(),
        url: item.target.url.clone(),
        event: item.event.clone(),
        status_code: last_status,
        attempts: max_attempts,
        ok: false,
        error: last_error,
        timestamp_unix_secs: unix_now_secs(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc4231_test_vector_2() {
        // RFC 4231 Test Case 2 ("Jefe" / "what do ya want for nothing?")
        let key = b"Jefe";
        let data = b"what do ya want for nothing?";
        assert_eq!(
            hmac_sha256_hex(key, data),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn validate_webhook_url_and_events_enforce_contracts() {
        assert_eq!(
            validate_webhook_url("https://pipeline.example.org/hook").unwrap(),
            "https://pipeline.example.org/hook"
        );
        assert_eq!(
            validate_webhook_url("http://127.0.0.1:9009/events").unwrap(),
            "http://127.0.0.1:9009/events"
        );
        for bad in ["", "ftp://host/x", "https://", "https://bad host/x"] {
            assert!(validate_webhook_url(bad).is_err(), "expected err for {bad}");
        }

        assert_eq!(
            validate_webhook_events(&[]).unwrap().len(),
            SUPPORTED_WEBHOOK_EVENTS.len() - 1
        );
        assert_eq!(
            validate_webhook_events(&["Study.Ingested".to_string(), "sr.created".to_string()])
                .unwrap(),
            vec!["study.ingested".to_string(), "sr.created".to_string()]
        );
        assert!(validate_webhook_events(&["unknown.event".to_string()]).is_err());
    }
}
