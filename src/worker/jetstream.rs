//! Listens to the Bluesky Jetstream, and picks out the events we're interested in.

use futures::{SinkExt, StreamExt};
use lazy_static::lazy_static;
use prometheus::{self, register_gauge, register_int_counter, Gauge, IntCounter};
use rand::rng;
use rand::seq::IndexedRandom;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, warn};

use super::checkpoint::Checkpoint;
use super::follows::{handle_follow_event, FollowEvent};
use super::notifier::{JetstreamPost, Notifier};
use super::queue;
use super::watched::WatchedUsers;
use crate::db::DBPool;
use crate::Error;

pub const URLS: [&str; 4] = [
    "wss://jetstream1.us-west.bsky.network/subscribe",
    "wss://jetstream2.us-west.bsky.network/subscribe",
    "wss://jetstream1.us-east.bsky.network/subscribe",
    "wss://jetstream2.us-east.bsky.network/subscribe",
];

/// How far before the checkpoint to resume. We may end up on a different server than before,
/// and their timestamps for the same event differ slightly.
pub const CURSOR_REWIND_US: i64 = 5_000_000;

const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

lazy_static! {
    static ref ALL_MESSAGES_COUNTER: IntCounter = register_int_counter!(
        "all_messages",
        "The number of messages received by the server"
    )
    .expect("Failed to register all_messages counter");
    static ref HANDLED_MESSAGES_COUNTER: IntCounter = register_int_counter!(
        "handled_messages",
        "The number of messages handled by the server"
    )
    .expect("Failed to register handled_messages counter");
    static ref JETSTREAM_LAG: Gauge = register_gauge!(
        "jetstream_lag_seconds",
        "The lag between the Jetstream events and the notifier server"
    )
    .expect("Failed to register jetstream_lag gauge");
}

/// Get the did from an event without parsing it, as we ignore the vast majority of them
fn extract_did(event: &str) -> Option<&str> {
    let (_, rest) = event.split_once("\"did\":\"")?;
    let (did, _) = rest.split_once('"')?;
    Some(did).filter(|did| !did.is_empty())
}

/// Get the timestamp from an event without parsing it
fn extract_time_us(event: &str) -> Option<i64> {
    let (_, rest) = event.split_once("\"time_us\":")?;
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

pub struct JetstreamListener {
    pub urls: Vec<String>,
    pub watched_users: Arc<WatchedUsers>,
    pub notifier: Arc<Notifier>,
    pub checkpoint: Arc<Checkpoint>,
    pub pool: DBPool,
    /// Only used to store posts, so that other work can't hold up reading events
    pub queue_pool: DBPool,
    pub tracker: TaskTracker,
    pub shutdown: CancellationToken,
}

impl JetstreamListener {
    pub async fn listen_forever(self) -> Result<(), Error> {
        let mut delay = Duration::from_secs(1);
        loop {
            let url = self.urls.choose(&mut rng()).ok_or("No URLs found")?;
            let started = Instant::now();
            if let Err(e) = self.connect_and_listen(url).await {
                error!("Jetstream connection failed: {:?}", e);
            }
            // Only slow down if we keep failing right away
            if started.elapsed() > Duration::from_secs(60) {
                delay = Duration::from_secs(1);
            }
            info!("Retrying connection in {:?}...", delay);
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(MAX_RECONNECT_DELAY);
        }
    }

    async fn connect_and_listen(&self, base_url: &str) -> Result<(), Error> {
        let mut url = format!(
            "{}?wantedCollections=app.bsky.feed.post&wantedCollections=app.bsky.feed.repost&wantedCollections=app.bsky.graph.follow",
            base_url
        );
        if let Some(cursor) = self.checkpoint.get() {
            url.push_str(&format!("&cursor={}", cursor - CURSOR_REWIND_US));
        }

        info!("Connecting to {}", url);
        let (mut ws_stream, _) = timeout(Duration::from_secs(30), connect_async(&url)).await??;
        info!("Connected to jetstream.");
        loop {
            let frame = match timeout(Duration::from_secs(10), ws_stream.next()).await? {
                Some(frame) => frame?,
                None => return Err("Stream ended".into()),
            };
            let text = match &frame {
                Message::Close(reason) => {
                    info!(?reason, "Jetstream WebSocket closed");
                    return Ok(());
                }
                Message::Ping(_) => {
                    // Tungstenite queues the Pong when reading a Ping; flush it promptly.
                    ws_stream.flush().await?;
                    continue;
                }
                Message::Text(text) => text.as_str().into(),
                Message::Binary(data) => String::from_utf8_lossy(data),
                _ => continue,
            };
            if text.is_empty() {
                continue;
            }

            ALL_MESSAGES_COUNTER.inc();
            let time_us = extract_time_us(&text);
            if let Some(event_time) = time_us.and_then(chrono::DateTime::from_timestamp_micros) {
                let lag = chrono::Utc::now() - event_time;
                JETSTREAM_LAG.set(lag.num_milliseconds() as f64 / 1000.0);
            }

            self.handle_event(&text).await;

            // Only move on once the event is dealt with, so it can't get lost
            if let Some(time_us) = time_us {
                self.checkpoint.advance(time_us);
            }
        }
    }

    /// Deal with an event. Once this returns, it's safe to never see the event again.
    async fn handle_event(&self, text: &str) {
        let Some(did) = extract_did(text) else {
            error!("No did found in message: {:?}", text);
            return;
        };
        let is_watched = self.watched_users.is_watched(did);
        let is_bluenotify = self.watched_users.is_bluenotify(did);
        if !is_watched && !is_bluenotify {
            return;
        }

        let raw: Value = match serde_json::from_str(text) {
            Ok(raw) => raw,
            Err(e) => {
                error!("Error parsing JSON: {:?} {:?}", e, text);
                return;
            }
        };
        match raw["commit"]["collection"].as_str() {
            Some("app.bsky.graph.follow") if is_bluenotify => match FollowEvent::from_value(&raw) {
                Ok(event) => {
                    let pool = self.pool.clone();
                    let shutdown = self.shutdown.clone();
                    let checkpoint = self.checkpoint.clone();
                    let time_us = extract_time_us(text);
                    self.tracker.spawn(async move {
                        let is_done = handle_follow_event(event, pool, shutdown).await;
                        if let (false, Some(time_us)) = (is_done, time_us) {
                            checkpoint.replay_from(time_us);
                        }
                    });
                }
                Err(e) => error!("Error parsing follow event: {:?}", e),
            },
            Some("app.bsky.feed.post" | "app.bsky.feed.repost") if is_watched => {
                // Deleted posts don't have any content
                if raw["commit"]["cid"].is_string() {
                    self.handle_post(raw, text).await;
                }
            }
            // Account and identity events, or something only relevant for the other kind of user
            _ => debug!("Ignoring event: {:?}", text),
        }
    }

    async fn handle_post(&self, raw: Value, text: &str) {
        let post = match JetstreamPost::parse_value(raw) {
            Ok(post) => post,
            Err(e) => {
                warn!("Failed to deserialize post: {:?}\nData: {}", e, text);
                return;
            }
        };
        if post.post_id().contains('\0') {
            // Not valid, and Postgres could never store it
            warn!("Invalid post id: {:?}", post.post_id());
            return;
        }
        if post.post_datetime().is_none() {
            warn!("Error parsing post datetime: {:?}", post);
            return;
        }
        if post.is_too_old() {
            info!("Post is too old, ignoring: {:?}", post.post_id());
            return;
        }
        HANDLED_MESSAGES_COUNTER.inc();

        // Don't continue without having stored the post. If the database is down for long enough
        // we'll get disconnected, and catch up from the last event once it's back.
        let post_id = post.post_id();
        let is_pending = loop {
            match queue::enqueue(&self.queue_pool, &post_id, text).await {
                Ok(is_pending) => break is_pending,
                Err(e) => {
                    error!("Error storing post {}: {:?}", post_id, e);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        };
        if is_pending {
            self.notifier.clone().spawn_process(post);
        } else {
            debug!("Already completed post: {:?}", post_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_fields_without_parsing() {
        let event = r#"{"did":"did:plc:alice","time_us":1739074582960891,"kind":"commit","commit":{"record":{"text":"\"time_us\":5 \"did\":\"x\""}}}"#;
        assert_eq!(extract_did(event), Some("did:plc:alice"));
        assert_eq!(extract_time_us(event), Some(1739074582960891));
        assert_eq!(extract_did("{}"), None);
        assert_eq!(extract_did(r#"{"did":""}"#), None);
        assert_eq!(extract_time_us("{}"), None);
        assert_eq!(extract_time_us(r#"{"time_us":"#), None);
    }

    #[tokio::test]
    async fn flushes_automatic_pong_and_continues_reading_events() {
        timeout(Duration::from_secs(5), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                socket
                    .send(Message::Ping(b"heartbeat".to_vec().into()))
                    .await
                    .unwrap();
                assert_eq!(
                    socket.next().await.unwrap().unwrap(),
                    Message::Pong(b"heartbeat".to_vec().into())
                );
                socket
                    .send(Message::Pong(b"heartbeat".to_vec().into()))
                    .await
                    .unwrap();
                socket
                    .send(Message::text(r#"{"did":"did:plc:alice"}"#))
                    .await
                    .unwrap();
                socket.close(None).await.unwrap();
            });
            let (mut client, _) = connect_async(format!("ws://{address}")).await.unwrap();
            let ping = client.next().await.unwrap().unwrap();
            assert!(matches!(ping, Message::Ping(_)));
            client.flush().await.unwrap();
            assert!(matches!(
                client.next().await.unwrap().unwrap(),
                Message::Pong(_)
            ));
            let event = client.next().await.unwrap().unwrap();
            assert_eq!(event, Message::text(r#"{"did":"did:plc:alice"}"#));
            assert!(matches!(
                client.next().await.unwrap().unwrap(),
                Message::Close(_)
            ));
            server.await.unwrap();
        })
        .await
        .expect("WebSocket heartbeat test timed out");
    }
}
