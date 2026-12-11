//! The worker the kind test deploys: the program `chart/README.md` shows, with one workflow. Built by
//! `worker.Dockerfile` as an example of the `jackdaw-operator` crate.
use jackdaw::api::Postgres;
use jackdaw::prelude::*;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};

#[workflow(namespace = "shop", name = "order", version = "1")]
struct Order;

#[workflow_methods]
impl Order {
    #[run]
    async fn run(_ctx: &mut WorkflowContext<Self>, n: u32) -> WorkflowResult<u32> {
        Ok(n * 2)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::builder()
        .store(Postgres::connect(&std::env::var("DATABASE_URL")?).await?)
        .lease(Duration::from_secs(30))
        .workflow::<Order>()
        .build()?;
    // Kubernetes stops a pod with SIGTERM.
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        served = engine.serve() => served?,
        _ = terminate.recv() => {}
    }
    // Give up the leases, so that another worker takes the runs over at once.
    engine.shutdown(Duration::from_secs(20)).await;
    Ok(())
}
