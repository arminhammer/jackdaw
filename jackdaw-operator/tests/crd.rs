//! The CRD the chart installs is the one the Rust type describes.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use jackdaw_operator::template::WorkflowTemplate;
use kube::CustomResourceExt;

#[test]
fn the_chart_installs_the_crd_of_the_rust_type() {
    let generated: serde_yaml_ng::Value = serde_yaml_ng::to_value(WorkflowTemplate::crd()).unwrap();
    let installed: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(include_str!("../../chart/crds/workflowtemplate.yaml")).unwrap();
    assert_eq!(
        installed, generated,
        "chart/crds/workflowtemplate.yaml is out of date: run `mise run crd`"
    );
}

#[test]
fn the_chart_installs_the_work_task_crd_of_the_rust_type() {
    use jackdaw_operator::worktask::WorkTask;
    let generated: serde_yaml_ng::Value = serde_yaml_ng::to_value(WorkTask::crd()).unwrap();
    let installed: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(include_str!("../../chart/crds/worktask.yaml")).unwrap();
    assert_eq!(
        installed, generated,
        "chart/crds/worktask.yaml is out of date: run `mise run crd`"
    );
    assert_eq!(WorkTask::crd().spec.names.kind, "WorkTask");
}

#[test]
fn the_crd_is_namespaced_and_has_a_status_subresource() {
    let crd = WorkflowTemplate::crd();
    assert_eq!(crd.spec.group, "jackdaw.dev");
    assert_eq!(crd.spec.scope, "Namespaced");
    let version = &crd.spec.versions[0];
    assert_eq!(version.name, "v1alpha1");
    assert!(version.subresources.as_ref().unwrap().status.is_some());
}
