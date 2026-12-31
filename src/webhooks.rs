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
    "study.assembled",
    "sr.created",
    "seg.imported",
    "study.deleted",
    "series.deleted",
    "retention.completed",
    "workitem.created",
    "workitem.updated",
    "inference.completed",
    "gsps.created",
    "sc.created",
    "prefetch.completed",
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

fn is_always_blocked_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_link_local() // 169.254.0.0/16 (IMDS)
                || v4.is_unspecified() // 0.0.0.0
                || v4.octets()[0] == 0 // 0.0.0.0/8
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_always_blocked_ip(std::net::IpAddr::V4(mapped));
            }
            v6.is_unspecified()
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
        }
    }
}

fn is_private_or_loopback_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback() // 127.0.0.0/8
                || v4.is_private() // 10/8, 172.16/12, 192.168/16
                || (octets[0] == 100 && (64..=127).contains(&octets[1])) // CGNAT 100.64/10
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_private_or_loopback_ip(std::net::IpAddr::V4(mapped));
            }
            v6.is_loopback() // ::1
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7 ULA
        }
    }
}

/// Validates an outbound HTTP/HTTPS/STOW-RS target against SSRF hazards.
///
/// Unconditionally blocks cloud metadata endpoints (`metadata.google.internal`, `metadata.goog`),
/// link-local addresses (`169.254.0.0/16`, `fe80::/10`), and unspecified addresses (`0.0.0.0/8`, `::`).
/// When `block_private_outbound` is `true`, also rejects cleartext `http://`/`stow://`, loopback,
/// RFC1918 private networks, CGNAT (`100.64.0.0/10`), and IPv6 ULA (`fc00::/7`).
pub fn validate_outbound_http_target(
    raw: &str,
    block_private_outbound: bool,
) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err("outbound URL must be non-empty without whitespace".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let (is_tls, after_scheme) = if lower.starts_with("https://") {
        (true, &trimmed["https://".len()..])
    } else if lower.starts_with("stows://") {
        (true, &trimmed["stows://".len()..])
    } else if lower.starts_with("http://") {
        (false, &trimmed["http://".len()..])
    } else if lower.starts_with("stow://") {
        (false, &trimmed["stow://".len()..])
    } else {
        return Err(format!(
            "unsupported outbound URL scheme in {trimmed:?}: expected http://, https://, stow://, or stows://"
        ));
    };

    if block_private_outbound && !is_tls {
        return Err(
            "cleartext http:// / stow:// outbound URLs are rejected when --block-private-outbound is enabled; use https:// or stows://"
                .to_string(),
        );
    }

    let authority = after_scheme
        .split(&['/', '?', '#'][..])
        .next()
        .unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let clean_host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if clean_host.is_empty() {
        return Err(format!("outbound URL {trimmed:?} is missing a host"));
    }

    if matches!(
        clean_host.as_str(),
        "metadata.google.internal" | "metadata.goog"
    ) {
        return Err(format!(
            "outbound URL host {clean_host:?} is blocked (cloud metadata endpoint)"
        ));
    }

    if block_private_outbound
        && (clean_host == "localhost" || clean_host.ends_with(".localhost"))
    {
        return Err(format!(
            "outbound URL host {clean_host:?} is blocked when --block-private-outbound is enabled"
        ));
    }

    if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        if is_always_blocked_ip(ip) {
            return Err(format!(
                "outbound URL address {ip} is blocked (link-local/metadata/unspecified)"
            ));
        }
        if block_private_outbound && is_private_or_loopback_ip(ip) {
            return Err(format!(
                "outbound URL address {ip} is blocked when --block-private-outbound is enabled"
            ));
        }
    }

    Ok(())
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

    #[test]
    fn validate_outbound_http_target_blocks_metadata_and_private_when_enabled() {
        // Unconditionally blocked metadata, link-local, and unspecified targets.
        for always_blocked in [
            "http://169.254.169.254/latest/meta-data",
            "https://169.254.169.254/hook",
            "http://metadata.google.internal/computeMetadata/v1/",
            "https://metadata.goog/hook",
            "http://0.0.0.0:8080/hook",
            "http://[::]/hook",
            "http://[fe80::1]/hook",
            "http://[::ffff:169.254.169.254]/hook",
            "stows://169.254.169.254/dicomweb/studies",
        ] {
            assert!(
                validate_outbound_http_target(always_blocked, false).is_err(),
                "expected unconditional block for {always_blocked}"
            );
            assert!(
                validate_outbound_http_target(always_blocked, true).is_err(),
                "expected block with flag enabled for {always_blocked}"
            );
        }

        // Loopback, RFC1918, and cleartext allowed when block_private_outbound == false.
        for dev_allowed in [
            "http://127.0.0.1:8080/hook",
            "https://127.0.0.1:8443/hook",
            "https://10.0.0.5/hook",
            "https://192.168.1.10/hook",
            "https://localhost/hook",
            "stow://pacs.example.org/studies",
            "http://pacs.example.org/hook",
        ] {
            assert!(
                validate_outbound_http_target(dev_allowed, false).is_ok(),
                "expected allowed in permissive mode: {dev_allowed}"
            );
            assert!(
                validate_outbound_http_target(dev_allowed, true).is_err(),
                "expected blocked in hardened mode: {dev_allowed}"
            );
        }

        // Public TLS URLs remain allowed in hardened mode.
        assert!(validate_outbound_http_target("https://pacs.example.org/hook", true).is_ok());
        assert!(
            validate_outbound_http_target("stows://pacs.example.org/dicomweb/studies", true)
                .is_ok()
        );
    }
}
