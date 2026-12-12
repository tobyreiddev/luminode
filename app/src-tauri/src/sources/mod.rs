//! Event sources. Each source is a task/thread that pushes uniform
//! [`crate::events::Event`]s onto the bus and knows nothing about rules or
//! animations.
//!
//! Implemented today:
//! * `lightctl` — unix socket fed by the `lightctl` CLI (progress bars,
//!   command wrappers, arbitrary script events, the Claude Code bridge).
//! * `screenlock` — macOS screen lock/unlock distributed notifications.
//! * `call` — macOS mic/camera-in-use polling → system/call_started|ended.
//! * `display` — macOS display sleep → system/display_slept|woke.
//! * `schedule` — user-defined daily times → time/* events or idle swaps.
//! * `slack` — status/presence polling (token in keychain).
//! * `calendar` — secret iCal URL polling (URL in keychain).
//!
//! Planned (see docs/integrations.md): MS Teams presence, Gmail/IMAP
//! new-mail, Windows/Linux screen lock. Each should live in its own module
//! here, own its polling/webhook loop, and emit events — priority handling
//! stays in the trigger engine.

pub mod calendar;
pub mod call;
pub mod display;
pub mod lightctl;
pub mod schedule;
pub mod screenlock;
pub mod slack;

use crate::events::{Bus, Event};
use tokio::sync::watch;

// One watch receiver tracks the credential used for this poll. Requests
// race a clone so cancellation leaves the wakeup pending for tick().
struct Poller {
    changes: watch::Receiver<()>,
    interval: tokio::time::Interval,
}

impl Poller {
    fn new(changes: &watch::Sender<()>, seconds: u64) -> Self {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(seconds));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Self {
            changes: changes.subscribe(),
            interval,
        }
    }

    /// Return true when the caller must forget the old account's state.
    async fn tick(&mut self) -> bool {
        tokio::select! {
            biased;
            _ = self.changes.changed() => {
                self.interval.reset();
                true
            }
            _ = self.interval.tick() => false,
        }
    }

    async fn request<T>(&self, request: impl std::future::Future<Output = T>) -> Option<T> {
        let mut changes = self.changes.clone();
        tokio::select! {
            biased;
            _ = changes.changed() => None,
            result = request => Some(result),
        }
    }

    fn update_health(&self, update: impl FnOnce()) {
        let version = self.changes.borrow();
        if !version.has_changed() {
            update();
        }
    }

    fn send(&self, bus: &Bus, mut event: Event) {
        // Credentials can also change during synchronous calendar parsing.
        if self.changes.has_changed().unwrap_or(true) {
            return;
        }
        event.poll_version = Some(self.changes.clone());
        let _ = bus.send(event);
    }
}

// Check every chunk as well as Content-Length, which can be missing.
async fn read_body(mut response: reqwest::Response, max: usize) -> Option<Vec<u8>> {
    if !response.status().is_success() || response.content_length().is_some_and(|n| n > max as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > max - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn credential_change_cancels_an_in_flight_request_and_wakes_the_next_poll() {
        let (changes, _) = watch::channel(());
        let mut poller = Poller::new(&changes, 120);
        assert!(!poller.tick().await);
        let stale = poller.request(async {
            changes.send_replace(());
            std::future::pending::<()>().await
        });
        let timeout = std::time::Duration::from_secs(1);
        assert!(tokio::time::timeout(timeout, stale)
            .await
            .unwrap()
            .is_none());
        assert!(tokio::time::timeout(timeout, poller.tick()).await.unwrap());
        assert_eq!(poller.request(async { 7 }).await, Some(7));
    }

    #[tokio::test]
    async fn changed_credentials_discard_queued_events_and_accept_the_new_account() {
        let (changes, _) = watch::channel(());
        let mut poller = Poller::new(&changes, 30);
        let bus = crate::events::new_bus();
        let mut rx = bus.subscribe();
        let event = || Event::new("slack", "presence_active", serde_json::Value::Null);
        poller.send(&bus, event());
        changes.send_replace(());
        poller.update_health(|| panic!("stale health update"));
        poller.send(&bus, event());
        assert_eq!(rx.len(), 1);
        // Both branches are ready. The stale result must lose.
        assert_eq!(poller.request(async { 1 }).await, None);
        assert!(poller.tick().await);
        poller.send(&bus, event());
        let mut accepted = false;
        rx.try_recv().unwrap().if_current(|_| panic!("stale event"));
        rx.try_recv().unwrap().if_current(|_| accepted = true);
        assert!(accepted);
    }

    #[tokio::test]
    async fn enforces_body_limit_without_content_length() {
        for (limit, expected) in [(5, None), (6, Some(b"abcdef".to_vec()))] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n").await.unwrap();
            });
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(3))
                .build()
                .unwrap();
            assert_eq!(
                read_body(client.get(&url).send().await.unwrap(), limit).await,
                expected
            );
            server.await.unwrap();
        }
    }
}
