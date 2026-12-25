//! BlueNotify server.
//!
//! One process with two threads, each running its own single threaded tokio runtime:
//! - the main thread serves the web API the app talks to ([`web`])
//! - the worker thread reads the Bluesky Jetstream and sends notifications ([`worker`])

use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use tracing_subscriber::filter::{EnvFilter, LevelFilter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;
use url::Url;

mod bluesky;
mod db;
#[cfg(test)]
mod test_support;
mod web;
mod worker;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Read an environment variable, treating an empty value as unset. Docker compose passes
/// variables missing from `.env` as empty strings.
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn env_filter() -> EnvFilter {
    EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy()
}

/// Set up logging. Returns the task that ships logs to Loki, if Loki is configured.
fn init_tracing() -> Result<Option<tracing_loki::BackgroundTask>, Error> {
    let (loki_layer, loki_task) = match env_var("LOKI_URL") {
        Some(loki_url) => {
            let environment = env_var("ENVIRONMENT").unwrap_or("dev".to_string());
            let (layer, task) = tracing_loki::builder()
                .label("environment", environment)?
                .label("service_name", "notifier")?
                .extra_field("pid", format!("{}", std::process::id()))?
                .build_url(Url::parse(&loki_url)?)?;
            (Some(layer.with_filter(env_filter())), Some(task))
        }
        None => (None, None),
    };

    tracing_subscriber::registry()
        .with(loki_layer)
        .with(tracing_subscriber::fmt::layer().with_filter(env_filter()))
        .with(sentry_tracing::layer())
        .init();

    if loki_task.is_none() {
        warn!("LOKI_URL not set, will not send logs to Loki");
    }
    Ok(loki_task)
}

/// Build the runtime for one of our threads and run `future` on it.
fn block_on<F: std::future::Future<Output = Result<(), Error>>>(future: F) -> Result<(), Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future)
}

/// Resolves when the process is asked to stop
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate =
            signal(SignalKind::terminate()).expect("Failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        _ = tokio::signal::ctrl_c().await;
    }
}

fn run() -> Result<(), Error> {
    let loki_task = init_tracing()?;
    db::run_migrations()?;

    let settings_changed = Arc::new(Notify::new());
    let shutdown = CancellationToken::new();

    let worker = {
        let settings_changed = settings_changed.clone();
        let shutdown = shutdown.clone();
        std::thread::Builder::new()
            .name("worker".to_string())
            .spawn(move || {
                // Neither thread is useful alone. However this one ends, even by panicking,
                // stop the other too so the whole process gets restarted.
                let _guard = shutdown.clone().drop_guard();
                block_on(async move {
                    if let Some(loki_task) = loki_task {
                        tokio::spawn(loki_task);
                    }
                    worker::run(settings_changed, shutdown).await
                })
                .inspect_err(|e| error!("Worker thread failed: {:?}", e))
            })?
    };

    let web_result = {
        let _guard = shutdown.clone().drop_guard();
        block_on(async move {
            tokio::spawn({
                let shutdown = shutdown.clone();
                async move {
                    stop_signal().await;
                    info!("Shutting down.");
                    shutdown.cancel();
                }
            });
            web::run(settings_changed, shutdown).await
        })
        .inspect_err(|e| error!("Web thread failed: {:?}", e))
    };

    let worker_result = worker
        .join()
        .unwrap_or_else(|_| Err("Worker thread panicked".into()));
    web_result.and(worker_result)
}

fn main() {
    let result = {
        // Must outlive everything else, pending events are flushed when it's dropped
        let _sentry = env_var("SENTRY_DSN").map(|dsn| {
            sentry::init((
                dsn,
                sentry::ClientOptions {
                    release: sentry::release_name!(),
                    attach_stacktrace: true,
                    ..Default::default()
                },
            ))
        });
        run()
    };

    if let Err(e) = result {
        eprintln!("Shutting down due to error: {:?}", e);
        std::process::exit(1);
    }
}
