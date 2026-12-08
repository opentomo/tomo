use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::broadcast;

use crate::metrics::AppMetrics;

pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 256;

#[derive(Debug, Clone, Serialize)]
pub struct ServerEvent {
    pub id: u64,
    pub event: String,
    pub timestamp_unix_secs: u64,
    pub payload: serde_json::Value,
}

#[derive(Debug)]
pub struct EventHub {
    sender: broadcast::Sender<ServerEvent>,
    next_id: AtomicU64,
    metrics: Arc<AppMetrics>,
}

impl EventHub {
    pub fn noop() -> Self {
        Self::new(Arc::new(AppMetrics::new()))
    }

    pub fn new(metrics: Arc<AppMetrics>) -> Self {
        let (sender, _) = broadcast::channel(DEFAULT_EVENT_CHANNEL_CAPACITY);
        Self {
            sender,
            next_id: AtomicU64::new(1),
            metrics,
        }
    }

    pub fn publish(&self, event: &str, payload: serde_json::Value) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let timestamp_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let msg = ServerEvent {
            id,
            event: event.to_string(),
            timestamp_unix_secs,
            payload,
        };
        let _ = self.sender.send(msg);
        self.metrics.record_sse_event_sent();
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.sender.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn event_hub_broadcasts_ordered_events_to_subscribers() {
        let metrics = Arc::new(AppMetrics::new());
        let hub = EventHub::new(Arc::clone(&metrics));
        let mut rx = hub.subscribe();
        hub.publish("study.ingested", serde_json::json!({ "series": 2 }));
        let ev = rx.recv().await.expect("receive event");
        assert_eq!(ev.id, 1);
        assert_eq!(ev.event, "study.ingested");
        assert_eq!(ev.payload["series"], 2);
    }
}
