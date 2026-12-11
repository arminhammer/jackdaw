// A workflow's input must have a JSON Schema: this one derives only the serde traits.
use jackdaw::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct Name {
    pub name: String,
}

#[workflow(namespace = "ui", name = "unschematised-input", version = "1.0.0")]
pub struct W;

#[workflow_methods]
impl W {
    #[run]
    pub async fn run(_ctx: &mut WorkflowContext<Self>, input: Name) -> WorkflowResult<String> {
        Ok(input.name)
    }
}

fn main() {}
