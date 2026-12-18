//! The `jackdaw-operator` binary: the control plane. It serves the web UI (`/`), the `WorkflowRun` API and jackdaw's
//! own server API (`/v1`, `/mcp`) over a store that workers share. It runs no workflows.
//!
//! `jackdaw-operator [database-url [listen-address]]`. What is not given as an argument comes from the environment:
//!
//! | Variable | Is |
//! |---|---|
//! | `DATABASE_URL` | the store, `postgres://...` or `sqlite:...` (required) |
//! | `JACKDAW_LISTEN` | the address to listen on, `127.0.0.1:8080` unless set |
//! | `JACKDAW_MCP_ALLOWED_HOSTS` | the `Host` names `/mcp` accepts, comma-separated; the loopback names unless set |
//!
//! There is **no authentication or TLS yet**: keep it on loopback.

// Outside tests, refuse arithmetic that can overflow, `as` casts that can cut a value down, and thrown-away errors.
#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::let_underscore_future,
        clippy::let_underscore_must_use,
        clippy::unused_result_ok
    )
)]

use jackdaw::api::{Engine, Postgres, Sqlite};
use std::net::SocketAddr;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let mut args = std::env::args().skip(1);
    let url = args
        .next()
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .ok_or("usage: jackdaw-operator <database-url> [listen-address] (or set DATABASE_URL)")?;
    let listen: SocketAddr = args
        .next()
        .or_else(|| std::env::var("JACKDAW_LISTEN").ok())
        .as_deref()
        .unwrap_or("127.0.0.1:8080")
        .parse()?;
    let mut options = jackdaw::server::Options::default();
    if let Ok(hosts) = std::env::var("JACKDAW_MCP_ALLOWED_HOSTS") {
        options.mcp_allowed_hosts = hosts
            .split(',')
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(String::from)
            .collect();
    }

    let builder = Engine::builder();
    let builder = if url.starts_with("sqlite:") {
        builder.store(Sqlite::connect(&url).await?)
    } else {
        builder.store(Postgres::connect(&url).await?)
    };
    let control = Arc::new(builder.build()?);
    let app = jackdaw::server::router_with(control.clone(), &options)
        .merge(jackdaw::server::ui())
        .merge(jackdaw_operator::api::router(
            control,
            jackdaw_operator::api::Options::default(),
        ));

    if !listen.ip().is_loopback() {
        tracing::warn!(%listen, "serving without authentication on a non-loopback address");
    }
    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(address = %listener.local_addr()?, "listening");
    // Watches are long-lived, so a stop does not wait for them.
    tokio::select! {
        served = axum::serve(listener, app) => served?,
        stopped = stop_requested() => stopped?,
    }
    Ok(())
}

/// Waits for an interrupt, or for the `SIGTERM` a container is stopped with (which a process that is first in its
/// container ignores unless it asks for it).
async fn stop_requested() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            interrupted = tokio::signal::ctrl_c() => interrupted,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
