//! Keeps track of who the users of the app follow, for "reply to friend" notifications.

use diesel::dsl::{exists, not};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;
use tokio::time::timeout;
use tracing::{error, info, warn};

use crate::bluesky::{get_following, GetFollowsError};
use crate::db::{account_follows, accounts, AccountFollow, DBPool};
use crate::Error;

/// One of our users followed or unfollowed somebody
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FollowEvent {
    Follow {
        did: String,
        subject: String,
    },
    /// The event doesn't tell us who was unfollowed
    Unfollow {
        did: String,
    },
}

#[derive(Deserialize)]
struct FollowRecord {
    subject: String,
}

impl FollowEvent {
    fn did(&self) -> &str {
        match self {
            FollowEvent::Follow { did, .. } | FollowEvent::Unfollow { did } => did,
        }
    }

    pub fn from_value(event: &Value) -> Result<Self, Error> {
        let did = event["did"].as_str().ok_or("did is missing")?.to_string();
        match event["commit"]["operation"].as_str() {
            Some("create") => {
                let record = FollowRecord::deserialize(&event["commit"]["record"])?;
                Ok(FollowEvent::Follow {
                    did,
                    subject: record.subject,
                })
            }
            Some("delete") => Ok(FollowEvent::Unfollow { did }),
            _ => Err("Unknown operation".into()),
        }
    }
}

/// Fetch everyone the user follows from Bluesky, and update our copy to match
pub async fn rescan_user_follows(did: String, pg_pool: DBPool) {
    info!("Rescanning follows for {}", did);
    let follows = match get_following(&did, None, Some(std::time::Duration::from_millis(500))).await
    {
        Ok(follows) => follows,
        Err(error) => match error {
            GetFollowsError::TooManyFollows(count) => {
                let mut conn = match pg_pool.get().await {
                    Ok(conn) => conn,
                    Err(e) => {
                        error!("Error getting PG from pool: {:?}", e);
                        return;
                    }
                };
                let result = diesel::update(accounts::table)
                    .filter(accounts::account_did.eq(did.clone()))
                    .set(accounts::too_many_follows.eq(true))
                    .execute(&mut conn)
                    .await;
                if let Err(e) = result {
                    error!("Error updating too_many_follows: {:?}", e);
                    return;
                }
                warn!("Too many follows for {}: {}", did, count);
                return;
            }
            GetFollowsError::DisabledAccount => {
                info!("User disabled, deleting account: {}", did);
                let mut conn = match pg_pool.get().await {
                    Ok(conn) => conn,
                    Err(e) => {
                        error!("Error getting PG from pool: {:?}", e);
                        return;
                    }
                };
                let result = diesel::delete(accounts::table)
                    .filter(accounts::account_did.eq(did.clone()))
                    .execute(&mut conn)
                    .await;
                if let Err(e) = result {
                    error!("Error deleting account: {:?}", e);
                    return;
                }
                return;
            }
            _ => {
                error!("Error getting follows: {:?}", error);
                return;
            }
        },
    };
    let mut conn = {
        let conn = pg_pool.get().await;
        match conn {
            Ok(conn) => conn,
            Err(e) => {
                error!("Error getting PG from pool: {:?}", e);
                return;
            }
        }
    };

    let retry = again::RetryPolicy::fixed(Duration::from_millis(2000))
        .with_max_retries(5)
        .with_jitter(false);

    let mut existing_follows = HashSet::new();
    let existing = match account_follows::table
        .filter(account_follows::account_did.eq(did.clone()))
        .load::<AccountFollow>(&mut conn)
        .await
    {
        Ok(existing) => existing,
        Err(e) => {
            error!("Error getting existing follows: {:?}", e);
            return;
        }
    };
    for follow in existing {
        existing_follows.insert(follow.follow_did);
    }

    let to_remove = existing_follows
        .difference(&follows)
        .cloned()
        .collect::<Vec<String>>();

    let to_add = follows
        .difference(&existing_follows)
        .cloned()
        .collect::<Vec<String>>();

    let result = retry
        .retry(|| {
            diesel::delete(
                account_follows::table
                    .filter(account_follows::account_did.eq(did.clone()))
                    .filter(account_follows::follow_did.eq_any(to_remove.clone())),
            )
            .execute(&mut conn)
        })
        .await;

    match result {
        Ok(result) => result,
        Err(e) => {
            error!("Error deleting follows: {:?}", e);
            return;
        }
    };

    let new_follows = to_add
        .iter()
        .map(|follow| AccountFollow {
            account_did: did.clone(),
            follow_did: follow.clone(),
        })
        .collect::<Vec<AccountFollow>>();

    if new_follows.is_empty() {
        return;
    }
    let result = retry
        .retry(|| {
            diesel::insert_into(account_follows::table)
                .values(new_follows.clone())
                .on_conflict_do_nothing()
                .execute(&mut conn)
        })
        .await;
    match result {
        Ok(result) => result,
        Err(e) => {
            error!("Error inserting follows: {:?}", e);
            return;
        }
    };
}

/// Update our copy of the user's follows
pub async fn handle_follow_event(event: FollowEvent, pool: DBPool) {
    info!("Handling follow event: {:?}", event);
    // try forever until it works! We don't want to miss any follow updates
    while let Err(e) = try_handle_follow_event(&event, &pool).await {
        error!("Error handling follow event: {:?}", e);
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn try_handle_follow_event(event: &FollowEvent, pool: &DBPool) -> Result<(), Error> {
    let mut conn = pool.get().await?;
    let too_many_follows = accounts::table
        .select(accounts::too_many_follows)
        .filter(accounts::account_did.eq(event.did()))
        .first::<bool>(&mut conn)
        .await
        .optional()?;
    // If there's no account, the user stopped using the app in the meantime
    if too_many_follows.unwrap_or(true) {
        return Ok(());
    }

    match event {
        FollowEvent::Follow { did, subject } => {
            // On a follow event, we can just insert the follow into the database
            diesel::insert_into(account_follows::table)
                .values(AccountFollow {
                    account_did: did.clone(),
                    follow_did: subject.clone(),
                })
                .on_conflict_do_nothing()
                .execute(&mut conn)
                .await?;
        }
        FollowEvent::Unfollow { did } => {
            // on an unfollow, we can't know what user was unfollowed, so unfortunately have to
            // rescan the entire list of users!
            drop(conn);
            rescan_user_follows(did.clone(), pool.clone()).await;
        }
    }
    Ok(())
}

/// Look up the follows of every account we don't have any for
pub async fn fill_in_missing_follows(pg_pool: DBPool) -> Result<(), Error> {
    let users_to_fill = {
        let mut conn = match pg_pool.get().await {
            Ok(conn) => conn,
            Err(e) => {
                error!("Error getting PG from pool: {:?}", e);
                return Err("Error getting PG from pool!".into());
            }
        };
        accounts::table
            .select(accounts::account_did)
            .filter(accounts::too_many_follows.eq(false))
            .filter(not(exists(account_follows::table.filter(
                account_follows::account_did.eq(accounts::account_did),
            ))))
            .distinct()
            .load::<String>(&mut conn)
            .await?
    };

    info!(
        "Filling in missing follows for {} users",
        users_to_fill.len()
    );

    for user in users_to_fill {
        let result = timeout(
            Duration::from_secs(60 * 2),
            rescan_user_follows(user, pg_pool.clone()),
        )
        .await;
        if result.is_err() {
            error!("Error filling in missing follows: {:?}", result);
            continue;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_follow_events() {
        let follow = json!({"did": "did:plc:a", "time_us": 1, "kind": "commit", "commit": {
            "rev": "1", "operation": "create", "collection": "app.bsky.graph.follow", "rkey": "1",
            "record": {"$type": "app.bsky.graph.follow", "subject": "did:plc:b",
                "createdAt": "2025-02-09T04:16:22.163Z"}, "cid": "1"}});
        assert_eq!(
            FollowEvent::from_value(&follow).unwrap(),
            FollowEvent::Follow {
                did: "did:plc:a".to_string(),
                subject: "did:plc:b".to_string()
            }
        );
        let unfollow = json!({"did": "did:plc:a", "time_us": 1, "kind": "commit", "commit": {
            "rev": "1", "operation": "delete", "collection": "app.bsky.graph.follow", "rkey": "1"}});
        assert_eq!(
            FollowEvent::from_value(&unfollow).unwrap(),
            FollowEvent::Unfollow {
                did: "did:plc:a".to_string()
            }
        );
        assert!(FollowEvent::from_value(&json!({"did": "did:plc:a"})).is_err());
    }
}
