//! Prints a CustomResourceDefinition that the chart installs from `chart/crds/`: `WorkflowTemplate` by default, or the
//! one named on the command line (`workflowtemplate` or `worktask`).
//!
//! ```text
//! mise run crd
//! ```
use kube::CustomResourceExt;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let which = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "workflowtemplate".to_string());
    let crd = match which.as_str() {
        "workflowtemplate" => jackdaw_operator::template::WorkflowTemplate::crd(),
        "worktask" => jackdaw_operator::worktask::WorkTask::crd(),
        other => {
            return Err(format!("unknown CRD `{other}`: use workflowtemplate or worktask").into());
        }
    };
    print!("{}", serde_yaml_ng::to_string(&crd)?);
    Ok(())
}
