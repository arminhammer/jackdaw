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
//! | `JACKDAW_TLS_CERT`, `JACKDAW_TLS_KEY` | PEM files of the certificate chain and key; serve HTTPS when both are set (set both or neither) |
//! | `JACKDAW_WORKER_DATABASE_SECRET` | in a cluster: the Secret (of the namespace) that holds the database URL for the worker pools (required) |
//! | `JACKDAW_WORKER_DATABASE_SECRET_KEY` | the key of the URL in that Secret, `url` unless set |
//! | `JACKDAW_NAMESPACE` | the namespace whose `WorkflowTemplate`s and runs are served; the pod's own unless set |
//!
//! In a cluster (the Kubernetes service account is mounted) the server reads `WorkflowTemplate`s and runs a pool
//! controller that creates and scales a Deployment of workers per template. Outside one, no template exists, so no
//! `WorkflowRun` can be created through the Kubernetes API.
//!
//! There is **no authentication yet**: keep it on loopback, or reachable only by those you trust. TLS is optional, and
//! is what the kube-apiserver needs to forward to the `WorkflowRun` API.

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
use jackdaw_operator::pool::DatabaseSecret;
use jackdaw_operator::template::{KubeTemplates, StaticTemplates, Templates};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

/// The cluster the server runs in, and the namespace it serves, if it runs in one.
async fn cluster() -> Result<Option<(kube::Client, String)>, Box<dyn std::error::Error>> {
    let Ok(config) = kube::Config::incluster() else {
        return Ok(None);
    };
    let namespace = std::env::var("JACKDAW_NAMESPACE")
        .ok()
        .filter(|namespace| !namespace.is_empty())
        .unwrap_or_else(|| config.default_namespace.clone());
    Ok(Some((kube::Client::try_from(config)?, namespace)))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    // Several crypto providers are compiled in, so rustls cannot choose one by itself.
    if rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .is_err()
    {
        tracing::debug!("a crypto provider was installed already");
    }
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

    let tls = match (
        std::env::var_os("JACKDAW_TLS_CERT"),
        std::env::var_os("JACKDAW_TLS_KEY"),
    ) {
        (Some(cert), Some(key)) => Some(jackdaw_operator::tls::acceptor(
            Path::new(&cert),
            Path::new(&key),
        )?),
        (None, None) => None,
        _ => return Err("set both JACKDAW_TLS_CERT and JACKDAW_TLS_KEY, or neither".into()),
    };

    let builder = Engine::builder();
    let builder = if url.starts_with("sqlite:") {
        builder.store(Sqlite::connect(&url).await?)
    } else {
        builder.store(Postgres::connect(&url).await?)
    };
    let control = Arc::new(builder.build()?);

    type Served = (
        Arc<dyn Templates>,
        Option<tokio::task::JoinHandle<()>>,
        String,
    );
    let (templates, pool, served): Served = match cluster().await? {
        Some((client, namespace)) => {
            let served = namespace.clone();
            let secret = std::env::var("JACKDAW_WORKER_DATABASE_SECRET")
                .ok()
                .filter(|name| !name.is_empty())
                .ok_or("set JACKDAW_WORKER_DATABASE_SECRET: the workers need the database URL")?;
            let database = DatabaseSecret {
                name: secret,
                key: std::env::var("JACKDAW_WORKER_DATABASE_SECRET_KEY")
                    .ok()
                    .filter(|key| !key.is_empty())
                    .unwrap_or_else(|| "url".to_string()),
            };
            let templates = Arc::new(KubeTemplates::new(client.clone()));
            // The pools, and the Pods that run the attempts of the tasks that leave the workers: one task for both, so
            // that one stop ends both.
            let pool = tokio::spawn({
                let control = control.clone();
                async move {
                    tokio::join!(
                        jackdaw_operator::pool::run(
                            client.clone(),
                            control.clone(),
                            &namespace,
                            database.clone()
                        ),
                        jackdaw_operator::worktask::run(client, control, &namespace, database),
                    );
                }
            });
            (templates, Some(pool), served)
        }
        None => {
            tracing::warn!(
                "not running in a cluster: there are no WorkflowTemplates, so no WorkflowRun can be created through the Kubernetes API"
            );
            let served = std::env::var("JACKDAW_NAMESPACE")
                .ok()
                .filter(|namespace| !namespace.is_empty())
                .unwrap_or_else(|| "default".to_string());
            (Arc::new(StaticTemplates::default()), None, served)
        }
    };

    let app = jackdaw::server::router_with(control.clone(), &options)
        .merge(jackdaw::server::ui())
        .merge(jackdaw_operator::api::router(
            control,
            templates,
            jackdaw_operator::api::Options {
                namespace: served,
                ..jackdaw_operator::api::Options::default()
            },
        ));

    if !listen.ip().is_loopback() {
        tracing::warn!(%listen, "serving without authentication on a non-loopback address");
    }
    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(address = %listener.local_addr()?, tls = tls.is_some(), "listening");
    // Watches are long-lived, so a stop does not wait for them.
    match tls {
        Some(acceptor) => tokio::select! {
            never = jackdaw_operator::tls::serve(listener, acceptor, app) => match never {},
            stopped = stop_requested() => stopped?,
        },
        None => tokio::select! {
            served = axum::serve(listener, app) => served?,
            stopped = stop_requested() => stopped?,
        },
    }
    if let Some(pool) = pool {
        pool.abort();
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
