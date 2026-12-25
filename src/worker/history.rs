//! Keeps the notification history shown in the app from growing forever.

use diesel::prelude::*;
use diesel::sql_types::BigInt;
use diesel_async::RunQueryDsl;
use std::time::Duration;
use tracing::{debug, error};

use crate::db::{notifications, DBPool};
use crate::Error;

const MAX_AGE: chrono::Duration = chrono::Duration::days(30);
const MAX_PER_USER: i64 = 100;
const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Delete old notifications, and all but the most recent ones of each user
async fn prune(pool: &DBPool, max_per_user: i64) -> Result<(), Error> {
    let cutoff = (chrono::Utc::now() - MAX_AGE).naive_utc();
    let mut conn = pool.get().await?;
    let expired = diesel::delete(notifications::table.filter(notifications::created_at.lt(cutoff)))
        .execute(&mut conn)
        .await?;
    let excess = diesel::sql_query(
        "DELETE FROM notifications WHERE id IN (
            SELECT id FROM (
                SELECT id, row_number() OVER (
                    PARTITION BY user_id ORDER BY created_at DESC, id DESC
                ) AS position
                FROM notifications
            ) AS ranked
            WHERE position > $1
        )",
    )
    .bind::<BigInt, _>(max_per_user)
    .execute(&mut conn)
    .await?;
    debug!(
        "Deleted {} old and {} excess notifications",
        expired, excess
    );
    Ok(())
}

pub async fn prune_forever(pool: DBPool) -> Result<(), Error> {
    loop {
        if let Err(e) = prune(&pool, MAX_PER_USER).await {
            error!("Error pruning notifications: {:?}", e);
        }
        tokio::time::sleep(PRUNE_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDb;

    #[tokio::test]
    async fn keeps_recent_notifications_of_each_user() {
        let Some(db) = TestDb::create().await else {
            return;
        };
        let pool = db.pool();
        let mut conn = pool.get().await.unwrap();
        for (user, title, days_ago) in [
            ("a", "a1", 1),
            ("a", "a3", 3),
            ("a", "a2", 2),
            ("b", "b29", 29),
            ("b", "b31", 31),
        ] {
            let created_at = (chrono::Utc::now() - chrono::Duration::days(days_ago)).naive_utc();
            diesel::insert_into(notifications::table)
                .values((
                    notifications::user_id.eq(user),
                    notifications::title.eq(title),
                    notifications::body.eq(""),
                    notifications::url.eq(""),
                    notifications::created_at.eq(created_at),
                ))
                .execute(&mut conn)
                .await
                .unwrap();
        }

        prune(&pool, 2).await.unwrap();
        let left = notifications::table
            .select(notifications::title)
            .order_by(notifications::title)
            .load::<String>(&mut conn)
            .await
            .unwrap();
        assert_eq!(left, vec!["a1", "a2", "b29"]);
    }
}
