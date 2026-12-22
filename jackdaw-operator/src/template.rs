//! The `WorkflowTemplate` resource, and the way a run finds its template.
//!
//! A template binds a workflow, written in Rust and compiled into an image, to the **pool of workers** that runs it. The
//! pool controller ([`crate::pool`]) creates that pool as a Deployment and scales it between `minReplicas` and
//! `maxReplicas` from the runs waiting for it. A [`WorkflowRun`](crate::api) names its template; it never names a
//! worker.

use futures::future::BoxFuture;
use k8s_openapi::api::core::v1::ResourceRequirements;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::backtrace::Backtrace;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::sync::Arc;

/// The API group of the template.
pub const GROUP: &str = "jackdaw.dev";
/// The API version of the template.
pub const VERSION: &str = "v1alpha1";

const fn default_max_replicas() -> u32 {
    10
}

const fn default_runs_per_replica() -> u32 {
    20
}

const fn default_idle_timeout_seconds() -> u64 {
    300
}

const fn default_startup_lead_seconds() -> u64 {
    30
}

/// What a workflow is, and the pool of workers that runs it.
#[derive(CustomResource, Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema)]
#[kube(
    group = "jackdaw.dev",
    version = "v1alpha1",
    kind = "WorkflowTemplate",
    plural = "workflowtemplates",
    shortname = "wft",
    namespaced,
    status = "WorkflowTemplateStatus",
    printcolumn = r#"{"name":"Workflow","type":"string","jsonPath":".spec.workflow"}"#,
    printcolumn = r#"{"name":"Version","type":"string","jsonPath":".spec.version"}"#,
    printcolumn = r#"{"name":"Desired","type":"integer","jsonPath":".status.desiredReplicas"}"#,
    printcolumn = r#"{"name":"Ready","type":"integer","jsonPath":".status.readyReplicas"}"#,
    printcolumn = r#"{"name":"Schema","type":"boolean","jsonPath":".status.schemaKnown"}"#
)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowTemplateSpec {
    /// The workflow, as `namespace/name`: what its worker registers.
    pub workflow: String,
    /// The version of the workflow that runs of this template use. Required: there is no discovery.
    pub version: String,
    /// The pool of workers that runs it.
    pub pool: PoolSpec,
}

/// The pool of workers behind a template: a Deployment that the control plane creates and scales.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PoolSpec {
    /// The worker image: a program that connects to `DATABASE_URL`, registers the workflow and serves runs. A tag from
    /// the dynamic registry works.
    pub image: String,
    /// The fewest workers. `0` scales to zero when idle; `1` or more keeps workers warm, with no cold start.
    #[serde(default)]
    pub min_replicas: u32,
    /// The most workers.
    #[serde(default = "default_max_replicas")]
    pub max_replicas: u32,
    /// How many runs one worker is expected to hold at once.
    #[serde(default = "default_runs_per_replica")]
    pub runs_per_replica: u32,
    /// How long the pool has had no pending or running runs before it scales down to `minReplicas`.
    #[serde(default = "default_idle_timeout_seconds")]
    pub idle_timeout_seconds: u64,
    /// How long before a parked run's timer is due a worker is started for it, so that it is ready when the timer fires.
    /// Only matters for pools that scale to zero with runs waiting on timers.
    #[serde(default = "default_startup_lead_seconds")]
    pub startup_lead_seconds: u64,
    /// A command to run instead of the image's entrypoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// Arguments for the worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// CPU and memory of each worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceRequirements>,
    /// The ServiceAccount of the workers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_account_name: Option<String>,
    /// Extra labels for the workers' pods.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pod_labels: BTreeMap<String, String>,
}

/// What the pool controller has found out and done.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowTemplateStatus {
    /// How many workers the controller asked for.
    #[serde(default)]
    pub desired_replicas: u32,
    /// How many of them are ready.
    #[serde(default)]
    pub ready_replicas: u32,
    /// Whether the input schema of the workflow is known. Runs are refused until it is.
    #[serde(default)]
    pub schema_known: bool,
    /// The input schema (JSON Schema, as text) the workflow's workers last published. It stays after they are gone,
    /// because runs are validated against it while the pool is at zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<String>,
    /// When a run of this workflow was last pending or running (RFC 3339), to within a minute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_active_time: Option<String>,
    /// When the first run that waits on a timer with no worker holding it is due (RFC 3339). Written as `null` when
    /// there is none, so that a merge patch clears it.
    #[serde(default)]
    pub next_wake_time: Option<String>,
    /// What is wrong with the template, if anything. Written as `null` when nothing is: the status goes out as a merge
    /// patch, which clears a field only when it is `null`, not when it is left out.
    #[serde(default)]
    pub message: Option<String>,
}

/// What a run needs of its template.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// The workflow's namespace.
    pub workflow_namespace: String,
    /// The workflow's name.
    pub workflow_name: String,
    /// The workflow's version.
    pub version: String,
    /// The input schema, once a worker has published it.
    pub input_schema: Option<Value>,
}

impl Resolved {
    /// The part of a template that a run uses, or `None` when its `workflow` is not `namespace/name`.
    #[must_use]
    pub fn of(template: &WorkflowTemplate) -> Option<Self> {
        let (namespace, name) = template.spec.workflow.split_once('/')?;
        let schema = template
            .status
            .as_ref()
            .and_then(|status| status.input_schema.as_deref())
            .and_then(|text| serde_json::from_str(text).ok());
        Some(Self {
            workflow_namespace: namespace.to_string(),
            workflow_name: name.to_string(),
            version: template.spec.version.clone(),
            input_schema: schema,
        })
    }
}

/// A template as the web UI shows it: what it runs, how its pool stands, and the input schema that survives the pool
/// being at zero.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateInfo {
    /// The namespace of the template.
    pub namespace: String,
    /// The name of the template.
    pub name: String,
    /// The workflow, as `namespace/name`.
    pub workflow: String,
    /// The version of the workflow.
    pub version: String,
    /// The worker image, if known.
    pub image: Option<String>,
    /// The fewest workers.
    pub min_replicas: u32,
    /// The most workers.
    pub max_replicas: u32,
    /// How many workers the controller asked for.
    pub desired_replicas: u32,
    /// How many are ready.
    pub ready_replicas: u32,
    /// Whether the input schema is known.
    pub schema_known: bool,
    /// The input schema, once a worker has published it.
    pub input_schema: Option<Value>,
    /// What the controller says about the pool.
    pub message: Option<String>,
    /// When a run that waits on a timer is next due (RFC 3339).
    pub next_wake_time: Option<String>,
    /// When a run was last pending or running (RFC 3339).
    pub last_active_time: Option<String>,
}

impl TemplateInfo {
    /// The template as shown.
    #[must_use]
    pub fn of(template: &WorkflowTemplate) -> Self {
        let status = template.status.clone().unwrap_or_default();
        let schema = status
            .input_schema
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok());
        Self {
            namespace: template.metadata.namespace.clone().unwrap_or_default(),
            name: template.metadata.name.clone().unwrap_or_default(),
            workflow: template.spec.workflow.clone(),
            version: template.spec.version.clone(),
            image: Some(template.spec.pool.image.clone()),
            min_replicas: template.spec.pool.min_replicas,
            max_replicas: template.spec.pool.max_replicas,
            desired_replicas: status.desired_replicas,
            ready_replicas: status.ready_replicas,
            schema_known: status.schema_known,
            input_schema: schema,
            message: status.message,
            next_wake_time: status.next_wake_time,
            last_active_time: status.last_active_time,
        }
    }
}

/// Why a template could not be looked up.
#[derive(Debug)]
pub struct TemplateError {
    message: String,
    source: Option<Box<dyn Error + Send + Sync + 'static>>,
    backtrace: Backtrace,
}

impl TemplateError {
    /// An error with a message and its cause.
    pub fn new(message: impl Into<String>, source: impl Error + Send + Sync + 'static) -> Self {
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

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for TemplateError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| -> &(dyn Error + 'static) { source })
    }
}

/// Where a run finds its template.
pub trait Templates: Send + Sync + 'static {
    /// The template `name` of `namespace`, or `None` when there is none.
    ///
    /// # Errors
    ///
    /// When the answer cannot be had (the cluster does not answer, or refuses).
    fn get<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<Resolved>, TemplateError>>;

    /// The templates of `namespace`, by name.
    ///
    /// # Errors
    ///
    /// When the answer cannot be had (the cluster does not answer, or refuses).
    fn list<'a>(
        &'a self,
        namespace: &'a str,
    ) -> BoxFuture<'a, Result<Vec<TemplateInfo>, TemplateError>>;
}

/// Templates of the cluster, read with the Kubernetes API.
#[derive(Clone)]
pub struct KubeTemplates {
    client: kube::Client,
}

impl KubeTemplates {
    /// Reads templates with `client`.
    #[must_use]
    pub fn new(client: kube::Client) -> Self {
        Self { client }
    }
}

impl Templates for KubeTemplates {
    fn get<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<Resolved>, TemplateError>> {
        Box::pin(async move {
            let api = kube::Api::<WorkflowTemplate>::namespaced(self.client.clone(), namespace);
            let found = api.get_opt(name).await.map_err(|e| {
                TemplateError::new(
                    format!("cannot read the WorkflowTemplate {namespace}/{name}"),
                    e,
                )
            })?;
            Ok(found.as_ref().and_then(Resolved::of))
        })
    }

    fn list<'a>(
        &'a self,
        namespace: &'a str,
    ) -> BoxFuture<'a, Result<Vec<TemplateInfo>, TemplateError>> {
        Box::pin(async move {
            let api = kube::Api::<WorkflowTemplate>::namespaced(self.client.clone(), namespace);
            let found = api
                .list(&kube::api::ListParams::default())
                .await
                .map_err(|e| {
                    TemplateError::new(
                        format!("cannot list the WorkflowTemplates of {namespace}"),
                        e,
                    )
                })?;
            let mut templates: Vec<TemplateInfo> =
                found.items.iter().map(TemplateInfo::of).collect();
            templates.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(templates)
        })
    }
}

/// A fixed set of templates, for a server that is not in a cluster and for tests.
#[derive(Debug, Clone, Default)]
pub struct StaticTemplates {
    templates: Arc<BTreeMap<(String, String), Resolved>>,
}

impl StaticTemplates {
    /// The given templates, keyed by namespace and name.
    #[must_use]
    pub fn new(templates: impl IntoIterator<Item = ((String, String), Resolved)>) -> Self {
        Self {
            templates: Arc::new(templates.into_iter().collect()),
        }
    }
}

impl Templates for StaticTemplates {
    fn get<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<Resolved>, TemplateError>> {
        Box::pin(async move {
            Ok(self
                .templates
                .get(&(namespace.to_string(), name.to_string()))
                .cloned())
        })
    }

    fn list<'a>(
        &'a self,
        namespace: &'a str,
    ) -> BoxFuture<'a, Result<Vec<TemplateInfo>, TemplateError>> {
        Box::pin(async move {
            Ok(self
                .templates
                .iter()
                .filter(|((template_namespace, _), _)| template_namespace == namespace)
                .map(|((template_namespace, name), resolved)| TemplateInfo {
                    namespace: template_namespace.clone(),
                    name: name.clone(),
                    workflow: format!("{}/{}", resolved.workflow_namespace, resolved.workflow_name),
                    version: resolved.version.clone(),
                    image: None,
                    min_replicas: 0,
                    max_replicas: 0,
                    desired_replicas: 0,
                    ready_replicas: 0,
                    schema_known: resolved.input_schema.is_some(),
                    input_schema: resolved.input_schema.clone(),
                    message: None,
                    next_wake_time: None,
                    last_active_time: None,
                })
                .collect())
        })
    }
}
