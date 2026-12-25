//! The server the web UI's end-to-end tests run against (`npm run test:e2e` in `web/`): the JSON API and the UI over an
//! in-memory store, with a worker in the same process whose workflows reach every state a run can be in.
//!
//! ```text
//! cargo run -p jackdaw-operator --example e2e_server -- 127.0.0.1:18099
//! ```
use jackdaw::PersistenceProvider;
use jackdaw::prelude::*;
use jackdaw::providers::persistence::InMemoryPersistence;
use jackdaw_operator::template::{Resolved, StaticTemplates};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(crate = "jackdaw::schemars")]
struct Order {
    /// Above 100, the order waits for an `approve` signal.
    amount: u32,
    /// `declined` fails the order; a card starting `flaky` fails once, then works.
    card: String,
}

/// The cards whose first charge has failed.
#[derive(Default)]
struct Shop(Mutex<HashSet<String>>);

#[tasks]
impl Shop {
    #[task(name = "shop.reserve_stock")]
    async fn reserve_stock(self: Arc<Self>, amount: u32) -> Result<u32, TaskError> {
        Ok(amount)
    }

    #[task(name = "shop.charge_card")]
    async fn charge_card(self: Arc<Self>, card: String) -> Result<String, TaskError> {
        if card == "declined" {
            return Err(TaskError::non_retryable("the card was declined"));
        }
        let first = self
            .0
            .lock()
            .map_err(TaskError::non_retryable)?
            .insert(card.clone());
        if first && card.starts_with("flaky") {
            return Err(TaskError::retryable("the payment gateway timed out"));
        }
        Ok(format!("charged {card}"))
    }
}

#[workflow(namespace = "shop", name = "order", version = "1")]
struct Checkout {
    approved_by: Option<String>,
}

#[workflow_methods]
impl Checkout {
    #[init]
    fn new(_ctx: &WorkflowContextView) -> Self {
        Self { approved_by: None }
    }

    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>, order: Order) -> WorkflowResult<String> {
        ctx.call(Shop::reserve_stock, order.amount).await?;
        let receipt = ctx
            .call(Shop::charge_card, order.card)
            .retry(Retry::constant(Duration::from_millis(200)))
            .await?;
        if order.amount > 100 {
            ctx.wait_condition(|order| order.approved_by.is_some())
                .await?;
        }
        Ok(receipt)
    }

    #[signal]
    fn approve(&mut self, _ctx: &mut SyncWorkflowContext<Self>, by: String) {
        self.approved_by = Some(by);
    }
}

/// Sleeps, so that a run has a timer to show.
#[workflow(namespace = "shop", name = "reminder", version = "1")]
struct Reminder;

#[workflow_methods]
impl Reminder {
    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>, hours: u32) -> WorkflowResult<()> {
        ctx.sleep(Duration::from_secs(u64::from(hours) * 3600))
            .await?;
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listen = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:18099".to_string());
    let store: Arc<dyn PersistenceProvider> = Arc::new(InMemoryPersistence::new());
    let engine = |id: &str| {
        Engine::builder()
            .persistence(Arc::clone(&store))
            .engine_id(id)
            .lease(Duration::from_secs(30))
            .poll_interval(Duration::from_millis(100))
    };
    let worker = engine("e2e-worker")
        .tasks(Shop::default())
        .workflow::<Checkout>()
        .workflow::<Reminder>()
        .build()?;
    let control = engine("e2e-control").build()?;
    // Two templates of the `shop` namespace: one whose pool has published the schema, and one whose pool has not.
    let templates = StaticTemplates::new([
        (
            ("shop".to_string(), "order".to_string()),
            Resolved {
                workflow_namespace: "shop".to_string(),
                workflow_name: "order".to_string(),
                version: "1".to_string(),
                input_schema: Some(serde_json::to_value(jackdaw::schemars::schema_for!(Order))?),
            },
        ),
        (
            ("shop".to_string(), "unlearned".to_string()),
            Resolved {
                workflow_namespace: "shop".to_string(),
                workflow_name: "reminder".to_string(),
                version: "1".to_string(),
                input_schema: None,
            },
        ),
    ]);
    let control = Arc::new(control);
    let app = jackdaw::server::router(control.clone())
        .merge(jackdaw::server::ui())
        .merge(jackdaw_operator::api::router(
            control,
            Arc::new(templates),
            jackdaw_operator::api::Options {
                namespace: "shop".to_string(),
                ..jackdaw_operator::api::Options::default()
            },
        ));
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    tokio::spawn(async move { worker.serve().await });
    axum::serve(listener, app).await?;
    Ok(())
}
