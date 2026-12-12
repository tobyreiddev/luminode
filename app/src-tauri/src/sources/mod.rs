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
