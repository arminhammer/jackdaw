//! A worker with one workflow, `analytics/pipeline`: two forks and a join over a few seconds of work (see
//! [`pipeline`]). Like `order_worker`, it connects to the store in `DATABASE_URL` and serves runs until Kubernetes stops
//! it.
//!
//! ```text
//! mise run build-pipeline-worker   # a static binary, for the dynamic registry or any Alpine image
//! ```
use jackdaw::api::Postgres;
use jackdaw::prelude::*;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};

mod pipeline;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::builder()
        .store(Postgres::connect(&std::env::var("DATABASE_URL")?).await?)
        .lease(Duration::from_secs(30))
        .park_idle_after(Duration::from_secs(60))
        .task(pipeline::Plan)
        .task(pipeline::FetchReference)
        .task(pipeline::ProcessShard)
        .task(pipeline::Merge)
        .task(pipeline::RenderReport)
        .task(pipeline::IndexResults)
        .task(pipeline::Publish)
        .workflow::<pipeline::Pipeline>()
        .build()?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        served = engine.serve() => served?,
        _ = terminate.recv() => {}
    }
    engine.shutdown(Duration::from_secs(20)).await;
    Ok(())
}
