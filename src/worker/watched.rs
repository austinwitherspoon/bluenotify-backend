//! Keeps track of which Bluesky users we need to look out for.

use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::timeout;
use tracing::{error, info};

use super::follows::fill_in_missing_follows;
use crate::db::{accounts, notification_settings, DBPool};
use crate::Error;

const RETRY_DELAY: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Users {
    /// Users somebody wants notifications for
    watched: HashSet<String>,
    /// Bluesky accounts of the people using the app
    bluenotify: HashSet<String>,
}

pub struct WatchedUsers {
    pool: DBPool,
    users: RwLock<Users>,
}

impl WatchedUsers {
    pub fn new(pool: DBPool) -> Self {
        Self {
            pool,
            users: RwLock::default(),
        }
    }

    pub fn is_watched(&self, did: &str) -> bool {
        self.users.read().unwrap().watched.contains(did)
    }

    pub fn is_bluenotify(&self, did: &str) -> bool {
        self.users.read().unwrap().bluenotify.contains(did)
    }

    /// Reload the users from the database, and look up who any new app users follow.
    pub async fn refresh(&self) -> Result<(), Error> {
        let (watched, bluenotify) = timeout(Duration::from_secs(45), self.load()).await??;
        info!(
            "Updated watched users: {}, bluenotify users: {}",
            watched.len(),
            bluenotify.len()
        );

        let has_new_users = {
            let mut users = self.users.write().unwrap();
            let has_new_users = !bluenotify.is_subset(&users.bluenotify);
            *users = Users {
                watched,
                bluenotify,
            };
            has_new_users
        };

        if has_new_users {
            info!("New bluenotify users found, rescanning follows.");
            let pool = self.pool.clone();
            tokio::spawn(async move {
                if let Err(e) = fill_in_missing_follows(pool).await {
                    error!("Error filling in missing follows: {:?}", e);
                }
            });
        }
        Ok(())
    }

    async fn load(&self) -> Result<(HashSet<String>, HashSet<String>), Error> {
        let mut conn = self.pool.get().await?;
        let watched = notification_settings::table
            .select(notification_settings::following_did)
            .distinct()
            .load::<String>(&mut conn)
            .await?;
        let bluenotify = accounts::table
            .select(accounts::account_did)
            .distinct()
            .load::<String>(&mut conn)
            .await?;
        Ok((
            watched.into_iter().collect(),
            bluenotify.into_iter().collect(),
        ))
    }
}

/// Refresh the watched users whenever the web server changes any settings.
pub async fn refresh_forever(
    watched_users: Arc<WatchedUsers>,
    settings_changed: Arc<Notify>,
) -> Result<(), Error> {
    loop {
        settings_changed.notified().await;
        while let Err(e) = watched_users.refresh().await {
            error!("Error updating watched users: {:?}", e);
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }
}
