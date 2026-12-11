//! Every workflow input and every signal or update argument has a JSON Schema, which a control plane validates against.
use jackdaw::api::WorkflowDef;
use jackdaw::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, JsonSchema)]
struct Order {
    id: String,
    /// Defaults to one
    #[serde(default = "one")]
    quantity: u32,
}

fn one() -> u32 {
    1
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Approval {
    by: String,
}

#[workflow(namespace = "tests", name = "schemas", version = "1.0.0")]
struct Schemas;

#[workflow_methods]
impl Schemas {
    #[run]
    async fn run(_ctx: &mut WorkflowContext<Self>, order: Order) -> WorkflowResult<String> {
        Ok(order.id)
    }

    #[signal]
    fn approve(&mut self, _ctx: &mut SyncWorkflowContext<Self>, _approval: Approval) {}
}

#[test]
fn a_workflows_input_schema_names_its_fields_and_what_is_required() {
    let schema = Schemas::input_schema();
    assert_eq!(schema["type"], "object");
    assert!(schema["properties"]["id"].is_object());
    assert!(schema["properties"]["quantity"].is_object());
    let required = schema["required"].as_array().unwrap();
    assert!(required.iter().any(|name| name == "id"));
    assert!(
        !required.iter().any(|name| name == "quantity"),
        "a field with a serde default is not required"
    );
}

#[test]
fn a_signal_handler_carries_the_schema_of_its_argument() {
    let signals = Schemas::signals();
    let approve = signals.iter().find(|s| s.name() == "approve").unwrap();
    assert!(approve.schema()["properties"]["by"].is_object());
}
