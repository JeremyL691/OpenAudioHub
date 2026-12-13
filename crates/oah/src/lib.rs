pub mod ai;
pub mod auth;
pub mod chat;
pub mod cli;
pub mod config;
pub mod crypto;
pub mod db;
pub mod error;
pub mod export;
pub mod ids;
pub mod jobs;
pub mod local_folder;
pub mod notify;
pub mod pipeline;
pub mod plaud;
pub mod ratelimit;
pub mod routes;
pub mod storage;
pub mod summary;
pub mod time;
pub mod transcribe;
pub mod web;
pub mod webhooks;
pub mod zip_merge;

use std::sync::Arc;

use axum::Router;
use sqlx::SqlitePool;

pub use config::Config;

/// Shared by every request handler and background worker.
#[derive(Clone)]
pub struct AppState(Arc<Inner>);

pub struct Inner {
    pub config: Config,
    pub storage: storage::Storage,
    pub db: SqlitePool,
    pub limiter: ratelimit::RateLimiter,
    /// Wakes job workers when work is queued.
    pub wakeup: jobs::Wakeup,
    /// Desktop only: the launch code in the window's first URL works once.
    pub desktop_code_used: std::sync::atomic::AtomicBool,
}

impl std::ops::Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl AppState {
    pub fn new(config: Config, db: SqlitePool) -> Self {
        let storage = storage::Storage::new(&config);
        Self(Arc::new(Inner {
            config,
            storage,
            db,
            limiter: ratelimit::RateLimiter::default(),
            wakeup: jobs::Wakeup::default(),
            desktop_code_used: Default::default(),
        }))
    }
}

/// Starts every background worker. Called once by the server binary.
pub fn start_workers(state: &AppState) {
    // A chat answer left running by a previous process has no provider connection any more, so it
    // ends as interrupted and keeps the text it had. Nothing is sent anywhere on startup.
    let orphan = state.clone();
    tokio::spawn(async move {
        match chat::store::interrupt_orphans(&orphan.db, &orphan.config.field_key).await {
            Ok(0) => {}
            Ok(count) => {
                tracing::info!(count, "interrupted chat answers left by a previous process")
            }
            Err(e) => tracing::warn!(error = %e, "could not close interrupted chat answers"),
        }
    });
    tokio::spawn(ai::scheduler::log_metrics());
    transcribe::spawn(state);
    pipeline::spawn(state);
    summary::spawn(state);
    webhooks::spawn(state);
    plaud::spawn(state);
    zip_merge::spawn(state);
    local_folder::spawn(state);
    let startup_media = state.clone();
    tokio::spawn(async move {
        plaud::raw_opus::repair_stored_raw_opus(&startup_media).await;
        export::spawn(&startup_media);
        routes::recordings::backfill_waveforms(&startup_media).await;
    });
}

/// The full HTTP application.
pub fn app(state: AppState) -> Router {
    routes::router()
        .merge(transcribe::router())
        .merge(pipeline::router())
        .merge(summary::router())
        .merge(plaud::router())
        .merge(export::router())
        .merge(zip_merge::router())
        .merge(local_folder::router())
        .merge(chat::routes::router())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::origin_check,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            web::security_headers,
        ))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state)
}
