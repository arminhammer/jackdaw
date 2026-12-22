//! The pool controller: for each [`WorkflowTemplate`] it keeps a Deployment of workers whose size follows the runs
//! waiting for the template's workflow, down to `minReplicas` (zero) when nothing has run for a while.
//!
//! A run is still a row in the store that one worker holds under a lease. The controller only decides how many workers
//! exist. It also reads the input schema of the workflow from a live worker and keeps it in the template's status,
//! because runs are validated against it while the pool is at zero.

use crate::template::{PoolSpec, WorkflowTemplate, WorkflowTemplateStatus};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use jackdaw::api::WorkflowId;
use jackdaw::server::Control;
use k8s_openapi::api::apps::v1::{Deployment, DeploymentSpec};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, EnvVar, EnvVarSource, PodSecurityContext, PodSpec, PodTemplateSpec,
    SeccompProfile, SecretKeySelector, SecurityContext,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use kube::api::{Patch, PatchParams};
use kube::runtime::controller::{Action, Controller};
use kube::runtime::watcher;
use kube::{Api, Client, Resource, ResourceExt};
use serde_json::json;
use std::backtrace::Backtrace;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// The field manager under which the controller applies Deployments.
const MANAGER: &str = "jackdaw-operator";
/// How often the controller looks at each template again: the demand lives in the store, not in the cluster.
const POLL: Duration = Duration::from_secs(5);
/// How long it waits after a failure.
const RETRY: Duration = Duration::from_secs(15);
/// `lastActiveTime` is rewritten at most this often, so that a busy pool does not write its status all the time.
const ACTIVE_GRANULARITY: Duration = Duration::from_secs(60);
/// The suffix of a pool's Deployment, and so what a template's name leaves room for.
const SUFFIX: &str = "-pool";
const NAME_LIMIT: usize = 63;
/// A worker is given this long to give up its leases after `SIGTERM`.
const TERMINATION_GRACE_SECONDS: i64 = 30;

/// The runs waiting for, and being run by, a template's workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Demand {
    /// Runs a worker can claim now.
    pub pending: u64,
    /// Runs a worker holds. A run that waits for a timer or a signal is parked after a while (when the workers
    /// ask for it) and stops counting here.
    pub running: u64,
    /// Runs that wait for a timer or a signal with no worker holding them. They need no worker until woken.
    pub parked: u64,
    /// Whether a parked run's timer is due within the startup lead: a worker is needed for it.
    pub waking: bool,
}

/// Whether the first timer of the parked runs is due within `lead` of `now` (or is overdue).
#[must_use]
pub fn is_waking(next_wake: Option<DateTime<Utc>>, now: DateTime<Utc>, lead: Duration) -> bool {
    next_wake.is_some_and(|due| {
        chrono::Duration::from_std(lead)
            .ok()
            .and_then(|lead| now.checked_add_signed(lead))
            .is_some_and(|horizon| due <= horizon)
    })
}

/// How many workers a pool should have.
///
/// - At least `minReplicas` and at most `maxReplicas`.
/// - At least one while the workflow's schema is unknown, because only a worker can tell it.
/// - Enough that each holds `runsPerReplica` runs, while runs are active.
/// - **Never fewer than `current` while any run is active**: Kubernetes chooses which pod of a Deployment to stop, and it
///   could be one in the middle of a run.
/// - Down to the floor only after `idle_for` reaches `idleTimeoutSeconds`.
#[must_use]
pub fn desired_replicas(
    spec: &PoolSpec,
    demand: Demand,
    current: u32,
    idle_for: Duration,
    schema_known: bool,
) -> u32 {
    let max = spec.max_replicas;
    let floor = spec.min_replicas.max(u32::from(!schema_known)).min(max);
    // A parked run whose timer is nearly due needs a worker, but counts as one run: the worker finds the rest.
    let active = demand
        .pending
        .saturating_add(demand.running)
        .max(u64::from(demand.waking));
    if active > 0 {
        let per = u64::from(spec.runs_per_replica.max(1));
        let needed = u32::try_from(active.div_ceil(per)).unwrap_or(u32::MAX);
        return needed.max(current).max(floor).min(max);
    }
    if idle_for >= Duration::from_secs(spec.idle_timeout_seconds) {
        floor
    } else {
        current.max(floor).min(max)
    }
}

/// What is wrong with a template, if anything.
///
/// # Errors
///
/// A description of the first problem found.
pub fn check(template: &WorkflowTemplate) -> Result<WorkflowId, String> {
    let spec = &template.spec;
    let Some((namespace, name)) = spec.workflow.split_once('/') else {
        return Err("spec.workflow must be `namespace/name`".to_string());
    };
    if namespace.is_empty() || name.is_empty() {
        return Err("spec.workflow must be `namespace/name`".to_string());
    }
    if spec.version.is_empty() {
        return Err("spec.version is required".to_string());
    }
    if spec.pool.image.is_empty() {
        return Err("spec.pool.image is required".to_string());
    }
    if spec.pool.min_replicas > spec.pool.max_replicas {
        return Err("spec.pool.minReplicas is above maxReplicas".to_string());
    }
    if spec.pool.runs_per_replica == 0 {
        return Err("spec.pool.runsPerReplica must be at least 1".to_string());
    }
    if deployment_name(&template.name_any()).len() > NAME_LIMIT {
        return Err(format!(
            "the template's name is too long: its Deployment `<name>{SUFFIX}` must fit {NAME_LIMIT} characters"
        ));
    }
    Ok(WorkflowId::new(namespace, name, spec.version.clone()))
}

/// The name of a template's Deployment.
#[must_use]
pub fn deployment_name(template: &str) -> String {
    format!("{template}{SUFFIX}")
}

/// Where workers find the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseSecret {
    /// The Secret that holds the database URL, in the template's namespace.
    pub name: String,
    /// The key of the URL in it.
    pub key: String,
}

/// The Pod of a worker, or of a task attempt: the pool's image and entrypoint, the database URL from the Secret, and
/// `env`. Both run as non-root with a read-only root file system and no Kubernetes API token.
#[must_use]
pub fn pod_spec(pool: &PoolSpec, database: &DatabaseSecret, mut env: Vec<EnvVar>) -> PodSpec {
    env.insert(
        0,
        EnvVar {
            name: "DATABASE_URL".to_string(),
            value_from: Some(EnvVarSource {
                secret_key_ref: Some(SecretKeySelector {
                    name: database.name.clone(),
                    key: database.key.clone(),
                    optional: Some(false),
                }),
                ..EnvVarSource::default()
            }),
            ..EnvVar::default()
        },
    );
    PodSpec {
        service_account_name: pool.service_account_name.clone(),
        automount_service_account_token: Some(false),
        termination_grace_period_seconds: Some(TERMINATION_GRACE_SECONDS),
        security_context: Some(PodSecurityContext {
            run_as_non_root: Some(true),
            run_as_user: Some(65532),
            run_as_group: Some(65532),
            seccomp_profile: Some(SeccompProfile {
                type_: "RuntimeDefault".to_string(),
                ..SeccompProfile::default()
            }),
            ..PodSecurityContext::default()
        }),
        containers: vec![Container {
            name: "worker".to_string(),
            image: Some(pool.image.clone()),
            command: pool.command.clone(),
            args: pool.args.clone(),
            resources: pool.resources.clone(),
            env: Some(env),
            security_context: Some(SecurityContext {
                allow_privilege_escalation: Some(false),
                read_only_root_filesystem: Some(true),
                capabilities: Some(Capabilities {
                    drop: Some(vec!["ALL".to_string()]),
                    ..Capabilities::default()
                }),
                ..SecurityContext::default()
            }),
            ..Container::default()
        }],
        ..PodSpec::default()
    }
}

/// The Deployment of a template's pool, with `replicas` workers.
#[must_use]
pub fn deployment(
    template: &WorkflowTemplate,
    replicas: u32,
    database: &DatabaseSecret,
) -> Deployment {
    let template_name = template.name_any();
    let pool = &template.spec.pool;
    let selector: BTreeMap<String, String> = BTreeMap::from([
        (
            "app.kubernetes.io/name".to_string(),
            "jackdaw-worker".to_string(),
        ),
        ("jackdaw.dev/template".to_string(), template_name.clone()),
    ]);
    let mut labels = selector.clone();
    labels.insert(
        "app.kubernetes.io/managed-by".to_string(),
        MANAGER.to_string(),
    );
    let mut pod_labels = pool.pod_labels.clone();
    pod_labels.extend(selector.clone());
    Deployment {
        metadata: ObjectMeta {
            name: Some(deployment_name(&template_name)),
            namespace: template.namespace(),
            labels: Some(labels),
            owner_references: template.controller_owner_ref(&()).map(|owner| vec![owner]),
            ..ObjectMeta::default()
        },
        spec: Some(DeploymentSpec {
            replicas: Some(i32::try_from(replicas).unwrap_or(i32::MAX)),
            selector: LabelSelector {
                match_labels: Some(selector),
                ..LabelSelector::default()
            },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(pod_labels),
                    ..ObjectMeta::default()
                }),
                spec: Some(pod_spec(
                    pool,
                    database,
                    vec![EnvVar {
                        name: "JACKDAW_REMOTE".to_string(),
                        value: Some("kubernetes".to_string()),
                        ..EnvVar::default()
                    }],
                )),
            },
            ..DeploymentSpec::default()
        }),
        ..Deployment::default()
    }
}

/// How long the workflow has had nothing to do, from the time it was last active.
#[must_use]
pub fn idle_for(last_active: Option<&str>, now: DateTime<Utc>) -> Duration {
    last_active
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .and_then(|at| now.signed_duration_since(at).to_std().ok())
        .unwrap_or(Duration::ZERO)
}

/// Whether `lastActiveTime` should be written: never written, or old enough to be worth rewriting.
#[must_use]
pub fn refresh_last_active(last_active: Option<&str>, now: DateTime<Utc>) -> bool {
    last_active.is_none() || idle_for(last_active, now) >= ACTIVE_GRANULARITY
}

/// Why a template could not be reconciled.
#[derive(Debug)]
pub struct PoolError {
    message: String,
    source: Option<Box<dyn Error + Send + Sync + 'static>>,
    backtrace: Backtrace,
}

impl PoolError {
    fn new(message: impl Into<String>, source: impl Error + Send + Sync + 'static) -> Self {
        Self {
            message: message.into(),
            source: Some(Box::new(source)),
            backtrace: Backtrace::capture(),
        }
    }

    /// Where it was captured.
    #[must_use]
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for PoolError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| -> &(dyn Error + 'static) { source })
    }
}

struct Context {
    client: Client,
    control: Arc<dyn Control>,
    database: DatabaseSecret,
}

/// What the runs of `workflow` need, and when the first parked one's timer is due.
async fn demand(
    control: &dyn Control,
    workflow: &WorkflowId,
    now: DateTime<Utc>,
    lead: Duration,
) -> Result<(Demand, Option<DateTime<Utc>>), PoolError> {
    let found = control
        .demand(workflow)
        .await
        .map_err(|e| PoolError::new("cannot read what the runs of the store need", e))?;
    let demand = Demand {
        pending: found.ready,
        running: found.held,
        parked: found.parked,
        waking: is_waking(found.next_wake, now, lead),
    };
    Ok((demand, found.next_wake))
}

/// The input schema (as text) that a live worker publishes for `workflow`.
async fn live_schema(
    control: &dyn Control,
    workflow: &WorkflowId,
) -> Result<Option<String>, PoolError> {
    let catalog = control
        .workflows()
        .await
        .map_err(|e| PoolError::new("cannot read the workflows that workers register", e))?;
    Ok(catalog
        .into_iter()
        .find(|entry| entry.description.id == *workflow)
        .and_then(|entry| serde_json::to_string(&entry.description.input_schema).ok()))
}

async fn set_status(
    api: &Api<WorkflowTemplate>,
    name: &str,
    status: &WorkflowTemplateStatus,
) -> Result<(), PoolError> {
    let patch = Patch::Merge(json!({ "status": status }));
    api.patch_status(name, &PatchParams::default(), &patch)
        .await
        .map_err(|e| PoolError::new(format!("cannot write the status of {name}"), e))?;
    Ok(())
}

/// What the controller knows about a pool when it explains it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolState {
    /// The replicas the controller asked for.
    pub desired: u32,
    /// The replicas that are ready.
    pub ready: u32,
    /// The runs of the template's workflow.
    pub demand: Demand,
    /// Whether the workflow's input schema is known.
    pub schema_known: bool,
    /// When the first parked run with a timer is due.
    pub next_wake: Option<DateTime<Utc>>,
}

/// Why a pool is the size it is, when that is not obvious. `None` for a pool that is simply doing its work.
///
/// The text is the same on every pass for the same situation, so the status is not rewritten for it.
#[must_use]
pub fn explain(spec: &PoolSpec, state: &PoolState) -> Option<String> {
    let active = state.demand.pending.saturating_add(state.demand.running) > 0;
    let said = if spec.max_replicas == 0 {
        "maxReplicas is 0: no worker will start".to_string()
    } else if !state.schema_known {
        "waiting for a worker to publish the input schema".to_string()
    } else if state.ready < state.desired {
        format!(
            "starting workers: {} of {} ready",
            state.ready, state.desired
        )
    } else if !active && state.demand.waking {
        let due = state
            .next_wake
            .map(|due| due.to_rfc3339())
            .unwrap_or_default();
        format!("warm for the timer due at {due}")
    } else if !active && state.desired == 0 {
        scaled_to_zero(state)
    } else if !active && state.desired > spec.min_replicas {
        "idle: scaling down after the idle timeout".to_string()
    } else {
        return None;
    };
    Some(said)
}

fn scaled_to_zero(state: &PoolState) -> String {
    let parked = state.demand.parked;
    if parked == 0 {
        return "scaled to zero: no pending or running runs".to_string();
    }
    let runs = if parked == 1 {
        "1 run waits".to_string()
    } else {
        format!("{parked} runs wait")
    };
    match state.next_wake {
        Some(due) => format!(
            "scaled to zero: {runs}; the next timer is due at {}",
            due.to_rfc3339()
        ),
        None => format!("scaled to zero: {runs} for a signal"),
    }
}

async fn reconcile(
    template: Arc<WorkflowTemplate>,
    ctx: Arc<Context>,
) -> Result<Action, PoolError> {
    let name = template.name_any();
    let Some(namespace) = template.namespace() else {
        return Ok(Action::await_change());
    };
    let templates = Api::<WorkflowTemplate>::namespaced(ctx.client.clone(), &namespace);
    let old = template.status.clone().unwrap_or_default();
    let workflow = match check(&template) {
        Ok(workflow) => workflow,
        Err(message) => {
            if old.message.as_deref() != Some(message.as_str()) {
                let status = WorkflowTemplateStatus {
                    message: Some(message),
                    ..old
                };
                set_status(&templates, &name, &status).await?;
            }
            return Ok(Action::requeue(RETRY));
        }
    };

    let deployments = Api::<Deployment>::namespaced(ctx.client.clone(), &namespace);
    let current_deployment = deployments
        .get_opt(&deployment_name(&name))
        .await
        .map_err(|e| PoolError::new(format!("cannot read the Deployment of {name}"), e))?;
    let current = current_deployment
        .as_ref()
        .and_then(|found| found.spec.as_ref())
        .and_then(|spec| spec.replicas)
        .and_then(|replicas| u32::try_from(replicas).ok())
        .unwrap_or(0);
    let ready = current_deployment
        .as_ref()
        .and_then(|found| found.status.as_ref())
        .and_then(|status| status.ready_replicas)
        .and_then(|replicas| u32::try_from(replicas).ok())
        .unwrap_or(0);

    let now = Utc::now();
    let lead = Duration::from_secs(template.spec.pool.startup_lead_seconds);
    let (demand, next_wake) = demand(ctx.control.as_ref(), &workflow, now, lead).await?;
    let schema = match live_schema(ctx.control.as_ref(), &workflow).await? {
        Some(fresh) => Some(fresh),
        None => old.input_schema.clone(),
    };
    let active = demand.pending > 0 || demand.running > 0 || demand.waking;
    let desired = desired_replicas(
        &template.spec.pool,
        demand,
        current,
        idle_for(old.last_active_time.as_deref(), now),
        schema.is_some(),
    );

    let wanted = deployment(&template, desired, &ctx.database);
    deployments
        .patch(
            &deployment_name(&name),
            &PatchParams::apply(MANAGER).force(),
            &Patch::Apply(&wanted),
        )
        .await
        .map_err(|e| PoolError::new(format!("cannot apply the Deployment of {name}"), e))?;

    let last_active_time = if active && refresh_last_active(old.last_active_time.as_deref(), now) {
        Some(now.to_rfc3339())
    } else {
        old.last_active_time
            .clone()
            .or_else(|| Some(now.to_rfc3339()))
    };
    let schema_known = schema.is_some();
    let status = WorkflowTemplateStatus {
        desired_replicas: desired,
        ready_replicas: ready,
        schema_known,
        input_schema: schema,
        last_active_time,
        next_wake_time: next_wake.map(|due| due.to_rfc3339()),
        message: explain(
            &template.spec.pool,
            &PoolState {
                desired,
                ready,
                demand,
                schema_known,
                next_wake,
            },
        ),
    };
    if template.status.as_ref() != Some(&status) {
        set_status(&templates, &name, &status).await?;
    }
    Ok(Action::requeue(POLL))
}

fn failed(_template: Arc<WorkflowTemplate>, error: &PoolError, _ctx: Arc<Context>) -> Action {
    tracing::warn!(%error, "reconciling a WorkflowTemplate failed");
    Action::requeue(RETRY)
}

/// Runs the controller for the templates of one namespace, until the future is dropped.
pub async fn run(
    client: Client,
    control: Arc<dyn Control>,
    namespace: &str,
    database: DatabaseSecret,
) {
    let templates = Api::<WorkflowTemplate>::namespaced(client.clone(), namespace);
    let deployments = Api::<Deployment>::namespaced(client.clone(), namespace);
    let context = Arc::new(Context {
        client,
        control,
        database,
    });
    tracing::info!(%namespace, "reconciling WorkflowTemplates");
    Controller::new(templates, watcher::Config::default())
        .owns(deployments, watcher::Config::default())
        .run(reconcile, failed, context)
        .for_each(|outcome| async move {
            if let Err(error) = outcome {
                tracing::warn!(%error, "the pool controller reported an error");
            }
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::template::WorkflowTemplateSpec;

    fn pool(min: u32, max: u32) -> PoolSpec {
        PoolSpec {
            image: "registry/worker:1".to_string(),
            min_replicas: min,
            max_replicas: max,
            runs_per_replica: 10,
            idle_timeout_seconds: 300,
            startup_lead_seconds: 30,
            command: None,
            args: None,
            resources: None,
            service_account_name: None,
            pod_labels: BTreeMap::new(),
        }
    }

    fn demand_of(pending: u64, running: u64) -> Demand {
        Demand {
            pending,
            running,
            parked: 0,
            waking: false,
        }
    }

    fn at(time: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(time)
            .unwrap()
            .with_timezone(&Utc)
    }

    const IDLE: Duration = Duration::from_secs(301);
    const BUSY: Duration = Duration::ZERO;

    fn state(desired: u32, ready: u32, demand: Demand, schema_known: bool) -> PoolState {
        PoolState {
            desired,
            ready,
            demand,
            schema_known,
            next_wake: None,
        }
    }

    #[test]
    fn parked_runs_do_not_keep_a_pool_up() {
        let parked = Demand {
            parked: 5,
            ..demand_of(0, 0)
        };
        assert_eq!(desired_replicas(&pool(0, 5), parked, 2, IDLE, true), 0);
        // Before the idle timeout the size is held, as for any idle pool.
        assert_eq!(desired_replicas(&pool(0, 5), parked, 2, BUSY, true), 2);
    }

    #[test]
    fn a_timer_due_soon_starts_a_worker_at_zero() {
        let waking = Demand {
            parked: 3,
            waking: true,
            ..demand_of(0, 0)
        };
        assert_eq!(desired_replicas(&pool(0, 5), waking, 0, IDLE, true), 1);
        // Never above what the runs need: pending runs size the pool as before.
        let busy = Demand {
            waking: true,
            ..demand_of(25, 0)
        };
        assert_eq!(desired_replicas(&pool(0, 5), busy, 0, BUSY, true), 3);
    }

    #[test]
    fn a_timer_is_due_soon_within_the_startup_lead() {
        let now = at("2026-12-19T10:00:00Z");
        let lead = Duration::from_secs(30);
        assert!(is_waking(Some(at("2026-12-19T10:00:30Z")), now, lead));
        assert!(is_waking(Some(at("2026-12-19T09:59:00Z")), now, lead));
        assert!(!is_waking(Some(at("2026-12-19T10:00:31Z")), now, lead));
        assert!(!is_waking(None, now, lead));
    }

    #[test]
    fn a_pool_at_zero_with_parked_runs_says_what_they_wait_for() {
        let mut state = state(
            0,
            0,
            Demand {
                parked: 3,
                ..demand_of(0, 0)
            },
            true,
        );
        assert_eq!(
            explain(&pool(0, 5), &state).as_deref(),
            Some("scaled to zero: 3 runs wait for a signal")
        );
        state.next_wake = Some(at("2026-12-19T10:00:00Z"));
        assert_eq!(
            explain(&pool(0, 5), &state).as_deref(),
            Some("scaled to zero: 3 runs wait; the next timer is due at 2026-12-19T10:00:00+00:00")
        );
    }

    #[test]
    fn a_pool_starting_for_a_timer_says_so() {
        let mut state = state(
            1,
            0,
            Demand {
                parked: 1,
                waking: true,
                ..demand_of(0, 0)
            },
            true,
        );
        state.next_wake = Some(at("2026-12-19T10:00:00Z"));
        assert_eq!(
            explain(&pool(0, 5), &state).as_deref(),
            Some("starting workers: 0 of 1 ready")
        );
        state.ready = 1;
        assert_eq!(
            explain(&pool(0, 5), &state).as_deref(),
            Some("warm for the timer due at 2026-12-19T10:00:00+00:00")
        );
    }

    #[test]
    fn the_startup_lead_defaults_to_half_a_minute() {
        let spec: PoolSpec = serde_json::from_value(serde_json::json!({"image": "x"})).unwrap();
        assert_eq!(spec.startup_lead_seconds, 30);
    }

    #[test]
    fn a_status_without_a_wake_time_clears_the_old_one_in_a_merge_patch() {
        let patch = serde_json::json!({"status": WorkflowTemplateStatus::default()});
        assert!(
            patch["status"]
                .as_object()
                .unwrap()
                .contains_key("nextWakeTime")
        );
        assert_eq!(patch["status"]["nextWakeTime"], serde_json::Value::Null);
    }

    #[test]
    fn a_pool_at_zero_says_it_is_idle() {
        let said = explain(&pool(0, 5), &state(0, 0, demand_of(0, 0), true));
        assert_eq!(
            said.as_deref(),
            Some("scaled to zero: no pending or running runs")
        );
    }

    #[test]
    fn a_pool_at_its_floor_has_nothing_to_say() {
        assert_eq!(
            explain(&pool(1, 5), &state(1, 1, demand_of(0, 0), true)),
            None
        );
    }

    #[test]
    fn an_idle_pool_still_up_says_it_is_waiting_for_the_timeout() {
        let said = explain(&pool(0, 5), &state(2, 2, demand_of(0, 0), true));
        assert_eq!(
            said.as_deref(),
            Some("idle: scaling down after the idle timeout")
        );
    }

    #[test]
    fn a_pool_learning_its_schema_says_so() {
        let said = explain(&pool(0, 5), &state(1, 1, demand_of(0, 0), false));
        assert_eq!(
            said.as_deref(),
            Some("waiting for a worker to publish the input schema")
        );
    }

    #[test]
    fn a_pool_starting_workers_says_how_many_are_ready() {
        let said = explain(&pool(0, 5), &state(3, 1, demand_of(4, 0), true));
        assert_eq!(said.as_deref(), Some("starting workers: 1 of 3 ready"));
    }

    #[test]
    fn a_busy_pool_with_all_workers_ready_has_nothing_to_say() {
        assert_eq!(
            explain(&pool(0, 5), &state(3, 3, demand_of(2, 20), true)),
            None
        );
    }

    #[test]
    fn a_pool_that_may_not_have_workers_says_so() {
        let said = explain(&pool(0, 0), &state(0, 0, demand_of(1, 0), true));
        assert_eq!(
            said.as_deref(),
            Some("maxReplicas is 0: no worker will start")
        );
    }

    #[test]
    fn a_pool_with_no_runs_stays_at_zero() {
        assert_eq!(
            desired_replicas(&pool(0, 5), demand_of(0, 0), 0, BUSY, true),
            0
        );
    }

    #[test]
    fn a_pending_run_starts_one_worker() {
        assert_eq!(
            desired_replicas(&pool(0, 5), demand_of(1, 0), 0, BUSY, true),
            1
        );
    }

    #[test]
    fn workers_follow_runs_per_replica_rounded_up() {
        assert_eq!(
            desired_replicas(&pool(0, 5), demand_of(10, 1), 0, BUSY, true),
            2
        );
        assert_eq!(
            desired_replicas(&pool(0, 5), demand_of(10, 0), 0, BUSY, true),
            1
        );
    }

    #[test]
    fn workers_never_exceed_the_maximum() {
        assert_eq!(
            desired_replicas(&pool(0, 3), demand_of(1000, 0), 0, BUSY, true),
            3
        );
    }

    #[test]
    fn workers_never_drop_below_the_minimum() {
        assert_eq!(
            desired_replicas(&pool(2, 5), demand_of(0, 0), 0, IDLE, true),
            2
        );
    }

    #[test]
    fn an_unknown_schema_keeps_one_worker_to_learn_it() {
        assert_eq!(
            desired_replicas(&pool(0, 5), demand_of(0, 0), 0, IDLE, false),
            1
        );
    }

    #[test]
    fn an_idle_pool_waits_for_the_timeout_before_scaling_down() {
        let before = Duration::from_secs(299);
        assert_eq!(
            desired_replicas(&pool(0, 5), demand_of(0, 0), 3, before, true),
            3
        );
        assert_eq!(
            desired_replicas(&pool(0, 5), demand_of(0, 0), 3, IDLE, true),
            0
        );
    }

    #[test]
    fn a_pool_does_not_shrink_while_runs_are_active() {
        // Three workers, one run left: stopping two could stop the one that holds it.
        assert_eq!(
            desired_replicas(&pool(0, 5), demand_of(0, 1), 3, BUSY, true),
            3
        );
        assert_eq!(
            desired_replicas(&pool(0, 5), demand_of(0, 1), 3, IDLE, true),
            3
        );
    }

    #[test]
    fn lowering_the_maximum_shrinks_the_pool_to_it() {
        assert_eq!(
            desired_replicas(&pool(0, 2), demand_of(0, 1), 4, BUSY, true),
            2
        );
    }

    #[test]
    fn a_maximum_of_zero_means_no_workers_even_to_learn_the_schema() {
        assert_eq!(
            desired_replicas(&pool(0, 0), demand_of(5, 0), 0, BUSY, false),
            0
        );
    }

    #[test]
    fn a_runs_per_replica_of_zero_counts_as_one() {
        let mut spec = pool(0, 5);
        spec.runs_per_replica = 0;
        assert_eq!(desired_replicas(&spec, demand_of(3, 0), 0, BUSY, true), 3);
    }

    #[test]
    fn a_huge_demand_does_not_overflow() {
        assert_eq!(
            desired_replicas(&pool(0, 7), demand_of(u64::MAX, u64::MAX), 0, BUSY, true),
            7
        );
    }

    fn template(name: &str, workflow: &str, version: &str, pool: PoolSpec) -> WorkflowTemplate {
        let mut template = WorkflowTemplate::new(
            name,
            WorkflowTemplateSpec {
                workflow: workflow.to_string(),
                version: version.to_string(),
                pool,
            },
        );
        template.metadata.namespace = Some("shop".to_string());
        template.metadata.uid = Some("uid-1".to_string());
        template
    }

    #[test]
    fn a_valid_template_names_its_workflow() {
        let found = check(&template("order", "shop/order", "1", pool(0, 5)));
        assert_eq!(found, Ok(WorkflowId::new("shop", "order", "1")));
    }

    #[test]
    fn a_template_is_checked_for_each_mistake() {
        let bad = |workflow: &str, version: &str, spec: PoolSpec| {
            check(&template("order", workflow, version, spec)).unwrap_err()
        };
        assert!(bad("order", "1", pool(0, 5)).contains("namespace/name"));
        assert!(bad("/order", "1", pool(0, 5)).contains("namespace/name"));
        assert!(bad("shop/order", "", pool(0, 5)).contains("version"));
        assert!(bad("shop/order", "1", pool(6, 5)).contains("minReplicas"));
        let mut imageless = pool(0, 5);
        imageless.image.clear();
        assert!(bad("shop/order", "1", imageless).contains("image"));
        let mut empty = pool(0, 5);
        empty.runs_per_replica = 0;
        assert!(bad("shop/order", "1", empty).contains("runsPerReplica"));
    }

    #[test]
    fn a_name_too_long_for_its_deployment_is_refused() {
        let long = "a".repeat(59);
        let error = check(&template(&long, "shop/order", "1", pool(0, 5))).unwrap_err();
        assert!(error.contains("too long"));
        let fits = "a".repeat(58);
        assert!(check(&template(&fits, "shop/order", "1", pool(0, 5))).is_ok());
    }

    #[test]
    fn the_deployment_is_owned_by_the_template_and_reads_the_database_secret() {
        let secret = DatabaseSecret {
            name: "jackdaw-database".to_string(),
            key: "url".to_string(),
        };
        let found = deployment(
            &template("order", "shop/order", "1", pool(0, 5)),
            3,
            &secret,
        );
        assert_eq!(found.metadata.name.as_deref(), Some("order-pool"));
        assert_eq!(found.metadata.namespace.as_deref(), Some("shop"));
        let owner = found.metadata.owner_references.unwrap();
        assert_eq!(owner.len(), 1);
        assert_eq!(owner[0].kind, "WorkflowTemplate");
        assert_eq!(owner[0].controller, Some(true));
        let spec = found.spec.unwrap();
        assert_eq!(spec.replicas, Some(3));
        let pod = spec.template.spec.unwrap();
        let container = &pod.containers[0];
        assert_eq!(container.image.as_deref(), Some("registry/worker:1"));
        let url = container.env.as_ref().unwrap()[0]
            .value_from
            .as_ref()
            .unwrap();
        let reference = url.secret_key_ref.as_ref().unwrap();
        assert_eq!(
            (reference.name.as_str(), reference.key.as_str()),
            ("jackdaw-database", "url")
        );
        assert_eq!(pod.automount_service_account_token, Some(false));
    }

    #[test]
    fn workers_run_the_branches_of_a_fan_out_in_pods_of_their_own() {
        let secret = DatabaseSecret {
            name: "d".to_string(),
            key: "url".to_string(),
        };
        let found = deployment(
            &template("order", "shop/order", "1", pool(0, 5)),
            1,
            &secret,
        );
        let container = &found.spec.unwrap().template.spec.unwrap().containers[0];
        let remote = container
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|e| e.name == "JACKDAW_REMOTE")
            .and_then(|e| e.value.as_deref());
        assert_eq!(remote, Some("kubernetes"));
    }

    #[test]
    fn the_selector_matches_the_pods_labels() {
        let secret = DatabaseSecret {
            name: "d".to_string(),
            key: "url".to_string(),
        };
        let mut spec = pool(0, 5);
        spec.pod_labels
            .insert("team".to_string(), "shop".to_string());
        let found = deployment(&template("order", "shop/order", "1", spec), 1, &secret);
        let spec = found.spec.unwrap();
        let selector = spec.selector.match_labels.unwrap();
        let labels = spec.template.metadata.unwrap().labels.unwrap();
        for (key, value) in &selector {
            assert_eq!(labels.get(key), Some(value));
        }
        assert_eq!(labels.get("team").map(String::as_str), Some("shop"));
    }

    #[test]
    fn a_status_without_a_message_clears_the_old_one_in_a_merge_patch() {
        let status = WorkflowTemplateStatus::default();
        let patch = json!({ "status": status });
        assert_eq!(patch["status"]["message"], serde_json::Value::Null);
        assert!(patch["status"].as_object().unwrap().contains_key("message"));
    }

    #[test]
    fn idle_time_is_measured_from_the_last_activity() {
        let now = DateTime::parse_from_rfc3339("2026-12-19T10:10:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            idle_for(Some("2026-12-19T10:00:00Z"), now),
            Duration::from_secs(600)
        );
        assert_eq!(idle_for(None, now), Duration::ZERO);
        assert_eq!(idle_for(Some("not a time"), now), Duration::ZERO);
        // A time in the future (clock skew) is not idle at all.
        assert_eq!(idle_for(Some("2026-12-19T11:00:00Z"), now), Duration::ZERO);
    }

    #[test]
    fn last_activity_is_rewritten_once_a_minute_at_most() {
        let now = DateTime::parse_from_rfc3339("2026-12-19T10:10:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(refresh_last_active(None, now));
        assert!(!refresh_last_active(Some("2026-12-19T10:09:30Z"), now));
        assert!(refresh_last_active(Some("2026-12-19T10:08:59Z"), now));
    }
}
