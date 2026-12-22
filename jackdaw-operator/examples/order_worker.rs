//! A worker with one workflow, `shop/order`, which doubles its input. It is the program `chart/README.md` describes:
//! it connects to the store in `DATABASE_URL`, registers its workflow and serves runs until Kubernetes stops it.
//!
//! ```text
//! mise run build-order-worker   # a static binary, for the dynamic registry or any Alpine image
//! ```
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
        // A run that only waits for a timer or a signal is let go after a minute, so the pool can scale to zero.
        .park_idle_after(Duration::from_secs(60))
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
