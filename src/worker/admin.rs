//! Small internal HTTP server to trigger follow rescans by hand.
//!
//! Kept separate from the web API, as it isn't meant to be reachable from the internet.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{routing::get, Router};
use tracing::{error, info};

use super::follows::{fill_in_missing_follows, rescan_user_follows};
use crate::db::DBPool;
use crate::Error;

async fn rescan_user(
    State(pool): State<DBPool>,
    Path(did): Path<String>,
) -> Result<&'static str, StatusCode> {
    if did.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    rescan_user_follows(did, pool).await;
    Ok("Rescanned user")
}

async fn rescan_missing(State(pool): State<DBPool>) -> &'static str {
    tokio::spawn(async move {
        if let Err(e) = fill_in_missing_follows(pool).await {
            error!("Error filling in missing follows: {:?}", e);
        }
    });
    "Started rescan job."
}

pub async fn serve(address: String, pool: DBPool) -> Result<(), Error> {
    let app = Router::new()
        .route("/", get(|| async { "Jetstream_reader server online." }))
        .route("/rescan/{did}", get(rescan_user))
        .route("/rescan_missing", get(rescan_missing))
        .with_state(pool);
    let listener = tokio::net::TcpListener::bind(&address).await?;
    info!("Admin server listening on {}", address);
    axum::serve(listener, app).await?;
    Ok(())
}
