//! Remembers how far into the Jetstream we've read.

use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info};

use super::jetstream::CURSOR_REWIND_US;
use crate::db::timestamp::SerializableTimestamp;
use crate::db::{jetstream_checkpoints, with_timeout, DBPool};
use crate::Error;

const CHECKPOINT_KEY: &str = "default";
const SAVE_INTERVAL: Duration = Duration::from_secs(60);

/// The timestamp (`time_us`) of the last event that was dealt with.
///
/// It's tracked in memory for every event, and only written to the database once in a while.
/// After a crash the events since the last save are read again, which is harmless as the post
/// queue ignores posts it already knows.
pub struct Checkpoint {
    pool: DBPool,
    /// 0 if there is none yet
    current: AtomicI64,
    saved: AtomicI64,
    /// Never save anything later than this
    limit: AtomicI64,
}

impl Checkpoint {
    /// Continue from the saved checkpoint. If there is none, start right after the event at
    /// `initial`, or with live events.
    pub async fn load(pool: DBPool, initial: Option<i64>) -> Result<Self, Error> {
        let time_us = with_timeout(async {
            let mut conn = pool.get().await?;
            let time_us = jetstream_checkpoints::table
                .find(CHECKPOINT_KEY)
                .select(jetstream_checkpoints::time_us)
                .first::<i64>(&mut conn)
                .await
                .optional()?;
            Ok(time_us)
        })
        .await?;

        match time_us {
            Some(time_us) => info!("Resuming jetstream from checkpoint {}", time_us),
            None => match initial {
                Some(time_us) => info!("No jetstream checkpoint, starting after {}", time_us),
                None => info!("No jetstream checkpoint, starting with live events."),
            },
        }
        // Resuming goes back a bit from the checkpoint to be safe, as posts we already know are
        // ignored. We don't know the posts from before `initial`, so make up for that.
        let time_us = time_us
            .or(initial.map(|time_us| time_us + CURSOR_REWIND_US + 1))
            .unwrap_or(0);
        Ok(Self {
            pool,
            current: AtomicI64::new(time_us),
            saved: AtomicI64::new(time_us),
            limit: AtomicI64::new(i64::MAX),
        })
    }

    pub fn get(&self) -> Option<i64> {
        Some(AtomicI64::load(&self.current, Ordering::Relaxed)).filter(|time_us| *time_us > 0)
    }

    /// Move forward to `time_us`. Never moves backwards.
    pub fn advance(&self, time_us: i64) {
        self.current.fetch_max(time_us, Ordering::Relaxed);
    }

    /// Make sure the event at `time_us` is read again after a restart, because we have to stop
    /// before being done with it.
    pub fn replay_from(&self, time_us: i64) {
        self.limit.fetch_min(time_us, Ordering::Relaxed);
    }

    pub async fn save(&self) -> Result<(), Error> {
        let time_us = AtomicI64::load(&self.current, Ordering::Relaxed)
            .min(AtomicI64::load(&self.limit, Ordering::Relaxed));
        if time_us == AtomicI64::load(&self.saved, Ordering::Relaxed) {
            return Ok(());
        }
        let values = (
            jetstream_checkpoints::time_us.eq(time_us),
            jetstream_checkpoints::updated_at.eq(SerializableTimestamp::now()),
        );
        with_timeout(async {
            let mut conn = self.pool.get().await?;
            diesel::insert_into(jetstream_checkpoints::table)
                .values((jetstream_checkpoints::key.eq(CHECKPOINT_KEY), values))
                .on_conflict(jetstream_checkpoints::key)
                .do_update()
                .set(values)
                .execute(&mut conn)
                .await?;
            Ok(())
        })
        .await?;
        self.saved.store(time_us, Ordering::Relaxed);
        debug!("Saved jetstream checkpoint {}", time_us);
        Ok(())
    }
}

pub async fn save_forever(checkpoint: Arc<Checkpoint>) -> Result<(), Error> {
    loop {
        tokio::time::sleep(SAVE_INTERVAL).await;
        if let Err(e) = checkpoint.save().await {
            error!("Error saving jetstream checkpoint: {:?}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDb;

    #[tokio::test]
    async fn checkpoint_survives_restart() {
        let Some(db) = TestDb::create().await else {
            return;
        };
        let checkpoint = Checkpoint::load(db.pool(), None).await.unwrap();
        assert_eq!(checkpoint.get(), None);
        checkpoint.save().await.unwrap();
        assert_eq!(Checkpoint::load(db.pool(), None).await.unwrap().get(), None);

        checkpoint.advance(1_739_074_582_960_891);
        checkpoint.advance(5);
        assert_eq!(Checkpoint::load(db.pool(), None).await.unwrap().get(), None);
        checkpoint.save().await.unwrap();

        let restarted = Checkpoint::load(db.pool(), None).await.unwrap();
        assert_eq!(restarted.get(), Some(1_739_074_582_960_891));
        restarted.advance(1_739_074_582_960_892);
        restarted.save().await.unwrap();
        assert_eq!(
            Checkpoint::load(db.pool(), None).await.unwrap().get(),
            Some(1_739_074_582_960_892)
        );

        // An unfinished event moves it back, even if it was saved already
        restarted.replay_from(1_739_074_582_960_000);
        restarted.replay_from(1_739_074_582_960_500);
        restarted.advance(1_739_074_582_970_000);
        restarted.save().await.unwrap();
        assert_eq!(
            Checkpoint::load(db.pool(), None).await.unwrap().get(),
            Some(1_739_074_582_960_000)
        );
    }

    #[tokio::test]
    async fn initial_position_is_only_used_without_checkpoint() {
        let Some(db) = TestDb::create().await else {
            return;
        };
        let initial = 1_739_074_582_960_891;
        let checkpoint = Checkpoint::load(db.pool(), Some(initial)).await.unwrap();
        assert_eq!(checkpoint.get().unwrap() - CURSOR_REWIND_US, initial + 1);

        let later = initial + 60_000_000;
        checkpoint.advance(later);
        checkpoint.save().await.unwrap();
        let restarted = Checkpoint::load(db.pool(), Some(initial)).await.unwrap();
        assert_eq!(restarted.get(), Some(later));
    }
}
