use axum::extract::{MatchedPath, Path, State};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post, Router};
use axum::Json;
use axum_prometheus::metrics_exporter_prometheus::PrometheusHandle;
use axum_prometheus::PrometheusMetricLayer;
use diesel::prelude::*;
use diesel_async::pooled_connection::deadpool::Object;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use lazy_static::lazy_static;
use prometheus::{self, register_int_gauge, Encoder, IntGauge, TextEncoder};
use serde::Deserialize;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tower_governor::{governor::GovernorConfigBuilder, GovernorLayer};
use tower_http::{classify::ServerErrorsFailureClass, trace::TraceLayer};
use tracing::{debug, error, info, info_span, warn, Span};

use crate::db::timestamp::SerializableTimestamp;
use crate::db::{
    accounts, get_pool, notification_settings, notifications, users, DBPool, NewUser, Notification,
    User, UserAccount, UserSetting,
};

mod client_ip;
mod image;
mod json;
use client_ip::ClientIpKeyExtractor;
use image::{image_client, proxy_post_image};
use json::UserSettings;

lazy_static! {
    static ref SUBSCRIBED_USERS_COUNTER: IntGauge = register_int_gauge!(
        "subscribed_users",
        "The number of users subscribed to bluenotify notifications"
    )
    .unwrap();
    static ref WATCHED_USERS: IntGauge = register_int_gauge!(
        "watched_users",
        "The number of bluesky users watched by the server for updates"
    )
    .unwrap();
}

/// How long open requests get to finish when shutting down
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct AxumState {
    pool: DBPool,
    /// Wakes the worker thread when the set of watched users may have changed
    settings_changed: Arc<Notify>,
    metric_handle: PrometheusHandle,
    image_client: reqwest::Client,
}

async fn get_or_create_user(
    mut conn: &mut Object<AsyncPgConnection>,
    fcm_token: String,
    device_uuid: Option<String>,
) -> Result<User, StatusCode> {
    info!(
        "Creating user if not exists: {} (device_uuid: {:?})",
        fcm_token, device_uuid
    );
    let now = chrono::Utc::now().naive_utc();
    let new_user = NewUser {
        fcm_token: fcm_token.clone(),
        created_at: now.into(),
        updated_at: now.into(),
        device_uuid: device_uuid.clone(),
    };

    // Try lookup by device_uuid if provided
    if let Some(ref uuid) = device_uuid {
        let user_by_uuid = users::table
            .filter(users::device_uuid.eq(uuid))
            .first::<User>(&mut conn)
            .await;
        match user_by_uuid {
            Ok(user) => return Ok(user),
            Err(diesel::result::Error::NotFound) => {
                // fallback to fcm_token below
            }
            Err(error) => {
                error!(
                    "Error checking for existing user by device_uuid {}: {:?}",
                    uuid, error
                );
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    }

    // Fallback to lookup by fcm_token
    let existing_user = users::table
        .filter(users::fcm_token.eq(&fcm_token))
        .first::<User>(&mut conn)
        .await;
    match existing_user {
        Ok(user) => Ok(user),
        Err(diesel::result::Error::NotFound) => {
            let user = diesel::insert_into(users::table)
                .values(new_user)
                .get_result::<User>(&mut conn)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            info!("Created user: {}", fcm_token);
            Ok(user)
        }
        Err(error) => {
            error!(
                "Error checking for existing user {}: {:?}",
                fcm_token, error
            );
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[axum::debug_handler]
async fn get_notifications(
    State(AxumState { pool, .. }): State<AxumState>,
    Path(fcm_token): Path<String>,
) -> Result<String, StatusCode> {
    let mut conn = pool
        .get()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    let results = notifications::table
        .filter(notifications::user_id.eq(&fcm_token))
        .select(Notification::as_select())
        .load(&mut conn)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(serde_json::to_string(&results).unwrap())
}

#[axum::debug_handler]
async fn clear_notifications(
    State(AxumState { pool, .. }): State<AxumState>,
    Path(fcm_token): Path<String>,
) -> Result<String, StatusCode> {
    info!("Clearing notifications for user: {}", fcm_token);
    let mut conn = pool
        .get()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    diesel::delete(notifications::table.filter(notifications::user_id.eq(&fcm_token)))
        .execute(&mut conn)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok("Success".to_string())
}

#[axum::debug_handler]
async fn delete_notification(
    State(AxumState { pool, .. }): State<AxumState>,
    Path((fcm_token, notification_id)): Path<(String, i32)>,
) -> Result<String, StatusCode> {
    info!(
        "deleting notification {} for user: {}",
        notification_id, fcm_token
    );

    let mut conn = pool
        .get()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    diesel::delete(
        notifications::table
            .find(notification_id)
            .filter(notifications::user_id.eq(&fcm_token)),
    )
    .execute(&mut conn)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok("Success".to_string())
}

#[axum::debug_handler]
/// Update the entire settings bundle for a user in one go
async fn update_settings(
    State(AxumState {
        pool,
        settings_changed,
        ..
    }): State<AxumState>,
    Path(fcm_token): Path<String>,
    Json(payload): Json<UserSettings>,
) -> Result<String, StatusCode> {
    info!("Updating settings for user: {}", fcm_token);

    let mut payload = payload.clone();

    let mut conn = pool
        .get()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    // Use device_uuid if provided, otherwise None
    let device_uuid = payload.device_uuid.clone();

    let user = get_or_create_user(&mut conn, fcm_token.clone(), device_uuid.clone()).await?;
    let now: SerializableTimestamp = chrono::Utc::now().naive_utc().into();

    diesel::update(users::table.filter(users::id.eq(&user.id)))
        .set((
            users::updated_at.eq(now),
            users::deleted_at.eq::<Option<SerializableTimestamp>>(None),
            users::device_uuid.eq(device_uuid),
            users::fcm_token.eq(fcm_token.clone()),
            // If fcm_token changed, update last_token_refresh
            users::last_token_refresh.eq(if user.fcm_token != fcm_token {
                Some(now)
            } else {
                user.last_token_refresh
            }),
        ))
        .execute(&mut conn)
        .await
        .map_err(|e| {
            error!("Error updating user: {:?}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    // add any missing accounts from specific settings
    for setting in (&payload.notification_settings).clone() {
        if !&payload
            .accounts
            .iter()
            .any(|account| account.account_did == setting.user_account_did)
        {
            payload.accounts.push(json::Account {
                account_did: setting.user_account_did.clone(),
            });
        }
    }

    for account in &payload.accounts {
        let existing_account = UserAccount::belonging_to(&user)
            .filter(accounts::account_did.eq(&account.account_did))
            .first::<UserAccount>(&mut conn)
            .await;

        match existing_account {
            Ok(_existing_account) => {}
            Err(_) => {
                let new_account = UserAccount {
                    user_id: user.id,
                    account_did: account.account_did.clone(),
                    created_at: now,
                    too_many_follows: false,
                };
                diesel::insert_into(accounts::table)
                    .values(new_account)
                    .execute(&mut conn)
                    .await
                    .map_err(|e| {
                        error!("Error inserting account {}: {:?}", account.account_did, e);
                        StatusCode::INTERNAL_SERVER_ERROR
                    })?;
            }
        }
    }

    diesel::delete(
        accounts::table
            .filter(accounts::user_id.eq(&user.id))
            .filter(
                accounts::account_did.ne_all(
                    payload
                        .accounts
                        .iter()
                        .map(|account| account.account_did.clone())
                        .collect::<Vec<String>>(),
                ),
            ),
    )
    .execute(&mut conn)
    .await
    .map_err(|e| {
        error!("Error deleting accounts: {:?}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    diesel::delete(
        notification_settings::table.filter(notification_settings::user_id.eq(&user.id)),
    )
    .execute(&mut conn)
    .await
    .map_err(|e| {
        error!("Error deleting notification settings: {:?}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    for setting in payload.notification_settings {
        let now = chrono::Utc::now().naive_utc();
        let new_setting = UserSetting {
            user_id: user.id,
            user_account_did: setting.user_account_did,
            following_did: setting.following_did,
            post_type: setting.post_type.clone(),
            word_allow_list: setting.word_allow_list.clone(),
            word_block_list: setting.word_block_list.clone(),
            created_at: now.into(),
        };
        debug!("Inserting notification setting: {:?}", new_setting);
        diesel::insert_into(notification_settings::table)
            .values(new_setting)
            .on_conflict((
                notification_settings::user_id,
                notification_settings::user_account_did,
                notification_settings::following_did,
            ))
            .do_update()
            .set((
                notification_settings::post_type.eq(setting.post_type),
                notification_settings::word_allow_list.eq(setting.word_allow_list),
                notification_settings::word_block_list.eq(setting.word_block_list),
            ))
            .execute(&mut conn)
            .await
            .map_err(|e| {
                error!("Error inserting notification setting: {:?}", e);
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
    }

    info!("Updated settings for user: {}", fcm_token);

    if let Err(e) = update_watched_users(&mut conn, &settings_changed).await {
        error!("Error updating watched users: {:?}", e);
    }

    Ok("Success".to_string())
}

#[axum::debug_handler]
async fn delete_settings(
    State(AxumState {
        pool,
        settings_changed,
        ..
    }): State<AxumState>,
    Path(fcm_token): Path<String>,
) -> Result<String, StatusCode> {
    info!("Deleting settings for user: {}", fcm_token);
    let mut conn = pool
        .get()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    let user = get_or_create_user(&mut conn, fcm_token.clone(), None).await?;

    diesel::delete(
        notification_settings::table.filter(notification_settings::user_id.eq(&user.id)),
    )
    .execute(&mut conn)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    if let Err(e) = update_watched_users(&mut conn, &settings_changed).await {
        error!("Error updating watched users: {:?}", e);
    }

    Ok("Success".to_string())
}

#[derive(Deserialize)]
struct DeleteAccountRequest {
    fcm_token: String,
    device_uuid: Option<String>,
}

#[axum::debug_handler]
async fn delete_account(
    State(AxumState {
        pool,
        settings_changed,
        ..
    }): State<AxumState>,
    Json(payload): Json<DeleteAccountRequest>,
) -> Result<String, StatusCode> {
    let mut conn = pool
        .get()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    // Try lookup by device_uuid if provided, else by fcm_token
    let user: User = if let Some(ref uuid) = payload.device_uuid {
        let user = users::table
            .filter(users::device_uuid.eq(uuid))
            .first::<User>(&mut conn)
            .await;
        match user {
            Ok(user) => user,
            Err(diesel::result::Error::NotFound) => {
                // fallback to fcm_token below
                users::table
                    .filter(users::fcm_token.eq(&payload.fcm_token))
                    .first::<User>(&mut conn)
                    .await
                    .map_err(|_| StatusCode::NOT_FOUND)?
            }
            Err(error) => {
                error!(
                    "Error checking for existing user by device_uuid {}: {:?}",
                    uuid, error
                );
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    } else {
        users::table
            .filter(users::fcm_token.eq(&payload.fcm_token))
            .first::<User>(&mut conn)
            .await
            .map_err(|_| StatusCode::NOT_FOUND)?
    };

    let now: SerializableTimestamp = chrono::Utc::now().naive_utc().into();
    // Delete notification_settings, accounts, and user (CASCADE should handle all if set up)
    diesel::update(users::table.filter(users::id.eq(user.id)))
        .set((users::deleted_at.eq(Some(now)),))
        .execute(&mut conn)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    if let Err(e) = update_watched_users(&mut conn, &settings_changed).await {
        error!("Error updating watched users: {:?}", e);
    }

    Ok("Success".to_string())
}

async fn update_watched_users(
    mut conn: &mut Object<AsyncPgConnection>,
    settings_changed: &Notify,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Tell the worker first, so it reloads even if updating the metrics fails
    settings_changed.notify_one();

    let users_count = crate::db::schema::users::table
        .filter(crate::db::schema::users::dsl::deleted_at.is_null())
        .count()
        .get_result::<i64>(&mut conn)
        .await?;
    SUBSCRIBED_USERS_COUNTER.set(users_count);

    let watched_users = crate::db::schema::notification_settings::table
        .select(crate::db::schema::notification_settings::dsl::following_did)
        .distinct()
        .load::<String>(&mut conn)
        .await?;

    WATCHED_USERS.set(watched_users.len() as i64);

    Ok(())
}

#[axum::debug_handler]
async fn notification_opened(
    State(AxumState { pool, .. }): State<AxumState>,
    Path(fcm_token): Path<String>,
) -> Result<String, StatusCode> {
    let mut conn = pool
        .get()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

    let user = users::table
        .filter(users::fcm_token.eq(&fcm_token))
        .first::<User>(&mut conn)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;

    let now: SerializableTimestamp = chrono::Utc::now().naive_utc().into();

    diesel::update(users::table.filter(users::id.eq(user.id)))
        .set(users::last_interaction.eq(Some(now)))
        .execute(&mut conn)
        .await
        .map_err(|e| {
            error!("Error updating last_interaction: {:?}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    Ok("Success".to_string())
}

async fn metrics(State(AxumState { metric_handle, .. }): State<AxumState>) -> String {
    let mut buffer = vec![];
    let encoder = TextEncoder::new();
    let metric_families = prometheus::gather();
    encoder.encode(&metric_families, &mut buffer).unwrap();
    let mut metrics = String::from_utf8(buffer).unwrap() + "\n";

    // add axum metrics
    metrics += &metric_handle.render();

    metrics
}

fn router(
    pool: DBPool,
    settings_changed: Arc<Notify>,
    prometheus_layer: PrometheusMetricLayer<'static>,
    metric_handle: PrometheusHandle,
    image_client: reqwest::Client,
    trusted_proxies: usize,
) -> Router {
    let governor_conf = Arc::new(
        GovernorConfigBuilder::default()
            .key_extractor(ClientIpKeyExtractor { trusted_proxies })
            .period(Duration::from_millis(200))
            .burst_size(10)
            .finish()
            .unwrap(),
    );
    let governor_limiter = governor_conf.limiter().clone();
    let cleanup_interval = Duration::from_secs(60);
    // a separate background task to clean up
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(cleanup_interval).await;
            governor_limiter.retain_recent();
        }
    });

    Router::new()
        .route("/", get(|| async { "Web server online." }))
        .route("/metrics", get(metrics))
        .route("/notifications/{fcm_token}", get(get_notifications))
        .route(
            "/notifications/{fcm_token}/clear",
            delete(clear_notifications),
        )
        .route(
            "/notifications/{fcm_token}/{notification_id}",
            delete(delete_notification),
        )
        .route("/settings/{fcm_token}", post(update_settings))
        .route("/settings/{fcm_token}", delete(delete_settings))
        .route("/image/{url}", get(proxy_post_image))
        .route(
            "/notifications/{fcm_token}/opened",
            post(notification_opened),
        )
        .route("/account", delete(delete_account))
        .with_state(AxumState {
            pool,
            settings_changed,
            metric_handle,
            image_client,
        })
        .layer(GovernorLayer {
            config: governor_conf,
        })
        .layer(prometheus_layer)
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|request: &Request<_>| {
                    // Log the matched route's path (with placeholders not filled in).
                    // Use request.uri() or OriginalUri if you want the real path.
                    let route = request
                        .extensions()
                        .get::<MatchedPath>()
                        .map(MatchedPath::as_str);

                    // extract fcm_token from the request path
                    // how many slashes until fcm_token?
                    let path = request.uri().path();
                    let fcm_token = match route {
                        Some(route) => {
                            let mut path_parts = path.split('/');
                            let route = route.to_string();
                            let route_parts = route.split('/').collect::<Vec<&str>>();
                            match route_parts.iter().position(|x| *x == "{fcm_token}") {
                                Some(index) => path_parts.nth(index).unwrap_or("").to_string(),
                                None => "".to_string(),
                            }
                        }
                        None => "".to_string(),
                    };

                    info_span!(
                        "http_request",
                        method = ?request.method(),
                        route,
                        token = fcm_token,
                    )
                })
                .on_request(|_request: &Request<_>, _span: &Span| {})
                .on_response(|_response: &Response, _latency: Duration, _span: &Span| {
                    // check if the status was not 2xx
                    if _response.status() != StatusCode::OK {
                        _span.record("error", "true");
                        warn!("Error: {:?}", _response);
                    }
                })
                .on_failure(
                    |_error: ServerErrorsFailureClass, _latency: Duration, _span: &Span| {
                        _span.record("error", "true");
                        warn!("Error status: {:?}", _error);
                    },
                ),
        )
}

/// Serve the web API until `shutdown` is cancelled.
pub async fn run(
    settings_changed: Arc<Notify>,
    shutdown: CancellationToken,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let pool = get_pool(None)?;

    match pool.get().await {
        Ok(mut conn) => {
            if let Err(e) = update_watched_users(&mut conn, &settings_changed).await {
                error!("Error updating watched users: {:?}", e);
            }
        }
        Err(e) => error!("Error getting PG from pool: {:?}", e),
    }

    let trusted_proxies = match crate::env_var("TRUSTED_PROXIES") {
        Some(count) => count.parse::<usize>()?,
        None => 1,
    };
    let (prometheus_layer, metric_handle) = PrometheusMetricLayer::pair();
    let axum_app = router(
        pool,
        settings_changed,
        prometheus_layer,
        metric_handle,
        image_client()?,
        trusted_proxies,
    );

    let addr = std::env::var("BIND_WEB")
        .unwrap_or("0.0.0.0:8004".to_string())
        .parse::<SocketAddr>()?;
    let listener = TcpListener::bind(addr).await?;
    info!("listening on {}", addr);

    let server = axum::serve(
        listener,
        axum_app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown.clone().cancelled_owned());

    tokio::select! {
        result = async { server.await } => result?,
        _ = async {
            shutdown.cancelled().await;
            tokio::time::sleep(SHUTDOWN_TIMEOUT).await;
        } => warn!("Open requests did not finish in time, shutting down anyway."),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewNotification;
    use crate::test_support::TestDb;

    #[tokio::test]
    async fn only_deletes_own_notifications() {
        let Some(db) = TestDb::create().await else {
            return;
        };
        let pool = db.pool();
        let mut conn = pool.get().await.unwrap();
        let id = diesel::insert_into(notifications::table)
            .values(NewNotification {
                user_id: "owner".to_string(),
                title: "title".to_string(),
                body: "body".to_string(),
                url: "url".to_string(),
                image: None,
            })
            .returning(notifications::id)
            .get_result::<i32>(&mut conn)
            .await
            .unwrap();
        let state = AxumState {
            pool: pool.clone(),
            settings_changed: Arc::default(),
            metric_handle: PrometheusMetricLayer::pair().1,
            image_client: reqwest::Client::new(),
        };

        for (token, expected) in [("somebody else", 1), ("owner", 0)] {
            delete_notification(State(state.clone()), Path((token.to_string(), id)))
                .await
                .unwrap();
            let left = notifications::table
                .count()
                .get_result::<i64>(&mut conn)
                .await
                .unwrap();
            assert_eq!(left, expected);
        }
    }
}
