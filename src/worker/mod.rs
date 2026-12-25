//! Reads the Bluesky Jetstream and sends notifications for posts from watched users.
//!
//! Posts are stored in the `post_queue` table as soon as they are read (see [`queue`]), and the
//! position in the Jetstream is saved regularly (see [`checkpoint`]). Between them, a restarted
//! server picks up right where it stopped, without losing or repeating notifications.

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{info, warn};

use crate::db::{get_pool, DBPool};
use crate::{env_var, Error};

mod admin;
mod checkpoint;
mod fcm;
mod follows;
mod history;
mod jetstream;
mod notifier;
mod queue;
mod watched;

use checkpoint::Checkpoint;
use fcm::FcmClient;
use jetstream::JetstreamListener;
use notifier::Notifier;
use watched::WatchedUsers;

/// Ignore posts older than this, nobody wants to be notified about them anymore
const OLDEST_POST_AGE: chrono::Duration = chrono::Duration::hours(2);

/// The listener stores one post at a time
const LISTENER_POOL_SIZE: usize = 1;

/// How long work in progress gets to finish when shutting down
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the last save of the checkpoint may take. Together with [`SHUTDOWN_TIMEOUT`] this has
/// to be less than the `stop_grace_period` in docker-compose.yml.
const FINAL_SAVE_TIMEOUT: Duration = Duration::from_secs(5);

const SERVICE_ACCOUNT_PATH: &str = "./cert.json";

/// Run the worker until `shutdown` is cancelled, or part of it fails.
pub async fn run(settings_changed: Arc<Notify>, shutdown: CancellationToken) -> Result<(), Error> {
    let pool = get_pool(None)?;
    let listener_pool = get_pool(Some(LISTENER_POOL_SIZE))?;

    let mock = env_var("MOCK").is_some_and(|mock| mock.eq_ignore_ascii_case("true"));
    let fcm_client = if mock {
        warn!("Mock mode, will not send any notifications!");
        None
    } else {
        Some(FcmClient::new(SERVICE_ACCOUNT_PATH).await?)
    };

    let initial_cursor = env_var("JETSTREAM_INITIAL_CURSOR")
        .map(|cursor| cursor.parse::<i64>())
        .transpose()?;

    run_with(
        pool,
        listener_pool,
        fcm_client,
        jetstream::URLS.map(str::to_string).to_vec(),
        initial_cursor,
        env_var("BIND_ADMIN").unwrap_or("0.0.0.0:8002".to_string()),
        settings_changed,
        shutdown,
    )
    .await
}

async fn run_with(
    pool: DBPool,
    listener_pool: DBPool,
    fcm_client: Option<FcmClient>,
    jetstream_urls: Vec<String>,
    initial_cursor: Option<i64>,
    admin_address: String,
    settings_changed: Arc<Notify>,
    shutdown: CancellationToken,
) -> Result<(), Error> {
    let checkpoint = Arc::new(Checkpoint::load(pool.clone(), initial_cursor).await?);
    let tracker = TaskTracker::new();
    let notifier = Arc::new(Notifier::new(
        pool.clone(),
        fcm_client,
        tracker.clone(),
        shutdown.clone(),
    ));

    // Everything we would be listening for has to be known before reading any events,
    // otherwise they'd be skipped.
    let watched_users = Arc::new(WatchedUsers::new(pool.clone()));
    watched_users.refresh().await?;

    notifier.resume_pending().await?;

    let mut tasks: JoinSet<Result<(), Error>> = JoinSet::new();
    tasks.spawn(watched::refresh_forever(
        watched_users.clone(),
        settings_changed,
    ));
    tasks.spawn(checkpoint::save_forever(checkpoint.clone()));
    tasks.spawn(queue::prune_forever(pool.clone()));
    tasks.spawn(history::prune_forever(pool.clone()));
    tasks.spawn(admin::serve(admin_address, pool.clone()));
    tasks.spawn(
        JetstreamListener {
            urls: jetstream_urls,
            watched_users,
            notifier,
            checkpoint: checkpoint.clone(),
            pool,
            queue_pool: listener_pool,
            tracker: tracker.clone(),
            shutdown: shutdown.clone(),
        }
        .listen_forever(),
    );

    // None of these tasks should ever end on their own
    let result = tokio::select! {
        _ = shutdown.cancelled() => Ok(()),
        Some(result) = tasks.join_next() => match result {
            Ok(Ok(())) => Err("A worker task stopped unexpectedly".into()),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(e.into()),
        },
    };

    shutdown.cancel();
    tasks.shutdown().await;

    tracker.close();
    info!("Waiting for {} tasks to finish.", tracker.len());
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, tracker.wait())
        .await
        .is_ok()
    {
        tokio::time::timeout(FINAL_SAVE_TIMEOUT, checkpoint.save()).await??;
    } else {
        // Keep the previous checkpoint, so whatever is unfinished gets replayed on startup
        warn!("{} tasks did not finish in time.", tracker.len());
    }
    info!("Worker shut down.");

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{accounts, notification_settings, notifications, users, NotificationType};
    use crate::test_support::TestDb;
    use axum::{extract::State, routing::post, Json, Router};
    use diesel::prelude::*;
    use diesel_async::RunQueryDsl;
    use futures::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    use tokio_tungstenite::tungstenite::Message;

    async fn start_fake_fcm() -> (String, UnboundedReceiver<Value>) {
        async fn send(
            State(sent): State<UnboundedSender<Value>>,
            body: Json<Value>,
        ) -> Json<Value> {
            sent.send(body.0).unwrap();
            Json(json!({"name": "projects/test/messages/1"}))
        }
        let (sender, receiver) = unbounded_channel();
        let app = Router::new()
            .route("/v1/projects/test/messages:send", post(send))
            .with_state(sender);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, receiver)
    }

    /// A Jetstream which sends the events to everyone who connects, and reports the requested urls
    async fn start_fake_jetstream(events: Vec<Value>) -> (String, UnboundedReceiver<String>) {
        let (sender, receiver) = unbounded_channel();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/subscribe", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut uri = String::new();
                #[allow(clippy::result_large_err)]
                let callback = |request: &Request, response: Response| {
                    uri = request.uri().to_string();
                    Ok(response)
                };
                let mut socket = tokio_tungstenite::accept_hdr_async(stream, callback)
                    .await
                    .unwrap();
                for event in &events {
                    socket.send(Message::text(event.to_string())).await.unwrap();
                }
                sender.send(uri).unwrap();
                tokio::spawn(async move { while let Some(Ok(_)) = socket.next().await {} });
            }
        });
        (url, receiver)
    }

    fn post_event(did: &str, rkey: &str, time_us: i64) -> Value {
        json!({"did": did, "time_us": time_us, "kind": "commit", "commit": {
            "rev": "1", "operation": "create", "collection": "app.bsky.feed.post", "rkey": rkey,
            "record": {"$type": "app.bsky.feed.post", "text": format!("text of {rkey}"),
                "createdAt": chrono::Utc::now().to_rfc3339()}, "cid": "bafy"}})
    }

    async fn watch(pool: &DBPool, following: &str) {
        let mut conn = pool.get().await.unwrap();
        let user_id = diesel::insert_into(users::table)
            .values(users::fcm_token.eq("token"))
            .returning(users::id)
            .get_result::<i32>(&mut conn)
            .await
            .unwrap();
        diesel::insert_into(accounts::table)
            .values((
                accounts::user_id.eq(user_id),
                accounts::account_did.eq("did:plc:me"),
                // Don't try to look up the follows of this account
                accounts::too_many_follows.eq(true),
            ))
            .execute(&mut conn)
            .await
            .unwrap();
        diesel::insert_into(notification_settings::table)
            .values((
                notification_settings::user_id.eq(user_id),
                notification_settings::user_account_did.eq("did:plc:me"),
                notification_settings::following_did.eq(following),
                notification_settings::post_type.eq(vec![NotificationType::Post]),
            ))
            .execute(&mut conn)
            .await
            .unwrap();
    }

    /// Run the worker until it sent `count` notifications, then shut it down.
    /// Returns the url it connected to and the text of the notifications.
    async fn run_until_sent(
        db: &TestDb,
        events: Vec<Value>,
        count: usize,
    ) -> (String, Vec<String>) {
        let (fcm_url, mut sent) = start_fake_fcm().await;
        let (jetstream_url, mut requests) = start_fake_jetstream(events).await;
        let shutdown = CancellationToken::new();
        let worker = tokio::spawn(run_with(
            db.pool(),
            db.pool(),
            Some(FcmClient::for_tests(fcm_url).await),
            vec![jetstream_url],
            None,
            "127.0.0.1:0".to_string(),
            Arc::new(Notify::new()),
            shutdown.clone(),
        ));
        let mut bodies = Vec::new();
        for _ in 0..count {
            let message = tokio::time::timeout(Duration::from_secs(30), sent.recv())
                .await
                .expect("Notification was not sent")
                .unwrap();
            assert_eq!(message["message"]["token"], "token");
            let body = &message["message"]["notification"]["body"];
            bodies.push(body.as_str().unwrap().to_string());
        }
        let url = requests.recv().await.unwrap();
        // Give it a chance to send more than it should
        tokio::time::sleep(Duration::from_secs(2)).await;
        shutdown.cancel();
        worker.await.unwrap().unwrap();
        assert!(sent.try_recv().is_err(), "Sent too many notifications");
        bodies.sort();
        (url, bodies)
    }

    #[tokio::test]
    async fn resumes_after_restart_without_losing_or_repeating_posts() {
        let Some(db) = TestDb::create().await else {
            return;
        };
        let pool = db.pool();
        watch(&pool, "did:plc:poster").await;

        let now = chrono::Utc::now().timestamp_micros();
        let first = post_event("did:plc:poster", "first", now);
        let unwatched = post_event("did:plc:stranger", "other", now + 1);
        let (url, sent) = run_until_sent(&db, vec![first.clone(), unwatched], 1).await;
        assert!(!url.contains("cursor="), "{url}");
        assert_eq!(sent, vec!["text of first"]);

        // A post that was received but not processed before the server stopped
        let interrupted = post_event("did:plc:poster", "interrupted", now + 2);
        queue::enqueue(
            &pool,
            "did:plc:poster:interrupted",
            &interrupted.to_string(),
        )
        .await
        .unwrap();

        // The Jetstream replays an event we already dealt with, and one we're still working on
        let second = post_event("did:plc:poster", "second", now + 3);
        let (url, sent) = run_until_sent(&db, vec![first, interrupted, second], 2).await;
        let cursor = now + 1 - 5_000_000;
        assert!(url.ends_with(&format!("&cursor={cursor}")), "{url}");
        assert_eq!(sent, vec!["text of interrupted", "text of second"]);

        // Everything sent also shows up in the app
        let mut conn = pool.get().await.unwrap();
        let stored = notifications::table
            .count()
            .get_result::<i64>(&mut conn)
            .await
            .unwrap();
        assert_eq!(stored, 3);
    }
}
