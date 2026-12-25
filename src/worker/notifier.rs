//! Works out who wants to be notified about a post, and notifies them.

use again::RetryPolicy;
use cached::{Cached, TimedSizedCache};
use diesel::dsl::exists;
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use futures::StreamExt;
use lazy_static::lazy_static;
use prometheus::{
    self, register_histogram, register_int_counter, register_int_gauge, Histogram, IntCounter,
    IntGauge,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, info_span, warn, Instrument};

use super::fcm::{FcmClient, FcmError};
use super::{queue, OLDEST_POST_AGE};
use crate::bluesky::{bluesky_browseable_url, parse_created_at, parse_uri};
use crate::db::{
    account_follows, notification_settings, notifications, users, DBPool, NewNotification,
    NotificationType, UserSetting,
};
use crate::Error;

const MAX_NOTIFICATION_AGE: i64 = 30;
const MAX_USER_NOTIFICATIONS: usize = 100;

const NSFW_LABELS: [&str; 7] = [
    "!hide",
    "!warn",
    "!no-unauthenticated",
    "porn",
    "sexual",
    "graphic-media",
    "nudity",
];

/// How many posts to process at the same time
const MAX_CONCURRENT_POSTS: usize = 1000;
/// How long to work on a post before giving up on that attempt
const PROCESS_TIMEOUT: Duration = Duration::from_secs(60 * 5);
/// How long to wait before trying to process a post again
const RETRY_DELAY: Duration = Duration::from_secs(60 * 5);

const PROFILE_CACHE_SIZE: usize = 20_000;
const PROFILE_CACHE_SECONDS: u64 = 60 * 60;

lazy_static! {
    static ref RECEIVED_MESSAGES_COUNTER: IntCounter = register_int_counter!(
        "received_messages",
        "The number of messages received by the server"
    )
    .unwrap();
    static ref NOTIFICATIONS_SENT_COUNTER: IntCounter = register_int_counter!(
        "notifications_sent",
        "The number of notifications sent by the server"
    )
    .unwrap();
    static ref POST_HANDLE_TIME: Histogram = register_histogram!(
        "post_handle_time_seconds",
        "Time spent handling a post",
        vec![
            0.5, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 12.5, 15.0, 17.5, 20.0, 30.0,
            40.0, 50.0, 60.0, 120.0, 180.0, 240.0, 300.0, 360.0
        ]
    )
    .unwrap();
    static ref TOKIO_ALIVE_TASKS: IntGauge = register_int_gauge!(
        "tokio_alive_tasks",
        "The number of living tasks in the tokio runtime"
    )
    .unwrap();
}

#[derive(Debug, Clone, Deserialize)]
pub struct JetstreamPost {
    did: String,
    time_us: u64, // microseconds timestamp
    commit: Commit,
    raw_json: Value,
}

impl JetstreamPost {
    pub fn post_datetime(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let record = &self.commit.record;
        let created_at = match record {
            Record::Post(post) => &post.created_at,
            Record::Repost(repost) => &repost.created_at,
        };
        parse_created_at(created_at).ok()
    }

    fn event_datetime(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        chrono::DateTime::from_timestamp_micros(self.time_us as i64)
    }

    /// Whether it's too late to notify anyone about this post
    pub fn is_too_old(&self) -> bool {
        let oldest = chrono::Utc::now() - OLDEST_POST_AGE;
        // created_at is chosen by the client and may be in the future, so check both
        self.post_datetime().is_some_and(|time| time < oldest)
            || self.event_datetime().is_some_and(|time| time < oldest)
    }

    pub fn post_id(&self) -> String {
        let rkey = &self.commit.rkey;
        let did = &self.did;
        format!("{}:{}", did, rkey)
    }

    fn parse_raw_json(json_string: &str) -> Result<JetstreamPost, Error> {
        let json: Value = serde_json::from_str(json_string)?;
        Self::parse_value(json)
    }

    pub fn parse_value(json: Value) -> Result<JetstreamPost, Error> {
        let did = json["did"].as_str();
        if did.is_none() {
            return Err("did is missing".into());
        }
        let did = did.unwrap().to_string();
        let time_us = json["time_us"].as_u64();
        if time_us.is_none() {
            return Err("time_us is missing".into());
        }
        let time_us = time_us.unwrap();
        let rkey = json["commit"]["rkey"].as_str();
        if rkey.is_none() {
            return Err("rkey is missing".into());
        }
        let rkey = rkey.unwrap().to_string();
        let raw_record = json["commit"]["record"].clone();

        let record = if raw_record["$type"] == "app.bsky.feed.post" {
            Record::Post(serde_json::from_value(raw_record)?)
        } else if raw_record["$type"] == "app.bsky.feed.repost" {
            Record::Repost(serde_json::from_value(raw_record)?)
        } else {
            return Err("unknown record type".into());
        };
        Ok(JetstreamPost {
            did,
            time_us,
            commit: Commit { rkey, record },
            raw_json: json,
        })
    }

    fn get_embed_headline(&self) -> Option<String> {
        return self.raw_json["commit"]["record"]["embed"]["external"]["title"]
            .as_str()
            .map(|s| s.to_string());
    }
}

#[derive(Debug, Clone, Deserialize)]
enum PostType {
    Post,
    Repost,
    Reply,
    Quote,
}

#[derive(Debug, Clone, Deserialize)]
struct Commit {
    rkey: String,
    record: Record,
}

#[derive(Debug, Clone, Deserialize)]
enum Record {
    Post(PostRecord),
    Repost(RepostRecord),
}

#[derive(Debug, Clone, Deserialize)]
struct PostRecord {
    #[serde(alias = "createdAt")]
    created_at: String,
    text: String,
    embed: Option<Embed>,
    reply: Option<ReplyData>,
}

impl PostRecord {
    fn has_external_link(&self) -> bool {
        self.embed
            .as_ref()
            .map_or(false, |embed| embed.embed_type.contains("external"))
    }

    fn has_gif(&self) -> bool {
        let uri: Option<String> = self.embed.as_ref().map_or(None, |embed| {
            embed.external.as_ref().map_or(
                embed.media.as_ref().map_or(None, |media| {
                    media.external.as_ref().map_or(None, |external| {
                        external["uri"].as_str().map(|uri| uri.to_string())
                    })
                }),
                |external| external["uri"].as_str().map(|uri| uri.to_string()),
            )
        });

        uri.map_or(false, |uri| uri.contains(".gif"))
    }
}

#[derive(Debug, Clone, Deserialize)]
struct RepostRecord {
    #[serde(alias = "createdAt")]
    created_at: String,
    subject: RecordReference,
}

#[derive(Debug, Clone, Deserialize)]
struct RecordReference {
    uri: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Embed {
    #[serde(alias = "$type")]
    embed_type: String,
    media: Option<Media>,
    external: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct Media {
    #[serde(alias = "$type")]
    media_type: String,
    external: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReplyData {
    parent: RecordReference,
}

type ProfileCache = Mutex<TimedSizedCache<String, (String, String)>>;

async fn get_bluesky_display_name_and_handle(
    did: &str,
    client: &reqwest::Client,
    cache: &ProfileCache,
) -> Result<(String, String), Error> {
    if let Some(cached) = cache.lock().unwrap().cache_get(did).cloned() {
        debug!("Using cached handle for {:?}", did);
        return Ok(cached);
    }

    debug!("Getting handle for {:?}", did);
    let start = chrono::Utc::now();
    let url = format!(
        "https://public.api.bsky.app/xrpc/app.bsky.actor.getProfile?actor={}",
        did
    );
    let response = client.get(&url).send().await;
    if response.is_err() {
        let msg: String = response.unwrap_err().to_string();
        error!("Error getting handle: {}", msg);
        return Err(msg.into());
    }
    let response = response.unwrap();
    if !response.status().is_success() {
        let msg: String = response.error_for_status().unwrap_err().to_string();
        error!("Error getting handle: {}", msg);
        return Err(msg.into());
    }
    let json: Value = response.json().await?;
    let handle = json["handle"].as_str().unwrap_or("[No handle]");
    let mut display = json["displayName"].as_str().unwrap_or("");

    if display.is_empty() {
        display = handle;
    }

    let end = chrono::Utc::now();
    let duration = end - start;
    debug!("Got handle for {:?} in {:?}", did, duration);

    let result = (display.to_string(), handle.to_string());

    cache
        .lock()
        .unwrap()
        .cache_set(did.to_string(), result.clone());

    Ok(result)
}

async fn load_bluesky_post(uri: &str, client: &reqwest::Client) -> Result<JetstreamPost, Error> {
    let url = format!(
        "https://public.api.bsky.app/xrpc/app.bsky.feed.getPosts?uris={}",
        uri
    );
    let response = client.get(&url).send().await;
    if response.is_err() {
        let msg: String = response.unwrap_err().to_string();
        error!("Error getting post: {}", msg);
        return Err(msg.into());
    }
    let response = response?;
    if !response.status().is_success() {
        let msg: String = response.error_for_status().unwrap_err().to_string();
        error!("Error getting post: {}", msg);
        return Err(msg.into());
    }
    let raw_json_response: Value = response.json().await?;

    if raw_json_response["posts"][0]["record"].is_null() {
        return Err("Post not found.".into());
    }

    let record: Result<PostRecord, _> =
        serde_json::from_value(raw_json_response["posts"][0]["record"].clone());
    if record.is_err() {
        error!("Error deserializing post: {:?}", record);
        return Err(format!("Error deserializing post: {:?}", record).into());
    }
    let (did, rkey) = parse_uri(uri).unwrap_or(("None".to_string(), "None".to_string()));

    let post = JetstreamPost {
        did: did.clone(),
        time_us: 0,
        commit: Commit {
            rkey: rkey.clone(),
            record: Record::Post(record.unwrap()),
        },
        raw_json: serde_json::json!({
            "did": did,
            "time_us": 0,
            "commit": {
                "rkey": rkey,
                "record": raw_json_response["posts"][0]["record"].clone()
            }
        }),
    };

    Ok(post)
}

async fn load_post_image(uri: &str, client: &reqwest::Client) -> Result<Option<String>, Error> {
    let url = format!(
        "https://public.api.bsky.app/xrpc/app.bsky.feed.getPosts?uris={}",
        uri
    );
    let response = client.get(&url).send().await;
    if response.is_err() {
        let msg: String = response.unwrap_err().to_string();
        warn!("Error getting post: {}", msg);
        return Err(msg.into());
    }
    let response = response?;
    if !response.status().is_success() {
        let msg: String = response.error_for_status().unwrap_err().to_string();
        warn!("Error getting post: {}", msg);
        return Err(msg.into());
    }
    let raw_json_response: Value = response.json().await?;

    let labels = raw_json_response["posts"][0]["labels"]
        .as_array()
        .map(|labels| {
            labels
                .iter()
                .map(|label| label["val"].as_str().unwrap_or(""))
                .collect::<Vec<&str>>()
        });
    if let Some(labels) = labels {
        for label in labels {
            if NSFW_LABELS.contains(&label) {
                return Ok(None);
            }
        }
    }

    let image = raw_json_response["posts"][0]["embed"]["images"][0]["thumb"].as_str();
    if let Some(image) = image {
        return Ok(Some(image.to_string()));
    }
    let image = raw_json_response["posts"][0]["embed"]["media"]["images"][0]["thumb"].as_str();
    if let Some(image) = image {
        return Ok(Some(image.to_string()));
    }

    // try to get embedded media thumbnail
    let image = raw_json_response["posts"][0]["embed"]["external"]["thumb"].as_str();
    if let Some(image) = image {
        return Ok(Some(image.to_string()));
    }
    let image = raw_json_response["posts"][0]["embed"]["media"]["external"]["thumb"].as_str();
    if let Some(image) = image {
        return Ok(Some(image.to_string()));
    }

    Ok(None)
}

/// Our right to send the notifications of a post
struct Claim {
    /// Identifies us in the queue
    id: i64,
    /// Whether we may have sent something already, so we have to stop there
    is_used: AtomicBool,
}

/// Process a post once. Unless this returns an error, the post has been completed.
async fn process_post(
    post: &JetstreamPost,
    notifier: &Notifier,
    claim: &Claim,
) -> Result<(), Error> {
    let Notifier {
        client,
        cache,
        pool: pg,
        ..
    } = notifier;
    info!("Processing post: {:?}", post.post_id());
    let poster_did = post.did.clone();
    let mut source_post = post.clone();

    let retry = RetryPolicy::fixed(Duration::from_millis(5000))
        .with_max_retries(10)
        .with_jitter(false);

    let post_type = match &post.commit.record {
        Record::Post(record) => {
            if record.reply.is_some() {
                PostType::Reply
            } else if record.embed.is_some()
                && record
                    .embed
                    .as_ref()
                    .unwrap()
                    .embed_type
                    .contains("app.bsky.embed.record")
            {
                PostType::Quote
            } else {
                PostType::Post
            }
        }
        Record::Repost(record) => {
            source_post = match retry
                .retry(|| {
                    timeout(
                        Duration::from_secs(60 * 1),
                        load_bluesky_post(&record.subject.uri, client),
                    )
                })
                .await
            {
                Ok(Ok(post)) => post,
                Ok(Err(e)) => return Err(format!("Error loading Repost: {:?}", e).into()),
                Err(e) => return Err(format!("Loading Repost timed out: {:?}", e).into()),
            };
            PostType::Repost
        }
    };

    let source_post_record = match &source_post.commit.record {
        Record::Post(record) => record,
        // Shouldn't happen, can't repost a repost, and we should have loaded the source
        Record::Repost(_) => return Err("Repost of a repost".into()),
    };

    info!("Post type: {:?}", post_type);

    let parent_poster_did = source_post_record
        .reply
        .as_ref()
        .and_then(|reply| parse_uri(&reply.parent.uri))
        .map(|(did, _)| did);

    // check if this post has any interested listeners BEFORE downloading anything else
    let fcm_recipients: HashSet<String> = {
        let mut con = pg.get().await?;

        let relevant_users = match post_type {
            PostType::Post | PostType::Quote | PostType::Repost => {
                let poster_did = poster_did.clone();
                let db_post_type = match post_type {
                    PostType::Post => vec![NotificationType::Post],
                    PostType::Quote => vec![NotificationType::Post],
                    PostType::Repost => vec![NotificationType::Repost],
                    _ => unreachable!(),
                };
                notification_settings::table
                    .inner_join(users::table)
                    .filter(notification_settings::following_did.eq(poster_did))
                    .filter(notification_settings::post_type.overlaps_with(db_post_type))
                    .filter(users::deleted_at.is_null())
                    .select((users::fcm_token, <UserSetting>::as_select()))
                    .load::<(String, UserSetting)>(&mut con)
                    .await?
            }
            PostType::Reply => {
                let poster_did = poster_did.clone();
                let Some(parent_poster_did) = parent_poster_did.clone() else {
                    warn!("Reply to an invalid post: {:?}", post);
                    drop(con);
                    queue::complete(pg, &post.post_id(), claim.id).await?;
                    return Ok(());
                };

                notification_settings::table
                    .inner_join(users::table)
                    .filter(notification_settings::following_did.eq(poster_did))
                    .filter(
                        notification_settings::post_type
                            .overlaps_with(vec![NotificationType::Reply])
                            .or(notification_settings::post_type
                                .overlaps_with(vec![NotificationType::ReplyToFriend])
                                .and(exists(
                                    account_follows::table
                                        .filter(
                                            account_follows::account_did
                                                .eq(notification_settings::user_account_did),
                                        )
                                        .filter(account_follows::follow_did.eq(parent_poster_did)),
                                ))),
                    )
                    .filter(users::deleted_at.is_null())
                    .select((users::fcm_token, <UserSetting>::as_select()))
                    .load::<(String, UserSetting)>(&mut con)
                    .await?
            }
        };

        let mut results = HashSet::new();
        for (fcm_token, user_settings) in relevant_users.iter() {
            if let Some(allowed_words) = &user_settings.word_allow_list {
                if !allowed_words.is_empty() {
                    let mut found = false;
                    for word in allowed_words.iter() {
                        if source_post_record
                            .text
                            .to_lowercase()
                            .contains(&word.to_lowercase())
                        {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        continue;
                    }
                }
            }

            if let Some(blocked_words) = &user_settings.word_block_list {
                let mut found = false;
                for word in blocked_words.iter() {
                    if source_post_record
                        .text
                        .to_lowercase()
                        .contains(&word.to_lowercase())
                    {
                        found = true;
                        break;
                    }
                }
                if found {
                    continue;
                }
            }
            results.insert(fcm_token.clone());
        }
        results
    };

    if fcm_recipients.is_empty() {
        info!("No interested listeners for this post");
        queue::complete(pg, &post.post_id(), claim.id).await?;
        return Ok(());
    }
    info!("Interested listeners found: {:?}", fcm_recipients);

    let user_name = retry
        .retry(|| {
            timeout(
                Duration::from_secs(60 * 1),
                get_bluesky_display_name_and_handle(&poster_did, client, cache),
            )
        })
        .await
        .unwrap_or(Ok(("[error loading user]".to_string(), "".to_string())))
        .unwrap_or(("[error loading user]".to_string(), "".to_string()))
        .0;

    let mut notification_title;

    match post_type {
        PostType::Post => {
            notification_title = format!("{} posted:", user_name);
        }
        PostType::Repost => {
            notification_title = format!("{} reposted:", user_name);
        }
        PostType::Quote => {
            notification_title = format!("{} quote posted:", user_name);
        }
        PostType::Reply => {
            // fallback title
            notification_title = format!("{} replied:", user_name);
            if let Some(source_did) = &parent_poster_did {
                let other_username = retry
                    .retry(|| {
                        timeout(
                            Duration::from_secs(60 * 1),
                            get_bluesky_display_name_and_handle(source_did, client, cache),
                        )
                    })
                    .await
                    .unwrap_or(Ok(("[error loading user]".to_string(), "".to_string())))
                    .unwrap_or(("[error loading user]".to_string(), "".to_string()))
                    .0;
                notification_title = format!("{} replied to {}:", user_name, other_username);
            }
        }
    }

    let mut notification_body = source_post_record.text.clone();

    let image: Option<String> = {
        info!("Loading post image..");
        let post_uri = format!(
            "at://{}/app.bsky.feed.post/{}",
            source_post.did, source_post.commit.rkey
        );
        retry
            .retry(|| timeout(Duration::from_secs(20), load_post_image(&post_uri, client)))
            .await
            .unwrap_or(Ok(None))
            .unwrap_or(None)
    };

    if source_post_record.has_external_link() {
        if source_post_record.has_gif() {
            if notification_body.is_empty() {
                notification_body = "[gif]".to_string();
            }
        } else if let Some(headline) = source_post.get_embed_headline() {
            let headline_text = format!("Link: {}", headline);
            if notification_body.is_empty() {
                notification_body = headline_text;
            } else {
                notification_body = format!("{}\n{}", notification_body, headline_text);
            }
        }
    }

    if notification_body.is_empty() && source_post_record.embed.is_some() {
        let mut media_type = source_post_record
            .embed
            .as_ref()
            .unwrap()
            .embed_type
            .clone();
        // if the user is quoting a post, embed is nested
        if source_post_record.embed.as_ref().unwrap().media.is_some() {
            media_type = source_post_record
                .embed
                .as_ref()
                .unwrap()
                .media
                .as_ref()
                .unwrap()
                .media_type
                .clone();
        }
        if media_type.contains("image") {
            if image.is_none() {
                notification_body = "[image]".to_string();
            }
        } else if media_type.contains("video") {
            notification_body = "[video]".to_string();
        } else if media_type.contains("external") {
            notification_body = "[link]".to_string();
        }
    }

    let post_owner_handle = retry
        .retry(|| {
            timeout(
                Duration::from_secs(60 * 1),
                get_bluesky_display_name_and_handle(&source_post.did, client, cache),
            )
        })
        .await
        .unwrap_or(Ok(("".to_string(), (&source_post.did.clone()).to_owned())))
        .unwrap_or(("".to_string(), (&source_post.did.clone()).to_owned()))
        .1;

    let rkey = source_post.commit.rkey.clone();

    let url = bluesky_browseable_url(&post_owner_handle, &rkey, &source_post.did);

    // Complete the post before sending anything: if we get interrupted it's better to miss a
    // notification than to send it twice.
    if !queue::complete(pg, &post.post_id(), claim.id).await? {
        info!("Post was already completed, not sending again.");
        return Ok(());
    }
    claim.is_used.store(true, Ordering::Relaxed);
    NOTIFICATIONS_SENT_COUNTER.inc_by(fcm_recipients.len() as u64);

    let post_time = post.event_datetime();
    if let Some(post_time) = post_time {
        let handle_time = (chrono::Utc::now() - post_time).num_milliseconds() as f64 / 1000.0;
        info!("Post handle time: {:?}", handle_time);
        POST_HANDLE_TIME.observe(handle_time);
    }

    send_notification(
        notifier.fcm_client.clone(),
        fcm_recipients,
        notification_title,
        notification_body,
        image,
        url,
        pg.clone(),
    )
    .await;
    Ok(())
}

async fn update_db_notifications(
    fcm_recipients: HashSet<String>,
    title: String,
    body: String,
    image: Option<String>,
    url: String,
    pg_pool: DBPool,
) {
    let pool = pg_pool.get().await;
    if pool.is_err() {
        error!("Error getting pg connection!");
    } else {
        let mut new_notifications = Vec::new();
        for fcm_token in &fcm_recipients {
            new_notifications.push(NewNotification {
                user_id: fcm_token.clone(),
                title: title.clone(),
                body: body.clone(),
                url: url.clone(),
                image: image.clone(),
            });
        }

        let mut con = pool.unwrap();
        let res = diesel::insert_into(notifications::table)
            .values(&new_notifications)
            .execute(&mut con)
            .await;
        if res.is_err() {
            error!("Error inserting notifications: {:?}", res);
        }
        // remove notifications older than 30 days
        let res = diesel::delete(
            notifications::table.filter(
                notifications::dsl::created_at
                    .lt(chrono::Utc::now().naive_utc()
                        - chrono::Duration::days(MAX_NOTIFICATION_AGE)),
            ),
        )
        .execute(&mut con)
        .await;
        if res.is_err() {
            error!("Error deleting old notifications: {:?}", res);
        }
        for fcm_token in &fcm_recipients {
            let notifications_inner = diesel::alias!(notifications as notifs_inner);

            let result = diesel::delete(
                notifications::table.filter(
                    notifications::dsl::user_id.eq(fcm_token.clone()).and(
                        notifications::dsl::id.ne_all(
                            notifications_inner
                                .select(notifications_inner.field(notifications::dsl::id))
                                .filter(
                                    notifications_inner
                                        .field(notifications::dsl::user_id)
                                        .eq(fcm_token.clone()),
                                )
                                .order_by(
                                    notifications_inner
                                        .field(notifications::dsl::created_at)
                                        .desc(),
                                )
                                .limit(MAX_USER_NOTIFICATIONS as i64),
                        ),
                    ),
                ),
            )
            .execute(&mut con)
            .await;
            if result.is_err() {
                error!("Error deleting old notifications: {:?}", result);
            }
        }
    }
}

async fn send_notification(
    fcm_client: Option<Arc<FcmClient>>,
    fcm_recipients: HashSet<String>,
    title: String,
    body: String,
    image: Option<String>,
    url: String,
    pg: DBPool,
) {
    info!("Sending notification to {} users", fcm_recipients.len());
    info!("Title: {}", title);
    info!("Body: {}", body);
    info!("URL: {}", url);
    info!("Image: {:?}", image);
    let Some(fcm_client) = fcm_client else {
        warn!("Mock mode, will not send notification!");
        return;
    };
    let update_db = update_db_notifications(
        fcm_recipients.clone(),
        title.clone(),
        body.clone(),
        image.clone(),
        url.clone(),
        pg.clone(),
    );
    let mut message = serde_json::json!({
        "validate_only": false,
        "message": {
            "notification": {
                "title": title,
                "body": body
            },
            "data": {
                "url": url,
                "type": "post",
                "text": body,
                "post_user_did": "n/a",
                "post_user_handle": "n/a",
                "post_id": "n/a",
            },
            "android": {
                "priority": "high",
                "notification": {
                    "proxy": "DENY",
                }
            },
            "apns": {
                "payload": {
                    "aps": {
                        "alert": {
                            "title": title,
                            "body": body
                        },
                        "sound": "default"
                    }
                }
            }
        }
    });
    if let Some(image) = image {
        message["message"]["notification"]["image"] = Value::String(image);
    }

    let futures = fcm_recipients.into_iter().map(|fcm_token| {
        let fcm_client = fcm_client.clone();
        let pg = pg.clone();
        let fcm_token = fcm_token.clone();

        let mut message = message.clone();
        message["message"]["token"] = Value::String(fcm_token.clone());

        async move {
            match again::retry(|| {
                send_single_notification(
                    fcm_token.clone(),
                    message.clone(),
                    fcm_client.clone(),
                    pg.clone(),
                )
            })
            .await
            {
                Ok(_) => {
                    info!("Notification sent successfully to {:?}", fcm_token);
                }
                Err(error) => {
                    error!("Error sending notification: {:?}", error);
                }
            }
        }
    });
    let stream = futures::stream::iter(futures).buffer_unordered(10);
    tokio::join!(update_db, stream.collect::<Vec<_>>());
}

async fn send_single_notification(
    fcm_token: String,
    message: serde_json::Value,
    fcm_client: Arc<FcmClient>,
    pg: DBPool,
) -> Result<(), Error> {
    let response = fcm_client.send(message.clone()).await;
    match response {
        Ok(_) => {
            info!("Notification sent successfully to {:?}", fcm_token);
        }
        Err(error) => match &error {
            FcmError::ResponseError(e) => {
                if e.error.code == 404 {
                    warn!("FCM token not found, user deleted. Removing from database.");
                    let mut con = pg.get().await?;
                    let result =
                        diesel::update(users::table.filter(users::fcm_token.eq(fcm_token.clone())))
                            .set(users::deleted_at.eq(chrono::Utc::now().naive_utc()))
                            .execute(&mut con)
                            .await;
                    if result.is_err() {
                        error!("Error deleting notifications: {:?}", result);
                    }
                } else {
                    warn!("Token {:?}", fcm_token);
                    warn!("Payload: {:?}", message);
                    warn!("Error sending notification: {:?}", e);
                    return Err(error.into());
                }
            }
            _ => {
                warn!("Token {:?}", fcm_token);
                warn!("Payload: {:?}", message);
                warn!("Unknown Error sending notification: {:?}", error);
                return Err(error.into());
            }
        },
    }

    Ok(())
}

/// Processes posts, and keeps trying until it succeeds or the post is too old.
pub struct Notifier {
    pool: DBPool,
    /// None in mock mode
    fcm_client: Option<Arc<FcmClient>>,
    client: reqwest::Client,
    cache: ProfileCache,
    permits: Semaphore,
    /// The ids of the posts being processed, including those waiting to be retried
    in_progress: Mutex<HashSet<String>>,
    tracker: TaskTracker,
    shutdown: CancellationToken,
}

impl Notifier {
    pub fn new(
        pool: DBPool,
        fcm_client: Option<FcmClient>,
        tracker: TaskTracker,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            pool,
            fcm_client: fcm_client.map(Arc::new),
            client: reqwest::Client::new(),
            cache: Mutex::new(TimedSizedCache::with_size_and_lifespan(
                PROFILE_CACHE_SIZE,
                PROFILE_CACHE_SECONDS,
            )),
            permits: Semaphore::new(MAX_CONCURRENT_POSTS),
            in_progress: Mutex::default(),
            tracker,
            shutdown,
        }
    }

    /// Continue with the posts that weren't completed when the server last stopped
    pub async fn resume_pending(self: &Arc<Self>) -> Result<(), Error> {
        let pending = queue::pending(&self.pool).await?;
        info!("Resuming {} pending posts", pending.len());
        for (post_id, event) in pending {
            match JetstreamPost::parse_raw_json(&event) {
                Ok(post) => self.clone().spawn_process(post),
                Err(e) => {
                    error!("Invalid event in queue for {}: {:?}", post_id, e);
                    queue::complete(&self.pool, &post_id, rand::random()).await?;
                }
            }
        }
        Ok(())
    }

    /// Process a post from the queue in the background, unless that's already happening
    pub fn spawn_process(self: Arc<Self>, post: JetstreamPost) {
        let Some(in_progress) = InProgress::start(self.clone(), post.post_id()) else {
            debug!("Already processing post: {:?}", post.post_id());
            return;
        };
        info!("Received post: {:?}", post);
        RECEIVED_MESSAGES_COUNTER.inc();
        let span = info_span!("process", post_id = post.post_id());
        let tracker = self.tracker.clone();
        tracker.spawn(
            async move {
                let _in_progress = in_progress;
                self.process_until_completed(post).await
            }
            .instrument(span),
        );
        TOKIO_ALIVE_TASKS.set(Handle::current().metrics().num_alive_tasks() as i64);
    }

    async fn process_until_completed(&self, post: JetstreamPost) {
        let claim = Claim {
            id: rand::random(),
            is_used: AtomicBool::new(false),
        };
        loop {
            let result = if post.is_too_old() {
                info!("Post is too old, ignoring");
                queue::complete(&self.pool, &post.post_id(), claim.id)
                    .await
                    .map(|_| ())
            } else {
                let _permit = self.permits.acquire().await;
                timeout(PROCESS_TIMEOUT, process_post(&post, self, &claim))
                    .await
                    .unwrap_or_else(|_| Err("Processing timed out after 5 minutes".into()))
            };
            match result {
                Ok(()) => return,
                Err(e) if AtomicBool::load(&claim.is_used, Ordering::Relaxed) => {
                    error!(
                        "Error while sending notifications, not sending again: {}",
                        e
                    );
                    return;
                }
                Err(e) if e.to_string().contains("Post not found.") => {
                    warn!("Post not found, will try again: {}", e)
                }
                Err(e) => error!("Error processing post, will try again: {}", e),
            }
            tokio::select! {
                _ = tokio::time::sleep(RETRY_DELAY) => {}
                // It's still in the queue, so it'll be resumed on startup
                _ = self.shutdown.cancelled() => return,
            }
        }
    }
}

/// Keeps a post marked as in progress until it's dropped, even if processing it panics
struct InProgress {
    notifier: Arc<Notifier>,
    post_id: String,
}

impl InProgress {
    /// Returns None if the post is already in progress
    fn start(notifier: Arc<Notifier>, post_id: String) -> Option<Self> {
        let is_new = notifier.in_progress.lock().unwrap().insert(post_id.clone());
        is_new.then_some(Self { notifier, post_id })
    }
}

impl Drop for InProgress {
    fn drop(&mut self) {
        self.notifier
            .in_progress
            .lock()
            .unwrap()
            .remove(&self.post_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_username() {
        let did = "did:plc:jpkjnmydclkafjyicv3s6hcx";
        let cache = Mutex::new(TimedSizedCache::with_size_and_lifespan(10, 60));
        let handle =
            get_bluesky_display_name_and_handle(did, &reqwest::Client::new(), &cache).await;
        assert_eq!(handle.unwrap().1, "austinwitherspoon.com");
    }
    #[tokio::test]
    async fn test_get_post() {
        let uri = "at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lhl4k52fek22";
        let post = load_bluesky_post(uri, &reqwest::Client::new()).await;
        println!("{:?}", post);
        assert!(post.is_ok());
    }

    #[tokio::test]
    async fn test_get_image() {
        let uri = "at://did:plc:vhwscbpufmtoekc5hyz73vpa/app.bsky.feed.post/3lcowibggzk2n";
        let image_url = load_post_image(uri, &reqwest::Client::new())
            .await
            .unwrap()
            .unwrap();
        println!("{:?}", image_url);
        assert!(image_url.contains("https://cdn.bsky.app/img/feed_thumbnail/plain/"));

        let uri = "at://did:plc:vhwscbpufmtoekc5hyz73vpa/app.bsky.feed.post/3lcowy446uk27";
        let image_url = load_post_image(uri, &reqwest::Client::new())
            .await
            .unwrap()
            .unwrap();
        println!("{:?}", image_url);
        assert!(image_url.contains("https://cdn.bsky.app/img/feed_thumbnail/plain/"));

        let uri = "at://did:plc:vhwscbpufmtoekc5hyz73vpa/app.bsky.feed.post/3lkrr752sxc26";
        let image_url = load_post_image(uri, &reqwest::Client::new())
            .await
            .unwrap()
            .unwrap();
        println!("{:?}", image_url);
        assert!(image_url.contains("https://cdn.bsky.app/img/feed_thumbnail/plain/"));

        let nsfw_uri = "at://did:plc:kxrs3pexsaohn2j3d5thkr7r/app.bsky.feed.post/3ljuk522j7s23";
        let image_url = load_post_image(nsfw_uri, &reqwest::Client::new())
            .await
            .unwrap();
        println!("{:?}", image_url);
        assert!(image_url.is_none());

        let embedded_gif = "at://did:plc:kqbyr4gqt6p2l57htlsa4nha/app.bsky.feed.post/3lnuz6fqttk2g";
        let image_url = load_post_image(embedded_gif, &reqwest::Client::new())
            .await
            .unwrap()
            .unwrap();
        println!("{:?}", image_url);
        assert!(image_url.contains("https://cdn.bsky.app/img/feed_thumbnail/plain/"));

        let embedded_gif = "at://did:plc:wwtm5peukhmsjizz3vjkkuxb/app.bsky.feed.post/3lobqk7fihk2p";
        let image_url = load_post_image(embedded_gif, &reqwest::Client::new())
            .await
            .unwrap()
            .unwrap();
        println!("{:?}", image_url);
        assert!(image_url.contains("https://cdn.bsky.app/img/feed_thumbnail/plain/"));
    }

    #[test]
    fn test_models() {
        let inputs = vec![
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1739074582960891,"kind":"commit","commit":{"rev":"3lhprhfyklu24","operation":"create","collection":"app.bsky.feed.post","rkey":"3lhprhfeijk27","record":{"$type":"app.bsky.feed.post","createdAt":"2025-02-09T04:16:22.163Z","embed":{"$type":"app.bsky.embed.recordWithMedia","media":{"$type":"app.bsky.embed.images","images":[{"alt":"","aspectRatio":{"height":670,"width":739},"image":{"$type":"blob","ref":{"$link":"bafkreifyetr44wuxhi7gjzrcnvjpligg2awcvycml37tktvptfh6ylua4q"},"mimeType":"image/jpeg","size":392305}}]},"record":{"$type":"app.bsky.embed.record","record":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"}}},"langs":["en"],"text":""},"cid":"bafyreigxjzf7hiygzsh4cnpndpfjoy5sbai3m5dsejnil2zq6ebqexlioy"}}"#,
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1739075366266743,"kind":"commit","commit":{"rev":"3lhps6qxmsu2e","operation":"create","collection":"app.bsky.feed.post","rkey":"3lhps6qvn3k27","record":{"$type":"app.bsky.feed.post","createdAt":"2025-02-09T04:29:26.015Z","embed":{"$type":"app.bsky.embed.record","record":{"cid":"bafyreib72cfeelnufyrp6ok373i5mcdgypq3ye4qu625p5q6m6grlzioyu","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacy7ydylc22"}},"langs":["en"],"reply":{"parent":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"},"root":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"}},"text":""},"cid":"bafyreihbp6dtgxyg4q77tor3lyvgxy57c2s3zozuvbg3semjfr45hdbkji"}}"#,
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1739070925289753,"kind":"commit","commit":{"rev":"3lhpo2fqaxw2q","operation":"create","collection":"app.bsky.feed.post","rkey":"3lhpo2fqeik2q","record":{"$type":"app.bsky.feed.post","createdAt":"2025-02-09T03:15:25.122Z","embed":{"$type":"app.bsky.embed.record","record":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"}},"langs":["en"],"text":"Quote Post"},"cid":"bafyreibw7kojbp3hwxvnzueihuz4draatigiius2axg5vhablylifstlbu"}}"#,
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1739120673659627,"kind":"commit","commit":{"rev":"3lhr4ezinfv2q","operation":"create","collection":"app.bsky.feed.post","rkey":"3lhr4ezad322p","record":{"$type":"app.bsky.feed.post","createdAt":"2025-02-09T17:04:33.236Z","langs":["en"],"text":"test"},"cid":"bafyreih5742ytclvqqmxtspocjnb7xrp3afxp6x4pwlm72fp6nb4wgw3te"}}"#,
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1739074582960891,"kind":"commit","commit":{"rev":"3lhprhfyklu24","operation":"create","collection":"app.bsky.feed.post","rkey":"3lhprhfeijk27","record":{"$type":"app.bsky.feed.post","createdAt":"2025-02-09T04:16:22.163Z","embed":{"$type":"app.bsky.embed.recordWithMedia","media":{"$type":"app.bsky.embed.images","images":[{"alt":"","aspectRatio":{"height":670,"width":739},"image":{"$type":"blob","ref":{"$link":"bafkreifyetr44wuxhi7gjzrcnvjpligg2awcvycml37tktvptfh6ylua4q"},"mimeType":"image/jpeg","size":392305}}]},"record":{"$type":"app.bsky.embed.record","record":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"}}},"langs":["en"],"text":""},"cid":"bafyreigxjzf7hiygzsh4cnpndpfjoy5sbai3m5dsejnil2zq6ebqexlioy"}}"#,
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1739070925289753,"kind":"commit","commit":{"rev":"3lhpo2fqaxw2q","operation":"create","collection":"app.bsky.feed.post","rkey":"3lhpo2fqeik2q","record":{"$type":"app.bsky.feed.post","createdAt":"2025-02-09T03:15:25.122Z","embed":{"$type":"app.bsky.embed.record","record":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"}},"langs":["en"],"text":"Quote Post"},"cid":"bafyreibw7kojbp3hwxvnzueihuz4draatigiius2axg5vhablylifstlbu"}}"#,
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1739074582960891,"kind":"commit","commit":{"rev":"3lhprhfyklu24","operation":"create","collection":"app.bsky.feed.post","rkey":"3lhprhfeijk27","record":{"$type":"app.bsky.feed.post","createdAt":"2025-02-09T04:16:22.163Z","embed":{"$type":"app.bsky.embed.recordWithMedia","media":{"$type":"app.bsky.embed.images","images":[{"alt":"","aspectRatio":{"height":670,"width":739},"image":{"$type":"blob","ref":{"$link":"bafkreifyetr44wuxhi7gjzrcnvjpligg2awcvycml37tktvptfh6ylua4q"},"mimeType":"image/jpeg","size":392305}}]},"record":{"$type":"app.bsky.embed.record","record":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"}}},"langs":["en"],"text":""},"cid":"bafyreigxjzf7hiygzsh4cnpndpfjoy5sbai3m5dsejnil2zq6ebqexlioy"}}"#,
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1739070946025127,"kind":"commit","commit":{"rev":"3lhpo2zhudg2n","operation":"create","collection":"app.bsky.feed.post","rkey":"3lhpo2zhmos2q","record":{"$type":"app.bsky.feed.post","createdAt":"2025-02-09T03:15:45.808Z","langs":["en"],"reply":{"parent":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"},"root":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"}},"text":"test reply"},"cid":"bafyreib6l7rltqha76gbrcyezukpskh7yf5gtqpdxru72xcjuqabe5ckte"}}"#,
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1739074686768901,"kind":"commit","commit":{"rev":"3lhprkiymb72t","operation":"create","collection":"app.bsky.feed.post","rkey":"3lhprkidbgs27","record":{"$type":"app.bsky.feed.post","createdAt":"2025-02-09T04:18:05.931Z","embed":{"$type":"app.bsky.embed.images","images":[{"alt":"","aspectRatio":{"height":670,"width":739},"image":{"$type":"blob","ref":{"$link":"bafkreifyetr44wuxhi7gjzrcnvjpligg2awcvycml37tktvptfh6ylua4q"},"mimeType":"image/jpeg","size":392305}}]},"langs":["en"],"reply":{"parent":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"},"root":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"}},"text":""},"cid":"bafyreihlqnfjcmph2w3prstvc35lbrmte6yu4kd5b2war5s6qu6efxplq4"}}"#,
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1739075366266743,"kind":"commit","commit":{"rev":"3lhps6qxmsu2e","operation":"create","collection":"app.bsky.feed.post","rkey":"3lhps6qvn3k27","record":{"$type":"app.bsky.feed.post","createdAt":"2025-02-09T04:29:26.015Z","embed":{"$type":"app.bsky.embed.record","record":{"cid":"bafyreib72cfeelnufyrp6ok373i5mcdgypq3ye4qu625p5q6m6grlzioyu","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacy7ydylc22"}},"langs":["en"],"reply":{"parent":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"},"root":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"}},"text":""},"cid":"bafyreihbp6dtgxyg4q77tor3lyvgxy57c2s3zozuvbg3semjfr45hdbkji"}}"#,
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1739075494566375,"kind":"commit","commit":{"rev":"3lhpsckuobb2q","operation":"create","collection":"app.bsky.feed.post","rkey":"3lhpscjtnvs27","record":{"$type":"app.bsky.feed.post","createdAt":"2025-02-09T04:31:32.828Z","embed":{"$type":"app.bsky.embed.external","external":{"description":"ALT: a baby in a striped shirt is covering his face with his hand and says `` dear lort '' .","thumb":{"$type":"blob","ref":{"$link":"bafkreifl5e5bn4gxxnmwuhx6vuhjvppyyi6mg4vryrhtpxxdptkjvyzyx4"},"mimeType":"image/jpeg","size":403665},"title":"a baby in a striped shirt is covering his face with his hand and says `` dear lort '' .","uri":"https://media.tenor.com/rjjtn8dd0tgAAAAC/baby-facepalm.gif?hh=498&ww=498"}},"langs":["en"],"reply":{"parent":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"},"root":{"cid":"bafyreibbg2leljyfcurxfnscsozon7h7ta4hetheopctcejdsmpnfooy4q","uri":"at://did:plc:jpkjnmydclkafjyicv3s6hcx/app.bsky.feed.post/3lacsvjm7o62x"}},"text":""},"cid":"bafyreig4ckxykhrryffns2am7zbe7rzo4dxt6j427cucxy4ig4iczzrk4y"}}"#,
            r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1742444562673094,"kind":"commit","commit":{"rev":"3lkrtymntgd2s","operation":"create","collection":"app.bsky.feed.post","rkey":"3lkrtyku3mc2e","record":{"$type":"app.bsky.feed.post","createdAt":"2025-03-20T04:22:40.190Z","embed":{"$type":"app.bsky.embed.external","external":{"description":"Russian and Chinese channels only the 'tip of the iceberg', boosted by 'an extensive covert network' of state-linked channels","thumb":{"$type":"blob","ref":{"$link":"bafkreihxojdpg3wlvz3blhkk7kp7mluyu6kshc6wgleaqam2j2np3zlvzu"},"mimeType":"image/jpeg","size":589090},"title":"Disinformation by hostile states a 'threat to democracies'","uri":"https://www.irishexaminer.com/news/arid-41596729.html?utm_source=dlvr.it\u0026utm_medium=bluesky"}},"langs":["en"],"text":""},"cid":"bafyreihmrr5e634igohte23imabmsvuqmo6ukpmtz4tlpchp2dl6rqxioi"}}"#,
        ];

        for input in inputs {
            println!("Json Input: {}", input);
            let post: JetstreamPost = JetstreamPost::parse_raw_json(input).unwrap();
            println!("{:?}\n\n", post);
        }
    }

    #[tokio::test]
    async fn test_get_embed_headline() {
        let input = r#"{"did":"did:plc:vhwscbpufmtoekc5hyz73vpa","time_us":1742444562673094,"kind":"commit","commit":{"rev":"3lkrtymntgd2s","operation":"create","collection":"app.bsky.feed.post","rkey":"3lkrtyku3mc2e","record":{"$type":"app.bsky.feed.post","createdAt":"2025-03-20T04:22:40.190Z","embed":{"$type":"app.bsky.embed.external","external":{"description":"Russian and Chinese channels only the 'tip of the iceberg', boosted by 'an extensive covert network' of state-linked channels","thumb":{"$type":"blob","ref":{"$link":"bafkreihxojdpg3wlvz3blhkk7kp7mluyu6kshc6wgleaqam2j2np3zlvzu"},"mimeType":"image/jpeg","size":589090},"title":"Disinformation by hostile states a 'threat to democracies'","uri":"https://www.irishexaminer.com/news/arid-41596729.html?utm_source=dlvr.it\u0026utm_medium=bluesky"}},"langs":["en"],"text":""},"cid":"bafyreihmrr5e634igohte23imabmsvuqmo6ukpmtz4tlpchp2dl6rqxioi"}}"#;
        println!("Json Input: {}", input);
        let post: JetstreamPost = JetstreamPost::parse_raw_json(input).unwrap();
        println!("{:?}\n\n", post);
        let headline = post.get_embed_headline();
        println!("Headline: {:?}", headline);
        assert_eq!(
            headline,
            Some("Disinformation by hostile states a 'threat to democracies'".to_string())
        );

        let post: JetstreamPost = load_bluesky_post(
            "at://did:plc:annmh2aamt3ctc2gubsvi6dj/app.bsky.feed.post/3lkritvwbkg2t",
            &reqwest::Client::new(),
        )
        .await
        .unwrap();
        println!("{:?}\n\n", post);
        let headline = post.get_embed_headline();
        println!("Headline: {:?}", headline);
        assert_eq!(
            headline,
            Some("Disinformation by hostile states a 'threat to democracies'".to_string())
        );
    }

    #[tokio::test]
    async fn test_has_gif() {
        let post_uri = "at://did:plc:kqbyr4gqt6p2l57htlsa4nha/app.bsky.feed.post/3lnuz6fqttk2g";
        let post = match load_bluesky_post(post_uri, &reqwest::Client::new())
            .await
            .unwrap()
            .commit
            .record
        {
            Record::Post(post) => post,
            _ => panic!("Expected a post record"),
        };
        println!("{:?}", post);
        let has_gif = post.has_gif();
        println!("Has GIF: {:?}", has_gif);
        assert_eq!(has_gif, true);

        let post_uri = "at://did:plc:wwtm5peukhmsjizz3vjkkuxb/app.bsky.feed.post/3lobqk7fihk2p";
        let post = match load_bluesky_post(post_uri, &reqwest::Client::new())
            .await
            .unwrap()
            .commit
            .record
        {
            Record::Post(post) => post,
            _ => panic!("Expected a post record"),
        };
        println!("{:?}", post);
        let has_gif = post.has_gif();
        println!("Has GIF: {:?}", has_gif);
        assert_eq!(has_gif, true);
    }
}
