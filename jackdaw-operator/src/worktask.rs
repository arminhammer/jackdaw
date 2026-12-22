//! `WorkTask`: one attempt of a task that runs in a Pod of its own.
//!
//! A worker whose engine runs in the `kubernetes` mode (`JACKDAW_REMOTE=kubernetes`, which the pool controller sets) does
//! not run the branches of a fan-out itself. It records each attempt in the store and waits for the answer. This module
//! is what turns an attempt into a Pod:
//!
//! ```text
//! store: task attempt ──► WorkTask ──► Pod (the pool's image, JACKDAW_TASK_ATTEMPT=<id>) ──► answer in the store
//! ```
//!
//! The Pod reads the attempt's input from the store, runs the task and writes the answer, and the worker continues. The
//! `WorkTask` exists exactly while its attempt is wanted: it goes when the attempt is answered or given up on (the step
//! was cancelled or timed out), and the Pod goes with it (it is owned by the `WorkTask`). A Pod that fails without an
//! answer (killed for memory, evicted, a bad image) is answered with a **retryable** failure, so the step's retry policy
//! decides what next. A Pod that is lost is made again, which is why a task runs **at least once**.
//!
//! Workers need no Kubernetes permission for this: the operator reads the store and does the rest.
//!
//! [`plan`] decides what to do from what exists, and has no side effects; [`run`] looks, plans and does it.

use crate::pool::{DatabaseSecret, pod_spec};
use crate::template::WorkflowTemplate;
use jackdaw::persistence::TaskAttempt;
use jackdaw::server::Control;
use k8s_openapi::api::core::v1::{EnvVar, Pod, PodSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::{Api, Client, CustomResource, Resource, ResourceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::time::Duration;

/// How often the operator looks at the store and the cluster.
const SYNC: Duration = Duration::from_secs(1);

/// The label of every Pod this module makes (the Pods are found by it).
const LABEL: &str = "app.kubernetes.io/name";
const LABEL_VALUE: &str = "jackdaw-task";
const MANAGER: &str = "jackdaw-operator";

/// One attempt of a task, as a resource. It is made and removed by the operator; its spec does not change.
#[derive(CustomResource, Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema)]
#[kube(
    group = "jackdaw.dev",
    version = "v1alpha1",
    kind = "WorkTask",
    plural = "worktasks",
    shortname = "wt",
    namespaced,
    status = "WorkTaskStatus",
    printcolumn = r#"{"name":"Task","type":"string","jsonPath":".spec.task"}"#,
    printcolumn = r#"{"name":"Run","type":"string","jsonPath":".spec.run"}"#,
    printcolumn = r#"{"name":"Attempt","type":"integer","jsonPath":".spec.attempt"}"#,
    printcolumn = r#"{"name":"Phase","type":"string","jsonPath":".status.phase"}"#,
    printcolumn = r#"{"name":"Pod","type":"string","jsonPath":".status.podName"}"#
)]
#[serde(rename_all = "camelCase")]
pub struct WorkTaskSpec {
    /// The `WorkflowTemplate` whose pool image runs it.
    pub template: String,
    /// The task, by its registered name.
    pub task: String,
    /// The run (the workflow instance) that asked for it.
    pub run: String,
    /// The attempt number of the step, from 1.
    pub attempt: u32,
}

/// Where an attempt stands.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkTaskStatus {
    /// `Pending` (no Pod yet, or it has not started), `Running`, `Succeeded` or `Failed`.
    #[serde(default)]
    pub phase: String,
    /// The Pod that runs it.
    #[serde(default)]
    pub pod_name: Option<String>,
    /// Why it failed, if it did.
    #[serde(default)]
    pub message: Option<String>,
}

/// What a Pod has come to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodOutcome {
    /// Not started.
    Pending,
    /// Running.
    Running,
    /// Ended with exit code 0.
    Succeeded,
    /// Ended without succeeding, or was evicted, with the reason.
    Failed(String),
}

impl PodOutcome {
    /// The phase a `WorkTask` shows for it.
    #[must_use]
    pub fn phase(&self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Running => "Running",
            Self::Succeeded => "Succeeded",
            Self::Failed(_) => "Failed",
        }
    }
}

/// What `pod` has come to.
#[must_use]
pub fn outcome_of(pod: &Pod) -> PodOutcome {
    let Some(status) = pod.status.as_ref() else {
        return PodOutcome::Pending;
    };
    match status.phase.as_deref() {
        Some("Succeeded") => PodOutcome::Succeeded,
        Some("Failed") => {
            let terminated = status
                .container_statuses
                .iter()
                .flatten()
                .find_map(|c| c.state.as_ref().and_then(|s| s.terminated.as_ref()));
            let reason = match terminated {
                Some(t) => format!(
                    "{} (exit code {})",
                    t.reason.as_deref().unwrap_or("the container ended"),
                    t.exit_code
                ),
                None => status
                    .reason
                    .clone()
                    .or_else(|| status.message.clone())
                    .unwrap_or_else(|| "the Pod failed".to_string()),
            };
            PodOutcome::Failed(reason)
        }
        Some("Running") => PodOutcome::Running,
        _ => {
            // A container that cannot start (a bad image) leaves the Pod pending for good: say so.
            let waiting = status
                .container_statuses
                .iter()
                .flatten()
                .find_map(|c| c.state.as_ref().and_then(|s| s.waiting.as_ref()))
                .and_then(|w| w.reason.clone())
                .filter(|reason| {
                    matches!(
                        reason.as_str(),
                        "ErrImagePull"
                            | "ImagePullBackOff"
                            | "InvalidImageName"
                            | "CreateContainerConfigError"
                    )
                });
            waiting.map_or(PodOutcome::Pending, |reason| {
                PodOutcome::Failed(format!("the container cannot start: {reason}"))
            })
        }
    }
}

/// The `WorkTask` for `attempt`, which `template` runs. Its name is the attempt's id, so making it again is harmless.
#[must_use]
pub fn work_task(template: &WorkflowTemplate, attempt: &TaskAttempt) -> WorkTask {
    let mut task = WorkTask::new(
        &attempt.id,
        WorkTaskSpec {
            template: template.name_any(),
            task: attempt.task.clone(),
            run: attempt.instance_id.clone(),
            attempt: attempt.attempt,
        },
    );
    task.metadata.namespace = template.namespace();
    task.metadata.owner_references = template.controller_owner_ref(&()).map(|owner| vec![owner]);
    task.metadata.labels = Some(BTreeMap::from([
        (LABEL.to_string(), LABEL_VALUE.to_string()),
        ("jackdaw.dev/template".to_string(), template.name_any()),
    ]));
    task.status = Some(WorkTaskStatus {
        phase: "Pending".to_string(),
        ..WorkTaskStatus::default()
    });
    task
}

/// The Pod that runs `task`: the pool's image and entrypoint, started with the id of the attempt.
#[must_use]
pub fn task_pod(template: &WorkflowTemplate, task: &WorkTask, database: &DatabaseSecret) -> Pod {
    let name = task.name_any();
    let mut spec: PodSpec = pod_spec(
        &template.spec.pool,
        database,
        vec![EnvVar {
            name: "JACKDAW_TASK_ATTEMPT".to_string(),
            value: Some(name.clone()),
            ..EnvVar::default()
        }],
    );
    spec.restart_policy = Some("Never".to_string());
    spec.termination_grace_period_seconds = Some(10);
    for container in &mut spec.containers {
        container.name = "task".to_string();
    }
    let mut labels = template.spec.pool.pod_labels.clone();
    labels.extend([
        (LABEL.to_string(), LABEL_VALUE.to_string()),
        ("jackdaw.dev/template".to_string(), template.name_any()),
        ("jackdaw.dev/worktask".to_string(), name.clone()),
    ]);
    Pod {
        metadata: ObjectMeta {
            name: Some(name),
            namespace: task.namespace(),
            labels: Some(labels),
            owner_references: task.controller_owner_ref(&()).map(|owner| vec![owner]),
            ..ObjectMeta::default()
        },
        spec: Some(spec),
        ..Pod::default()
    }
}

/// What exists, for [`plan`].
#[derive(Debug, Clone, Copy)]
pub struct Observed<'a> {
    /// The task attempts in the store.
    pub attempts: &'a [TaskAttempt],
    /// The `WorkTask`s of the namespace.
    pub work_tasks: &'a [WorkTask],
    /// The Pods this module made.
    pub pods: &'a [Pod],
    /// The templates of the namespace.
    pub templates: &'a [WorkflowTemplate],
}

/// One thing to do.
#[derive(Debug, Clone)]
pub enum Step {
    /// Make the `WorkTask` of an attempt.
    CreateWorkTask(Box<WorkTask>),
    /// Make the Pod of a `WorkTask`.
    CreatePod(Box<Pod>),
    /// Remove a `WorkTask`: its attempt is answered or gone. Its Pod goes with it.
    DeleteWorkTask(String),
    /// Answer an attempt with a failure, because nothing can run it.
    Fail {
        /// The attempt.
        attempt: String,
        /// Why.
        message: String,
        /// Whether the step's retry policy may try again.
        retryable: bool,
    },
    /// Show where a `WorkTask` stands.
    SetStatus {
        /// The `WorkTask`.
        name: String,
        /// Its new status.
        status: WorkTaskStatus,
    },
}

fn template_of<'a>(
    templates: &'a [WorkflowTemplate],
    attempt: &TaskAttempt,
) -> Option<&'a WorkflowTemplate> {
    templates.iter().find(|t| {
        t.spec.workflow == attempt.workflow
            && t.spec.version == attempt.version
            && t.metadata.deletion_timestamp.is_none()
    })
}

/// What to do about what exists. Pure: it only reads `observed`.
#[must_use]
pub fn plan(observed: &Observed<'_>, database: &DatabaseSecret) -> Vec<Step> {
    let mut steps = Vec::new();
    // An attempt that waits and has no `WorkTask` yet gets one, or a failure if no template can run it.
    for attempt in observed.attempts.iter().filter(|a| a.reply.is_none()) {
        if observed
            .work_tasks
            .iter()
            .any(|t| t.name_any() == attempt.id)
        {
            continue;
        }
        match template_of(observed.templates, attempt) {
            Some(template) => {
                steps.push(Step::CreateWorkTask(Box::new(work_task(template, attempt))));
            }
            None => steps.push(Step::Fail {
                attempt: attempt.id.clone(),
                message: format!(
                    "no WorkflowTemplate runs workflow {} version {}, so task `{}` has nowhere to run",
                    attempt.workflow, attempt.version, attempt.task
                ),
                retryable: false,
            }),
        }
    }
    for task in observed.work_tasks {
        let name = task.name_any();
        if task.metadata.deletion_timestamp.is_some() {
            continue;
        }
        let attempt = observed.attempts.iter().find(|a| a.id == name);
        let Some(attempt) = attempt.filter(|a| a.reply.is_none()) else {
            // Answered, or given up on.
            steps.push(Step::DeleteWorkTask(name));
            continue;
        };
        let Some(template) = observed
            .templates
            .iter()
            .find(|t| t.name_any() == task.spec.template)
        else {
            steps.push(Step::Fail {
                attempt: attempt.id.clone(),
                message: format!("the WorkflowTemplate {} is gone", task.spec.template),
                retryable: false,
            });
            continue;
        };
        let pod = observed.pods.iter().find(|p| p.name_any() == name);
        let outcome = pod.map(outcome_of);
        let current = task.status.as_ref().map(|s| s.phase.as_str());
        match &outcome {
            None => steps.push(Step::CreatePod(Box::new(task_pod(
                template, task, database,
            )))),
            Some(PodOutcome::Failed(reason)) => {
                steps.push(Step::Fail {
                    attempt: attempt.id.clone(),
                    message: format!("the Pod {name} failed: {reason}"),
                    retryable: true,
                });
                steps.push(Step::SetStatus {
                    name,
                    status: WorkTaskStatus {
                        phase: "Failed".to_string(),
                        pod_name: pod.map(ResourceExt::name_any),
                        message: Some(reason.clone()),
                    },
                });
            }
            Some(PodOutcome::Succeeded) => {
                // It ended well and wrote no answer: the attempt was lost to the Pod, not to the task.
                steps.push(Step::Fail {
                    attempt: attempt.id.clone(),
                    message: format!("the Pod {name} ended without an answer"),
                    retryable: true,
                });
            }
            Some(shown) => {
                if current != Some(shown.phase()) {
                    steps.push(Step::SetStatus {
                        name,
                        status: WorkTaskStatus {
                            phase: shown.phase().to_string(),
                            pod_name: pod.map(ResourceExt::name_any),
                            message: None,
                        },
                    });
                }
            }
        }
    }
    steps
}

/// Does what `steps` say. A step that fails is logged and the rest are done: the next look plans it again.
async fn apply(client: &Client, control: &dyn Control, namespace: &str, steps: Vec<Step>) {
    let tasks = Api::<WorkTask>::namespaced(client.clone(), namespace);
    let pods = Api::<Pod>::namespaced(client.clone(), namespace);
    for step in steps {
        let done = match step {
            Step::CreateWorkTask(task) => {
                created(tasks.create(&PostParams::default(), &task).await)
            }
            Step::CreatePod(pod) => created(pods.create(&PostParams::default(), &pod).await),
            Step::DeleteWorkTask(name) => {
                match tasks.delete(&name, &DeleteParams::background()).await {
                    Ok(_) => Ok(()),
                    Err(kube::Error::Api(response)) if response.code == 404 => Ok(()),
                    Err(error) => Err(error.to_string()),
                }
            }
            Step::Fail {
                attempt,
                message,
                retryable,
            } => control
                .fail_task_attempt(&attempt, &message, retryable)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Step::SetStatus { name, status } => tasks
                .patch_status(
                    &name,
                    &PatchParams::apply(MANAGER).force(),
                    &Patch::Merge(json!({"status": status})),
                )
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
        };
        if let Err(error) = done {
            tracing::warn!(%error, "a step of the WorkTask controller failed; it is planned again");
        }
    }
}

/// A resource that already exists is as good as one just made.
fn created<T>(result: Result<T, kube::Error>) -> Result<(), String> {
    match result {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(response)) if response.code == 409 => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// Looks at the store and the cluster, plans and does it, until the future is dropped.
pub async fn run(
    client: Client,
    control: std::sync::Arc<dyn Control>,
    namespace: &str,
    database: DatabaseSecret,
) {
    let tasks = Api::<WorkTask>::namespaced(client.clone(), namespace);
    let pods = Api::<Pod>::namespaced(client.clone(), namespace);
    let templates = Api::<WorkflowTemplate>::namespaced(client.clone(), namespace);
    let selector = ListParams::default().labels(&format!("{LABEL}={LABEL_VALUE}"));
    tracing::info!(%namespace, "turning task attempts into WorkTasks and Pods");
    loop {
        let looked = async {
            let attempts = control.task_attempts().await.map_err(|e| e.to_string())?;
            let work_tasks = tasks
                .list(&ListParams::default())
                .await
                .map_err(|e| e.to_string())?;
            let pod_list = pods.list(&selector).await.map_err(|e| e.to_string())?;
            let template_list = templates
                .list(&ListParams::default())
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((
                attempts,
                work_tasks.items,
                pod_list.items,
                template_list.items,
            ))
        }
        .await;
        match looked {
            Ok((attempts, work_tasks, pods, templates)) => {
                let steps = plan(
                    &Observed {
                        attempts: &attempts,
                        work_tasks: &work_tasks,
                        pods: &pods,
                        templates: &templates,
                    },
                    &database,
                );
                apply(&client, control.as_ref(), namespace, steps).await;
            }
            Err(error) => tracing::warn!(%error, "the WorkTask controller could not look"),
        }
        tokio::time::sleep(SYNC).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::template::{PoolSpec, WorkflowTemplateSpec};
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateTerminated, ContainerStateWaiting, ContainerStatus, PodStatus,
    };

    fn database() -> DatabaseSecret {
        DatabaseSecret {
            name: "jackdaw-database".to_string(),
            key: "url".to_string(),
        }
    }

    fn template(name: &str, workflow: &str) -> WorkflowTemplate {
        let mut template = WorkflowTemplate::new(
            name,
            WorkflowTemplateSpec {
                workflow: workflow.to_string(),
                version: "1".to_string(),
                pool: PoolSpec {
                    image: "registry/worker:1".to_string(),
                    min_replicas: 0,
                    max_replicas: 3,
                    runs_per_replica: 10,
                    idle_timeout_seconds: 60,
                    startup_lead_seconds: 30,
                    command: None,
                    args: Some(vec!["--flag".to_string()]),
                    resources: None,
                    service_account_name: None,
                    pod_labels: BTreeMap::new(),
                },
            },
        );
        template.metadata.namespace = Some("shop".to_string());
        template.metadata.uid = Some("template-uid".to_string());
        template
    }

    fn attempt(id: &str, workflow: &str) -> TaskAttempt {
        TaskAttempt {
            id: id.to_string(),
            task: "process_shard".to_string(),
            workflow: workflow.to_string(),
            version: "1".to_string(),
            instance_id: "run-1".to_string(),
            attempt: 1,
            idempotency_key: "run-1/3".to_string(),
            input: json!({}),
            reply: None,
            created_at: chrono::DateTime::UNIX_EPOCH,
        }
    }

    fn answered(mut attempt: TaskAttempt) -> TaskAttempt {
        attempt.reply = Some(json!({"ok": {"value": 1}}));
        attempt
    }

    fn pod_in(name: &str, phase: &str) -> Pod {
        Pod {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                namespace: Some("shop".to_string()),
                ..ObjectMeta::default()
            },
            status: Some(PodStatus {
                phase: Some(phase.to_string()),
                ..PodStatus::default()
            }),
            ..Pod::default()
        }
    }

    fn existing(template: &WorkflowTemplate, attempt: &TaskAttempt, phase: &str) -> WorkTask {
        let mut task = work_task(template, attempt);
        task.metadata.uid = Some(format!("uid-{}", attempt.id));
        task.status = Some(WorkTaskStatus {
            phase: phase.to_string(),
            ..WorkTaskStatus::default()
        });
        task
    }

    fn planned(
        attempts: &[TaskAttempt],
        work_tasks: &[WorkTask],
        pods: &[Pod],
        templates: &[WorkflowTemplate],
    ) -> Vec<Step> {
        plan(
            &Observed {
                attempts,
                work_tasks,
                pods,
                templates,
            },
            &database(),
        )
    }

    #[test]
    fn an_attempt_gets_a_work_task_named_after_it_and_owned_by_its_template() {
        let order = template("order", "shop/order");
        let steps = planned(&[attempt("wt-1", "shop/order")], &[], &[], &[order]);
        let [Step::CreateWorkTask(task)] = steps.as_slice() else {
            panic!("{steps:?}");
        };
        assert_eq!(task.name_any(), "wt-1");
        assert_eq!(task.spec.template, "order");
        assert_eq!(task.spec.task, "process_shard");
        assert_eq!(task.spec.run, "run-1");
        let owner = &task.metadata.owner_references.as_ref().unwrap()[0];
        assert_eq!(
            (owner.kind.as_str(), owner.name.as_str()),
            ("WorkflowTemplate", "order")
        );
    }

    #[test]
    fn an_attempt_that_no_template_runs_is_failed_for_good() {
        let steps = planned(
            &[attempt("wt-1", "shop/other")],
            &[],
            &[],
            &[template("order", "shop/order")],
        );
        let [
            Step::Fail {
                attempt,
                message,
                retryable,
            },
        ] = steps.as_slice()
        else {
            panic!("{steps:?}");
        };
        assert_eq!(attempt, "wt-1");
        assert!(message.contains("shop/other"), "{message}");
        assert!(!retryable, "retrying cannot make a template appear");
    }

    #[test]
    fn a_work_task_without_a_pod_gets_one_that_runs_the_attempt() {
        let order = template("order", "shop/order");
        let wanted = attempt("wt-1", "shop/order");
        let task = existing(&order, &wanted, "Pending");
        let steps = planned(&[wanted], &[task], &[], &[order]);
        let [Step::CreatePod(pod)] = steps.as_slice() else {
            panic!("{steps:?}");
        };
        assert_eq!(pod.name_any(), "wt-1");
        let spec = pod.spec.as_ref().unwrap();
        assert_eq!(spec.restart_policy.as_deref(), Some("Never"));
        assert_eq!(spec.automount_service_account_token, Some(false));
        let container = &spec.containers[0];
        assert_eq!(container.image.as_deref(), Some("registry/worker:1"));
        assert_eq!(container.args, Some(vec!["--flag".to_string()]));
        let env: Vec<(&str, Option<&str>)> = container
            .env
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| (e.name.as_str(), e.value.as_deref()))
            .collect();
        assert!(
            env.contains(&("JACKDAW_TASK_ATTEMPT", Some("wt-1"))),
            "{env:?}"
        );
        assert!(env.iter().any(|(name, _)| *name == "DATABASE_URL"));
        assert!(
            !env.iter().any(|(name, _)| *name == "JACKDAW_REMOTE"),
            "the task itself runs in its Pod"
        );
        let owner = &pod.metadata.owner_references.as_ref().unwrap()[0];
        assert_eq!(owner.kind, "WorkTask");
    }

    #[test]
    fn a_running_pod_is_shown_once() {
        let order = template("order", "shop/order");
        let wanted = attempt("wt-1", "shop/order");
        let pending = existing(&order, &wanted, "Pending");
        let running = pod_in("wt-1", "Running");
        let steps = planned(
            std::slice::from_ref(&wanted),
            &[pending],
            std::slice::from_ref(&running),
            std::slice::from_ref(&order),
        );
        let [Step::SetStatus { name, status }] = steps.as_slice() else {
            panic!("{steps:?}");
        };
        assert_eq!((name.as_str(), status.phase.as_str()), ("wt-1", "Running"));
        assert_eq!(status.pod_name.as_deref(), Some("wt-1"));

        let shown = existing(&order, &wanted, "Running");
        assert!(planned(&[wanted], &[shown], &[running], &[order]).is_empty());
    }

    #[test]
    fn a_pod_that_failed_answers_the_attempt_with_a_retryable_failure_and_says_why() {
        let order = template("order", "shop/order");
        let wanted = attempt("wt-1", "shop/order");
        let task = existing(&order, &wanted, "Running");
        let mut pod = pod_in("wt-1", "Failed");
        pod.status.as_mut().unwrap().container_statuses = Some(vec![ContainerStatus {
            name: "task".to_string(),
            state: Some(ContainerState {
                terminated: Some(ContainerStateTerminated {
                    exit_code: 137,
                    reason: Some("OOMKilled".to_string()),
                    ..ContainerStateTerminated::default()
                }),
                ..ContainerState::default()
            }),
            ..ContainerStatus::default()
        }]);
        let steps = planned(&[wanted], &[task], &[pod], &[order]);
        let [
            Step::Fail {
                message, retryable, ..
            },
            Step::SetStatus { status, .. },
        ] = steps.as_slice()
        else {
            panic!("{steps:?}");
        };
        assert!(
            message.contains("OOMKilled") && message.contains("137"),
            "{message}"
        );
        assert!(retryable, "the machine failed, not the task");
        assert_eq!(status.phase, "Failed");
    }

    #[test]
    fn a_pod_that_cannot_pull_its_image_is_a_failure_and_not_a_wait() {
        let mut pod = pod_in("wt-1", "Pending");
        pod.status.as_mut().unwrap().container_statuses = Some(vec![ContainerStatus {
            name: "task".to_string(),
            state: Some(ContainerState {
                waiting: Some(ContainerStateWaiting {
                    reason: Some("ImagePullBackOff".to_string()),
                    ..ContainerStateWaiting::default()
                }),
                ..ContainerState::default()
            }),
            ..ContainerStatus::default()
        }]);
        assert!(
            matches!(outcome_of(&pod), PodOutcome::Failed(reason) if reason.contains("ImagePullBackOff"))
        );
        assert_eq!(outcome_of(&pod_in("x", "Pending")), PodOutcome::Pending);
    }

    #[test]
    fn a_pod_that_ended_well_without_an_answer_is_a_lost_attempt() {
        let order = template("order", "shop/order");
        let wanted = attempt("wt-1", "shop/order");
        let task = existing(&order, &wanted, "Running");
        let steps = planned(&[wanted], &[task], &[pod_in("wt-1", "Succeeded")], &[order]);
        let [
            Step::Fail {
                message, retryable, ..
            },
        ] = steps.as_slice()
        else {
            panic!("{steps:?}");
        };
        assert!(message.contains("without an answer"), "{message}");
        assert!(retryable);
    }

    #[test]
    fn an_answered_attempt_and_a_forgotten_one_take_their_work_task_away() {
        let order = template("order", "shop/order");
        let wanted = attempt("wt-1", "shop/order");
        let task = existing(&order, &wanted, "Running");
        let pod = pod_in("wt-1", "Running");
        let answered_steps = planned(
            &[answered(wanted.clone())],
            std::slice::from_ref(&task),
            std::slice::from_ref(&pod),
            std::slice::from_ref(&order),
        );
        assert!(
            matches!(answered_steps.as_slice(), [Step::DeleteWorkTask(name)] if name == "wt-1")
        );
        // The step was cancelled: the worker removed the attempt.
        let forgotten = planned(&[], &[task], &[pod], &[order]);
        assert!(matches!(forgotten.as_slice(), [Step::DeleteWorkTask(name)] if name == "wt-1"));
    }

    #[test]
    fn nothing_is_done_when_nothing_is_wanted() {
        assert!(planned(&[], &[], &[], &[template("order", "shop/order")]).is_empty());
    }
}
