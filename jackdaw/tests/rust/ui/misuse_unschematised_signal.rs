// A signal's argument must have a JSON Schema too: the control plane validates it before it reaches the workflow.
use jackdaw::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct Approval {
    pub by: String,
}

#[workflow(namespace = "ui", name = "unschematised-signal", version = "1.0.0")]
pub struct W;

#[workflow_methods]
impl W {
    #[run]
    pub async fn run(_ctx: &mut WorkflowContext<Self>, _: ()) -> WorkflowResult<()> {
        Ok(())
    }

    #[signal]
    fn approve(&mut self, _ctx: &mut SyncWorkflowContext<Self>, _approval: Approval) {}
}

fn main() {}
