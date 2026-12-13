//! The in-process event bus.
//!
//! Every integration (CLI socket, screen lock, future OAuth sources) emits a
//! uniform [`Event`] onto one tokio broadcast channel. Subscribers: the rule
//! engine (decides what the lights do), the event logger (SQLite), and the
//! UI (live event feed). Integrations never talk to the animation engine
//! directly — priority decisions belong to the rule engine alone.

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    /// Which integration produced this, e.g. "cli", "system", "device".
    pub source: String,
    /// What happened, e.g. "progress", "run_failed", "screen_locked".
    #[serde(rename = "type")]
    pub event_type: String,
    /// Source-specific data, e.g. {"percent": 42}.
    #[serde(default)]
    pub payload: serde_json::Value,
    /// Milliseconds since the unix epoch.
    #[serde(default = "now_ms")]
    pub ts: i64,
    /// Shared by the live UI feed and SQLite history, even for identical events.
    #[serde(rename = "logId", skip_deserializing)]
    pub log_id: Option<i64>,
    /// Snapshot of the poller's change notification, without any secret.
    #[serde(skip)]
    pub(crate) poll_version: Option<tokio::sync::watch::Receiver<()>>,
}

impl Event {
    pub fn new(source: &str, event_type: &str, payload: serde_json::Value) -> Self {
        Self::at(source.to_owned(), event_type.to_owned(), payload, now_ms())
    }

    pub fn at(source: String, event_type: String, mut payload: serde_json::Value, ts: i64) -> Self {
        // Older lightctl versions joined argv with spaces. An executable
        // containing spaces is indistinguishable from one with arguments.
        // Apply the same rule to the live feed, history and replays.
        if source == "cli"
            && matches!(
                event_type.as_str(),
                "run_started" | "run_failed" | "run_succeeded"
            )
        {
            if let Some(command) = payload.get_mut("command") {
                let basename = command
                    .as_str()
                    .filter(|s| !s.contains(char::is_whitespace) && !s.contains(char::is_control))
                    .and_then(|s| std::path::Path::new(s).file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("[redacted]");
                *command = serde_json::Value::String(basename.to_owned());
            }
        }
        Self {
            source,
            event_type,
            payload,
            ts,
            log_id: None,
            poll_version: None,
        }
    }

    /// Drop results queued before a credential change. Hold the read guard
    /// through dispatch so the change cannot race a late overlay or log entry.
    pub fn if_current(mut self, dispatch: impl FnOnce(Self)) {
        let poll = self.poll_version.take();
        let version = poll.as_ref().map(|rx| rx.borrow());
        if !version.as_ref().is_some_and(|v| v.has_changed()) {
            dispatch(self);
        }
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub type Bus = broadcast::Sender<Event>;

pub fn new_bus() -> Bus {
    // 256 of backlog: a slow subscriber lags (and is told so) rather than
    // blocking publishers.
    broadcast::channel(256).0
}
