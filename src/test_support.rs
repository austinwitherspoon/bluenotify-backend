//! Helpers for tests that need a database.

use diesel::prelude::*;
use diesel_async::pooled_connection::deadpool::Pool;
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
use diesel_migrations::MigrationHarness;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::db::{DBPool, MIGRATIONS};

static NEXT_ID: AtomicU32 = AtomicU32::new(0);

/// A fresh, fully migrated database, dropped at the end of the test.
pub struct TestDb {
    admin_url: String,
    name: String,
    url: String,
}

impl TestDb {
    /// Returns None if `TEST_DATABASE_URL` isn't set, in which case the test should be skipped.
    /// The url must point to a server we're allowed to create databases on.
    pub async fn create() -> Option<Self> {
        let Ok(admin_url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("TEST_DATABASE_URL not set, skipping test");
            return None;
        };
        let name = format!(
            "bluenotify_test_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        );
        let mut url = url::Url::parse(&admin_url).unwrap();
        url.set_path(&name);

        let mut conn = PgConnection::establish(&admin_url).unwrap();
        diesel::sql_query(format!("CREATE DATABASE {name}"))
            .execute(&mut conn)
            .unwrap();
        let mut conn = PgConnection::establish(url.as_str()).unwrap();
        conn.run_pending_migrations(MIGRATIONS).unwrap();

        Some(Self {
            admin_url,
            name,
            url: url.to_string(),
        })
    }

    pub fn pool(&self) -> DBPool {
        Pool::builder(AsyncDieselConnectionManager::new(&self.url))
            .build()
            .unwrap()
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        if let Ok(mut conn) = PgConnection::establish(&self.admin_url) {
            _ = diesel::sql_query(format!("DROP DATABASE {} WITH (FORCE)", self.name))
                .execute(&mut conn);
        }
    }
}
