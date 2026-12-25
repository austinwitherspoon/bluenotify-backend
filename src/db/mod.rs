pub mod models;
pub mod schema;
pub mod timestamp;

pub use models::*;
pub use schema::*;

use deadpool::managed::Timeouts;
use deadpool::Runtime;
use diesel::prelude::*;
use diesel_async::pooled_connection::deadpool::Pool;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use diesel_async::AsyncPgConnection;
use diesel_migrations::{embed_migrations, EmbeddedMigrations, MigrationHarness};
use std::future::Future;
use std::time::Duration;

pub type DBPool = Pool<AsyncPgConnection>;
pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("./migrations");

/// How long to wait for a free connection. Generous, as it's normal to queue when it's busy.
const POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long connecting, or checking that a connection still works, may take
const POOL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the queries the worker can't continue without may take, see [`with_timeout`]
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Fail instead of waiting forever if the database stops answering. The connection is checked
/// before it's used again, so a broken one gets replaced.
pub async fn with_timeout<T>(
    query: impl Future<Output = Result<T, crate::Error>>,
) -> Result<T, crate::Error> {
    tokio::time::timeout(QUERY_TIMEOUT, query)
        .await
        .map_err(|_| "Database query timed out")?
}

/// Connect to postgres and get a pool. By default its size depends on the number of CPUs.
pub fn get_pool(
    max_size: Option<usize>,
) -> Result<DBPool, Box<dyn std::error::Error + Send + Sync>> {
    tracing::info!("Connecting to database...");
    let pg_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pg_config = AsyncDieselConnectionManager::<diesel_async::AsyncPgConnection>::new(&pg_url);
    let mut builder = Pool::builder(pg_config);
    if let Some(max_size) = max_size {
        builder = builder.max_size(max_size);
    }
    let pg_pool = builder
        .runtime(Runtime::Tokio1)
        .timeouts(Timeouts {
            wait: Some(POOL_WAIT_TIMEOUT),
            create: Some(POOL_CONNECT_TIMEOUT),
            recycle: Some(POOL_CONNECT_TIMEOUT),
        })
        .build()?;
    tracing::info!("Created Database pool.");
    Ok(pg_pool)
}

/// Run any pending migrations
pub fn run_migrations() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing::info!("Running migrations...");
    let pg_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let mut connection = PgConnection::establish(&pg_url)?;
    connection.run_pending_migrations(MIGRATIONS)?;
    tracing::info!("Migrations complete.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn stuck_queries_fail() {
        let result = with_timeout(std::future::pending::<Result<(), crate::Error>>()).await;
        assert!(result.is_err());
        assert_eq!(with_timeout(async { Ok(1) }).await.unwrap(), 1);
    }
}
