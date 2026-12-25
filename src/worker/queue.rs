//! Posts waiting to be processed, stored in Postgres so they survive a restart.
//!
//! Completed posts are remembered for a while too, so that reading the same event again
//! (after a crash or reconnect) doesn't notify anyone twice.

use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use std::time::Duration;
use tracing::error;

use super::OLDEST_POST_AGE;
use crate::db::timestamp::SerializableTimestamp;
use crate::db::{post_queue, with_timeout, DBPool};
use crate::Error;

const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 10);

/// Store a post, unless we already know about it. Returns whether it still has to be processed.
///
/// That includes posts that were stored before: an earlier attempt may have succeeded without us
/// hearing back from the database.
pub async fn enqueue(pool: &DBPool, post_id: &str, event: &str) -> Result<bool, Error> {
    with_timeout(async {
        let mut conn = pool.get().await?;
        let inserted = diesel::insert_into(post_queue::table)
            .values((
                post_queue::post_id.eq(post_id),
                post_queue::event.eq(event),
                post_queue::received_at.eq(SerializableTimestamp::now()),
            ))
            .on_conflict_do_nothing()
            .execute(&mut conn)
            .await?;
        if inserted > 0 {
            return Ok(true);
        }
        let is_pending = post_queue::table
            .find(post_id)
            .select(post_queue::completed_at.is_null())
            .first::<bool>(&mut conn)
            .await?;
        Ok(is_pending)
    })
    .await
}

/// Mark a post as completed. Returns false if somebody else already did, in which case the caller
/// must not send its notifications.
///
/// If this fails it may still have been completed. Trying again with the same `claim` returns true
/// in that case.
pub async fn complete(pool: &DBPool, post_id: &str, claim: i64) -> Result<bool, Error> {
    with_timeout(async {
        let mut conn = pool.get().await?;
        let updated = diesel::update(post_queue::table.find(post_id))
            .filter(
                post_queue::completed_at
                    .is_null()
                    .or(post_queue::completed_by.is_not_distinct_from(claim)),
            )
            .set((
                post_queue::completed_by.eq(claim),
                post_queue::completed_at.eq(Some(SerializableTimestamp::now())),
                post_queue::event.eq(None::<String>),
            ))
            .execute(&mut conn)
            .await?;
        Ok(updated > 0)
    })
    .await
}

/// The id and event of every post that isn't completed, oldest first.
pub async fn pending(pool: &DBPool) -> Result<Vec<(String, String)>, Error> {
    with_timeout(async {
        let mut conn = pool.get().await?;
        let pending = post_queue::table
            .filter(post_queue::completed_at.is_null())
            .order_by(post_queue::received_at)
            .select((post_queue::post_id, post_queue::event))
            .load::<(String, Option<String>)>(&mut conn)
            .await?;
        Ok(pending
            .into_iter()
            .map(|(post_id, event)| (post_id, event.unwrap_or_default()))
            .collect())
    })
    .await
}

/// Forget posts that were completed so long ago that they'd be ignored for their age anyway
async fn prune(pool: &DBPool) -> Result<(), Error> {
    let cutoff = (chrono::Utc::now() - OLDEST_POST_AGE * 2).naive_utc();
    let mut conn = pool.get().await?;
    diesel::delete(post_queue::table.filter(post_queue::completed_at.lt(cutoff)))
        .execute(&mut conn)
        .await?;
    Ok(())
}

pub async fn prune_forever(pool: DBPool) -> Result<(), Error> {
    loop {
        tokio::time::sleep(PRUNE_INTERVAL).await;
        if let Err(e) = prune(&pool).await {
            error!("Error pruning post queue: {:?}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDb;

    #[tokio::test]
    async fn posts_are_processed_exactly_once() {
        let Some(db) = TestDb::create().await else {
            return;
        };
        let pool = db.pool();
        assert!(enqueue(&pool, "did:a:1", "{}").await.unwrap());
        // Still has to be processed
        assert!(enqueue(&pool, "did:a:1", "{}").await.unwrap());
        assert!(enqueue(&pool, "did:a:2", "{\"b\":1}").await.unwrap());
        assert_eq!(pending(&pool).await.unwrap().len(), 2);

        assert!(complete(&pool, "did:a:1", 1).await.unwrap());
        assert!(!complete(&pool, "did:a:1", 2).await.unwrap());
        // Trying again, after not hearing back the first time
        assert!(complete(&pool, "did:a:1", 1).await.unwrap());
        assert!(!enqueue(&pool, "did:a:1", "{}").await.unwrap());
        assert_eq!(
            pending(&pool).await.unwrap(),
            vec![("did:a:2".to_string(), "{\"b\":1}".to_string())]
        );

        // Recently completed and pending posts are kept, old completed ones aren't
        prune(&pool).await.unwrap();
        assert!(!enqueue(&pool, "did:a:1", "{}").await.unwrap());
        let mut conn = pool.get().await.unwrap();
        let long_ago = (chrono::Utc::now() - chrono::Duration::days(1)).naive_utc();
        diesel::update(post_queue::table.find("did:a:1"))
            .set(post_queue::completed_at.eq(Some(long_ago)))
            .execute(&mut conn)
            .await
            .unwrap();
        prune(&pool).await.unwrap();
        assert_eq!(pending(&pool).await.unwrap().len(), 1);
        assert!(enqueue(&pool, "did:a:1", "{}").await.unwrap());
    }
}
