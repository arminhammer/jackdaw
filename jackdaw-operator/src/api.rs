//! The `WorkflowRun` resource, served the way the Kubernetes API server expects an aggregated API to serve it:
//! discovery, get, list, watch, create and delete, with `Table` output for `kubectl get`. It is a view of the runs behind a
//! [`Control`]; nothing is stored here.
//!
//! **There is no authentication.** Do not expose it. TLS is in [`crate::tls`], and the chart can register this API as
//! an `APIService`, but the server does not yet check that a request came through the kube-apiserver (the front-proxy
//! client certificate), so whoever reaches it directly is not checked.
//!
//! # Names
//!
//! A run is visible as the `WorkflowRun` `name` in `namespace` when its run id is `<namespace>.<name>`. A namespace
//! cannot contain a dot, so the split is unambiguous. A run whose id has no namespace (the generated ones, such as
//! those of the web UI) is the `WorkflowRun` of that id, in the namespace the server serves ([`Options::namespace`]).
//! Such an id is shown only if it is a valid name (lowercase letters, digits and dashes, at most 63 characters), as
//! a UUID is; other ids are not Kubernetes resources and do not appear. If `<namespace>.<name>` and a bare `<name>`
//! both exist, the first is the one that the name stands for.
//!
//! # Creating and deleting
//!
//! Creating a `WorkflowRun` submits the run; a worker of the template's pool runs it. `spec.templateRef.name` names a
//! [`WorkflowTemplate`](crate::template) of the same namespace, which fixes the workflow and its version. `spec.input`
//! is checked against the input schema that the template has learned from the workflow's workers; until it has learned
//! one the run is refused with `503`, since the pool is starting to find out. A name that exists is
//! `409 AlreadyExists`. The spec cannot be changed afterwards.
//!
//! Deleting a run that has ended, or has not started, removes it. A running one is cancelled first: it shows a
//! `deletionTimestamp` and a finalizer until it has ended.
//!
//! `dryRun`, `ownerReferences` and `finalizers` are refused rather than ignored.
//!
//! # Watching
//!
//! `resourceVersion` is the revision of the store's change feed. A watch learns where each run ended up: states that
//! came and went between two looks at the store are not replayed. Nothing is compacted, so a watch can resume from any
//! revision the store has reached; one ahead of the store (a restored backup) gets `410 Expired`.

use crate::template::Templates;
use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{DateTime, Utc};
use jackdaw::api::{Deletion, Error, ListFilter, RunOrder, WorkflowId};
use jackdaw::server::{ChangeKind, Control, RunChange, RunSummary, SubmitRequest};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

/// The API group.
pub const GROUP: &str = "runs.jackdaw.dev";
/// The API version.
pub const VERSION: &str = "v1alpha1";

const PLURAL: &str = "workflowruns";
/// The label that records which template a run was created from.
const TEMPLATE_LABEL: &str = "runs.jackdaw.dev/template";
const KIND: &str = "WorkflowRun";
/// The finalizer a run shows while it is cancelled in order to be deleted.
const FINALIZER: &str = "runs.jackdaw.dev/cancel";
/// How long a watch lasts when the client does not say.
const WATCH_TIMEOUT: Duration = Duration::from_secs(300);

/// How the API behaves.
#[derive(Debug, Clone)]
pub struct Options {
    /// How often an idle watch looks for changes.
    pub poll: Duration,
    /// The namespace in which runs whose id has no namespace of its own appear.
    pub namespace: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(500),
            namespace: "default".to_string(),
        }
    }
}

struct Api {
    control: Arc<dyn Control>,
    templates: Arc<dyn Templates>,
    options: Options,
}

type Shared = State<Arc<Api>>;

/// The routes of the API: discovery under `/api` and `/apis`, and the resource under
/// `/apis/runs.jackdaw.dev/v1alpha1`.
pub fn router(
    control: Arc<dyn Control>,
    templates: Arc<dyn Templates>,
    options: Options,
) -> Router {
    let base = format!("/apis/{GROUP}/{VERSION}");
    Router::new()
        .route("/api", get(core_versions))
        .route("/v1/templates", get(list_templates))
        .route("/apis", get(groups))
        .route(&format!("/apis/{GROUP}"), get(group))
        .route(&base, get(resources))
        .route(&format!("{base}/{PLURAL}"), get(list_all))
        .route(
            &format!("{base}/namespaces/{{namespace}}/{PLURAL}"),
            get(list_namespace).post(create_run),
        )
        .route(
            &format!("{base}/namespaces/{{namespace}}/{PLURAL}/{{name}}"),
            get(get_run).delete(delete_run),
        )
        .with_state(Arc::new(Api {
            control,
            templates,
            options,
        }))
}

// ---- discovery ----

async fn core_versions() -> Json<Value> {
    Json(json!({"kind": "APIVersions", "versions": [], "serverAddressByClientCIDRs": []}))
}

fn group_description() -> Value {
    let version = json!({"groupVersion": format!("{GROUP}/{VERSION}"), "version": VERSION});
    json!({"name": GROUP, "versions": [version], "preferredVersion": version})
}

async fn groups() -> Json<Value> {
    Json(json!({"kind": "APIGroupList", "apiVersion": "v1", "groups": [group_description()]}))
}

async fn group() -> Json<Value> {
    let mut description = group_description();
    if let Some(fields) = description.as_object_mut() {
        fields.insert("kind".to_string(), json!("APIGroup"));
        fields.insert("apiVersion".to_string(), json!("v1"));
    }
    Json(description)
}

async fn resources() -> Json<Value> {
    Json(json!({
        "kind": "APIResourceList",
        "apiVersion": "v1",
        "groupVersion": format!("{GROUP}/{VERSION}"),
        "resources": [{
            "name": PLURAL,
            "singularName": "workflowrun",
            "shortNames": ["wfr"],
            "namespaced": true,
            "kind": KIND,
            "verbs": ["create", "delete", "get", "list", "watch"]
        }]
    }))
}

/// The templates of the served namespace, for the web UI. It is not part of the Kubernetes API.
async fn list_templates(State(api): Shared) -> Response {
    match api.templates.list(&api.options.namespace).await {
        Ok(items) => Json(json!({"items": items})).into_response(),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"kind": "unavailable", "message": error.to_string()}})),
        )
            .into_response(),
    }
}

// ---- errors ----

/// A Kubernetes `Status` object for a failure.
fn status_object(code: StatusCode, reason: &str, message: &str) -> Value {
    json!({
        "kind": "Status",
        "apiVersion": "v1",
        "metadata": {},
        "status": "Failure",
        "message": message,
        "reason": reason,
        "code": code.as_u16()
    })
}

struct Failure {
    code: StatusCode,
    reason: &'static str,
    message: String,
}

impl Failure {
    fn new(code: StatusCode, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            reason,
            message: message.into(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "BadRequest", message)
    }

    fn not_found(name: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "NotFound",
            format!("{PLURAL}.{GROUP} \"{name}\" not found"),
        )
    }
}

/// A request body that could not be read as `what`.
fn unreadable(what: &str, rejection: &JsonRejection) -> Failure {
    let (code, reason) = match rejection.status() {
        StatusCode::UNSUPPORTED_MEDIA_TYPE => {
            (StatusCode::UNSUPPORTED_MEDIA_TYPE, "UnsupportedMediaType")
        }
        StatusCode::PAYLOAD_TOO_LARGE => (StatusCode::PAYLOAD_TOO_LARGE, "RequestEntityTooLarge"),
        _ => (StatusCode::BAD_REQUEST, "BadRequest"),
    };
    Failure::new(
        code,
        reason,
        format!("the body is not {what}: {}", rejection.body_text()),
    )
}

impl From<Error> for Failure {
    /// Anything that is not a clear answer is `503`. A wrong `404` would let Kubernetes garbage-collect what a run
    /// owns.
    fn from(error: Error) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable",
            error.to_string(),
        )
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (
            self.code,
            Json(status_object(self.code, self.reason, &self.message)),
        )
            .into_response()
    }
}

// ---- objects ----

/// The namespace and name of a run id, if it is one a Kubernetes resource can have.
///
/// An id without a dot is the name of a run in `home`, the namespace the server serves.
fn split_id<'a>(home: &'a str, id: &'a str) -> Option<(&'a str, &'a str)> {
    let Some((namespace, name)) = id.split_once('.') else {
        return is_label(id).then_some((home, id));
    };
    (is_label(namespace) && name.len() <= 253 && name.split('.').all(is_label))
        .then_some((namespace, name))
}

/// The ids that the resource `namespace`/`name` can be, the one that `create` makes first.
fn candidate_ids(home: &str, namespace: &str, name: &str) -> Vec<String> {
    let mut ids = vec![format!("{namespace}.{name}")];
    if namespace == home {
        ids.push(name.to_string());
    }
    ids.retain(|id| split_id(home, id) == Some((namespace, name)));
    ids
}

/// The id of the run that is the resource `namespace`/`name`, with its details, if there is one.
async fn find(
    api: &Api,
    namespace: &str,
    name: &str,
) -> Result<Option<(String, jackdaw::server::RunDetails)>, Error> {
    for id in candidate_ids(&api.options.namespace, namespace, name) {
        match api.control.get(&id).await {
            Ok(details) => return Ok(Some((id, details))),
            Err(Error::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn is_label(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 63
        && !text.starts_with('-')
        && !text.ends_with('-')
        && text
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn phase(status: &str) -> &'static str {
    match status {
        "pending" => "Pending",
        "running" => "Running",
        "completed" => "Succeeded",
        "faulted" => "Failed",
        "cancelled" => "Cancelled",
        _ => "Unknown",
    }
}

fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// A run as it appears in the API. `run` is `None` for one that was deleted.
struct Resource {
    namespace: String,
    name: String,
    revision: u64,
    run: Option<RunSummary>,
}

impl Resource {
    fn new(home: &str, id: &str, revision: u64, run: Option<RunSummary>) -> Option<Self> {
        let (namespace, name) = split_id(home, id)?;
        Some(Self {
            namespace: namespace.to_string(),
            name: name.to_string(),
            revision,
            run,
        })
    }

    fn metadata(&self) -> Value {
        let mut metadata = json!({
            "namespace": self.namespace,
            "name": self.name,
            "resourceVersion": self.revision.to_string()
        });
        if let (Some(run), Some(fields)) = (&self.run, metadata.as_object_mut())
            && let Some(started) = run.started_at
        {
            // Stable for one incarnation of the name, and different for the next.
            let uid = uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_OID,
                format!("{}/{}", run.id, started.to_rfc3339()).as_bytes(),
            );
            fields.insert("uid".to_string(), json!(uid));
            fields.insert("creationTimestamp".to_string(), json!(timestamp(started)));
        }
        if let (Some(run), Some(fields)) = (&self.run, metadata.as_object_mut()) {
            if !run.labels.is_empty() {
                fields.insert("labels".to_string(), json!(run.labels));
            }
            if !run.annotations.is_empty() {
                fields.insert("annotations".to_string(), json!(run.annotations));
            }
            if let Some(at) = run.deletion_requested_at {
                fields.insert("deletionTimestamp".to_string(), json!(timestamp(at)));
                fields.insert("finalizers".to_string(), json!([FINALIZER]));
            }
        }
        metadata
    }

    fn object(&self) -> Value {
        let mut object = json!({
            "apiVersion": format!("{GROUP}/{VERSION}"),
            "kind": KIND,
            "metadata": self.metadata()
        });
        if let (Some(run), Some(fields)) = (&self.run, object.as_object_mut()) {
            let mut spec = json!({});
            if let (Some(template), Some(spec)) =
                (run.labels.get(TEMPLATE_LABEL), spec.as_object_mut())
            {
                spec.insert("templateRef".to_string(), json!({ "name": template }));
            }
            if let (Some(input), Some(spec)) = (&run.input, spec.as_object_mut())
                && !input.is_null()
            {
                spec.insert("input".to_string(), input.clone());
            }
            fields.insert("spec".to_string(), spec);
            let mut status = json!({
                "phase": phase(&run.status),
                "workflow": format!("{}/{}", run.workflow.namespace, run.workflow.name),
                "version": run.workflow.version
            });
            if let (Some(started), Some(status)) = (run.started_at, status.as_object_mut()) {
                status.insert("startedAt".to_string(), json!(timestamp(started)));
            }
            fields.insert("status".to_string(), status);
        }
        object
    }

    fn row(&self, now: DateTime<Utc>) -> Value {
        let (workflow, phase, age) = match &self.run {
            Some(run) => (
                format!("{}/{}", run.workflow.namespace, run.workflow.name),
                phase(&run.status),
                run.started_at.map_or_else(String::new, |started| {
                    age(now.signed_duration_since(started))
                }),
            ),
            None => (String::new(), "Deleted", String::new()),
        };
        json!({
            "cells": [self.name, workflow, phase, age],
            "object": {
                "kind": "PartialObjectMetadata",
                "apiVersion": "meta.k8s.io/v1",
                "metadata": self.metadata()
            }
        })
    }
}

fn age(span: chrono::Duration) -> String {
    let seconds = span.num_seconds().max(0);
    match seconds {
        0..120 => format!("{seconds}s"),
        120..7200 => format!("{}m", seconds / 60),
        7200..172_800 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

fn table(resources: &[Resource], revision: u64) -> Value {
    let column = |name: &str| json!({"name": name, "type": "string", "format": "", "description": "", "priority": 0});
    let now = Utc::now();
    json!({
        "kind": "Table",
        "apiVersion": "meta.k8s.io/v1",
        "metadata": {"resourceVersion": revision.to_string()},
        "columnDefinitions": [column("Name"), column("Workflow"), column("Phase"), column("Age")],
        "rows": resources.iter().map(|resource| resource.row(now)).collect::<Vec<_>>()
    })
}

fn wants_table(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.contains("as=Table"))
}

// ---- get, list, watch ----

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListQuery {
    #[serde(default)]
    watch: bool,
    resource_version: Option<String>,
    timeout_seconds: Option<u64>,
    field_selector: Option<String>,
    label_selector: Option<String>,
    send_initial_events: Option<bool>,
    limit: Option<usize>,
    #[serde(rename = "continue")]
    continue_token: Option<String>,
}

/// Which resources a request is about.
#[derive(Clone, Default)]
struct Scope {
    namespace: Option<String>,
    name: Option<String>,
}

impl Scope {
    fn of(namespace: Option<String>, query: &ListQuery) -> Result<Self, Failure> {
        // Filters this server cannot apply are refused: ignoring one would return more than was asked for.
        if query.label_selector.as_ref().is_some_and(|s| !s.is_empty()) {
            return Err(Failure::bad_request("label selectors are not supported"));
        }
        let mut scope = Self {
            namespace,
            name: None,
        };
        let selectors = query.field_selector.as_deref().unwrap_or_default();
        for selector in selectors.split(',').filter(|s| !s.is_empty()) {
            let (field, value) = selector.split_once('=').ok_or_else(|| {
                Failure::bad_request(format!("unsupported field selector `{selector}`"))
            })?;
            let value = value.strip_prefix('=').unwrap_or(value).to_string();
            match field {
                "metadata.name" => scope.name = Some(value),
                "metadata.namespace" => scope.namespace = Some(value),
                _ => {
                    return Err(Failure::bad_request(format!(
                        "unsupported field selector `{field}`"
                    )));
                }
            }
        }
        Ok(scope)
    }

    fn covers(&self, resource: &Resource) -> bool {
        self.namespace
            .as_ref()
            .is_none_or(|namespace| *namespace == resource.namespace)
            && self.name.as_ref().is_none_or(|name| *name == resource.name)
    }
}

/// The runs in `scope`, the revision to watch from, and the `continue` token of the next page. The revision is read
/// first, so that a change made while the runs are listed is seen again by the watch rather than missed; later pages
/// keep the first page's, for the same reason.
///
/// With a limit, runs come in id order, and a page can hold fewer than the limit (even none) and still have a next one.
async fn snapshot(
    api: &Api,
    scope: &Scope,
    limit: Option<usize>,
    token: Option<&str>,
) -> Result<(u64, Vec<Resource>, Option<String>), Failure> {
    let mut filter = ListFilter::new().order(RunOrder::Id);
    // A name picks out at most one run, which a limit must not put on a later page.
    if let Some(limit) = limit.filter(|limit| *limit > 0 && scope.name.is_none()) {
        filter = filter.limit(limit);
    }
    // The home namespace also holds the runs whose id has no namespace, which no prefix picks out.
    if let Some(namespace) = scope
        .namespace
        .as_ref()
        .filter(|n| **n != api.options.namespace)
    {
        filter = filter.id_prefix(format!("{namespace}."));
    }
    let revision = match token {
        None => api.control.changes(None, 1).await?.revision,
        Some(token) => {
            let (revision, cursor) = token
                .split_once('/')
                .and_then(|(revision, cursor)| Some((revision.parse::<u64>().ok()?, cursor)))
                .ok_or_else(|| Failure::bad_request("the continue token is not valid"))?;
            filter = filter.after(cursor);
            revision
        }
    };
    let page = api.control.list(&filter).await?;
    let resources = page
        .items
        .into_iter()
        .filter_map(|run| {
            Resource::new(&api.options.namespace, &run.id.clone(), revision, Some(run))
        })
        .filter(|resource| scope.covers(resource))
        .collect();
    let next = page.next.map(|cursor| format!("{revision}/{cursor}"));
    Ok((revision, resources, next))
}

async fn list_all(
    State(api): Shared,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Response, Failure> {
    list(api, None, &headers, query).await
}

async fn list_namespace(
    State(api): Shared,
    Path(namespace): Path<String>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Response, Failure> {
    list(api, Some(namespace), &headers, query).await
}

async fn list(
    api: Arc<Api>,
    namespace: Option<String>,
    headers: &HeaderMap,
    query: ListQuery,
) -> Result<Response, Failure> {
    let scope = Scope::of(namespace, &query)?;
    let as_table = wants_table(headers);
    if query.watch {
        return watch(api, scope, as_table, query).await;
    }
    let (revision, resources, next) = snapshot(
        &api,
        &scope,
        query.limit,
        query.continue_token.as_deref().filter(|t| !t.is_empty()),
    )
    .await?;
    let mut body = if as_table {
        table(&resources, revision)
    } else {
        json!({
            "apiVersion": format!("{GROUP}/{VERSION}"),
            "kind": format!("{KIND}List"),
            "metadata": {"resourceVersion": revision.to_string()},
            "items": resources.iter().map(Resource::object).collect::<Vec<_>>()
        })
    };
    if let Some(next) = next
        && let Some(metadata) = body.get_mut("metadata").and_then(Value::as_object_mut)
    {
        metadata.insert("continue".to_string(), json!(next));
    }
    Ok(Json(body).into_response())
}

async fn get_run(
    State(api): Shared,
    Path((namespace, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    let revision = api.control.changes(None, 1).await?.revision;
    let (id, details) = find(&api, &namespace, &name)
        .await?
        .ok_or_else(|| Failure::not_found(&name))?;
    let resource = Resource::new(&api.options.namespace, &id, revision, Some(details.summary))
        .ok_or_else(|| Failure::not_found(&name))?;
    let body = if wants_table(&headers) {
        table(&[resource], revision)
    } else {
        resource.object()
    };
    Ok(Json(body).into_response())
}

// ---- create, delete ----

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewRun {
    api_version: Option<String>,
    kind: Option<String>,
    #[serde(default)]
    metadata: NewMetadata,
    spec: Option<NewSpec>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewMetadata {
    name: Option<String>,
    generate_name: Option<String>,
    namespace: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
    #[serde(default)]
    owner_references: Vec<Value>,
    #[serde(default)]
    finalizers: Vec<String>,
}

/// Unknown fields are refused: a misspelt `input` must not start a run without one.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct NewSpec {
    template_ref: TemplateRef,
    #[serde(default)]
    input: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TemplateRef {
    name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WriteQuery {
    dry_run: Option<String>,
}

fn refuse_dry_run(requested: bool) -> Result<(), Failure> {
    if requested {
        // Carrying the request out would be the opposite of what was asked.
        return Err(Failure::bad_request("dryRun is not supported"));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> Failure {
    Failure::new(StatusCode::UNPROCESSABLE_ENTITY, "Invalid", message)
}

fn already_exists(name: &str) -> Failure {
    Failure::new(
        StatusCode::CONFLICT,
        "AlreadyExists",
        format!("{PLURAL}.{GROUP} \"{name}\" already exists"),
    )
}

fn unavailable(message: impl Into<String>) -> Failure {
    Failure::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "ServiceUnavailable",
        message,
    )
}

/// Checks `input` against `schema`, naming each field that does not fit.
fn check_input(schema: &Value, input: &Value, workflow: &WorkflowId) -> Result<(), Failure> {
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(schema)
        .map_err(|e| unavailable(format!("the input schema of {workflow} is not valid: {e}")))?;
    let problems: Vec<String> = validator
        .iter_errors(input)
        .map(|error| format!("{error} (at `{}`)", error.instance_path()))
        .collect();
    if problems.is_empty() {
        Ok(())
    } else {
        Err(invalid(format!(
            "spec.input is not valid for {workflow}: {}",
            problems.join("; ")
        )))
    }
}

async fn create_run(
    State(api): Shared,
    Path(namespace): Path<String>,
    Query(query): Query<WriteQuery>,
    headers: HeaderMap,
    body: Result<Json<NewRun>, JsonRejection>,
) -> Result<Response, Failure> {
    refuse_dry_run(query.dry_run.is_some())?;
    let Json(new) = body.map_err(|e| unreadable(&format!("a {KIND}"), &e))?;
    let expected = format!("{GROUP}/{VERSION}");
    if new.api_version.is_some_and(|version| version != expected)
        || new.kind.is_some_and(|kind| kind != KIND)
    {
        return Err(Failure::bad_request(format!(
            "only {KIND} of {expected} can be created here"
        )));
    }
    let metadata = new.metadata;
    if metadata
        .namespace
        .is_some_and(|other| !other.is_empty() && other != namespace)
    {
        return Err(Failure::bad_request(
            "metadata.namespace differs from the namespace of the request",
        ));
    }
    if !metadata.owner_references.is_empty() || !metadata.finalizers.is_empty() {
        return Err(invalid(
            "metadata.ownerReferences and metadata.finalizers are not supported",
        ));
    }
    let name = match (metadata.name, metadata.generate_name) {
        (Some(name), _) if !name.is_empty() => name,
        (_, Some(prefix)) => {
            let random = uuid::Uuid::new_v4().simple().to_string();
            format!("{prefix}{}", random.get(..5).unwrap_or_default())
        }
        (_, None) => return Err(invalid("metadata.name is required")),
    };
    let id = format!("{namespace}.{name}");
    if candidate_ids(&api.options.namespace, &namespace, &name).is_empty() {
        return Err(invalid(format!(
            "`{namespace}` and `{name}` must be lowercase DNS names"
        )));
    }
    let spec = new.spec.ok_or_else(|| invalid("spec is required"))?;
    // A run with that name exists, whichever kind of id it has.
    if find(&api, &namespace, &name).await?.is_some() {
        return Err(already_exists(&name));
    }
    let template_name = spec.template_ref.name;
    let template = api
        .templates
        .get(&namespace, &template_name)
        .await
        .map_err(|e| unavailable(e.to_string()))?
        .ok_or_else(|| {
            Failure::new(
                StatusCode::NOT_FOUND,
                "NotFound",
                format!("workflowtemplates.jackdaw.dev \"{template_name}\" not found in namespace \"{namespace}\""),
            )
        })?;
    let workflow = WorkflowId::new(
        template.workflow_namespace,
        template.workflow_name,
        template.version,
    );
    let Some(schema) = template.input_schema else {
        return Err(unavailable(format!(
            "the template {template_name} has not learned the input schema of {workflow} yet: its workers are starting; try again shortly"
        )));
    };
    check_input(&schema, &spec.input, &workflow)?;
    let mut labels = metadata.labels;
    labels.insert(TEMPLATE_LABEL.to_string(), template_name);
    let submitted = api
        .control
        .submit(SubmitRequest {
            workflow,
            id: Some(id.clone()),
            input: spec.input,
            labels,
            annotations: metadata.annotations,
        })
        .await
        .map_err(|error| {
            if matches!(error, Error::Invalid(_)) {
                invalid(error.to_string())
            } else {
                error.into()
            }
        })?;
    if !submitted.created {
        return Err(already_exists(&name));
    }
    let revision = api.control.changes(None, 1).await?.revision;
    let run = api.control.get(&id).await?.summary;
    let resource = Resource::new(&api.options.namespace, &id, revision, Some(run))
        .ok_or_else(|| Failure::not_found(&name))?;
    let body = if wants_table(&headers) {
        table(&[resource], revision)
    } else {
        resource.object()
    };
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

/// The parts of `DeleteOptions` that change what is done.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteOptions {
    #[serde(default)]
    dry_run: Vec<String>,
    #[serde(default)]
    preconditions: Preconditions,
}

#[derive(Debug, Default, Deserialize)]
struct Preconditions {
    uid: Option<String>,
}

async fn delete_run(
    State(api): Shared,
    Path((namespace, name)): Path<(String, String)>,
    Query(query): Query<WriteQuery>,
    body: Bytes,
) -> Result<Response, Failure> {
    // The body is optional, and `Option<Json<_>>` would drop one sent without a content type, preconditions and all.
    let options = if body.is_empty() {
        DeleteOptions::default()
    } else {
        Json::<DeleteOptions>::from_bytes(&body)
            .map_err(|e| unreadable("DeleteOptions", &e))?
            .0
    };
    refuse_dry_run(query.dry_run.is_some() || !options.dry_run.is_empty())?;
    let revision = api.control.changes(None, 1).await?.revision;
    let (id, details) = find(&api, &namespace, &name)
        .await?
        .ok_or_else(|| Failure::not_found(&name))?;
    let mut resource = Resource::new(&api.options.namespace, &id, revision, Some(details.summary))
        .ok_or_else(|| Failure::not_found(&name))?;
    let uid = resource.metadata().get("uid").cloned();
    if let Some(wanted) = options.preconditions.uid
        && uid.as_ref().and_then(Value::as_str) != Some(wanted.as_str())
    {
        return Err(Failure::new(
            StatusCode::CONFLICT,
            "Conflict",
            format!("the uid of {name} is not the one in the precondition"),
        ));
    }
    match api.control.delete(&id).await {
        Ok(Deletion::Deleted) => Ok(Json(json!({
            "kind": "Status",
            "apiVersion": "v1",
            "metadata": {},
            "status": "Success",
            "details": {"name": name, "group": GROUP, "kind": PLURAL, "uid": uid}
        }))
        .into_response()),
        Ok(Deletion::Pending) => {
            // As it is now, with its deletionTimestamp. It may already be gone.
            match api.control.get(&id).await {
                Ok(details) => resource.run = Some(details.summary),
                Err(Error::NotFound(_)) => {}
                Err(error) => return Err(error.into()),
            }
            Ok(Json(resource.object()).into_response())
        }
        Err(Error::NotFound(_)) => Err(Failure::not_found(&name)),
        Err(error @ Error::Invalid(_)) => Err(Failure::new(
            StatusCode::CONFLICT,
            "Conflict",
            error.to_string(),
        )),
        Err(error) => Err(error.into()),
    }
}

struct Watch {
    api: Arc<Api>,
    scope: Scope,
    as_table: bool,
    revision: u64,
    queued: VecDeque<(&'static str, Resource)>,
    deadline: tokio::time::Instant,
    failed: bool,
}

impl Watch {
    fn line(&self, kind: &str, resource: Resource) -> String {
        let object = if self.as_table {
            let revision = resource.revision;
            table(&[resource], revision)
        } else {
            resource.object()
        };
        format!("{}\n", json!({"type": kind, "object": object}))
    }

    fn queue(&mut self, changes: Vec<RunChange>) {
        for change in changes {
            let kind = match change.kind {
                ChangeKind::Added => "ADDED",
                ChangeKind::Modified => "MODIFIED",
                ChangeKind::Deleted => "DELETED",
            };
            if let Some(resource) = Resource::new(
                &self.api.options.namespace,
                &change.id,
                change.revision,
                change.run,
            ) && self.scope.covers(&resource)
            {
                self.queued.push_back((kind, resource));
            }
        }
    }

    /// The next line of the stream, or `None` when the watch is over.
    async fn next(&mut self) -> Option<String> {
        loop {
            if let Some((kind, resource)) = self.queued.pop_front() {
                return Some(self.line(kind, resource));
            }
            if self.failed || tokio::time::Instant::now() >= self.deadline {
                return None;
            }
            match self.api.control.changes(Some(self.revision), 500).await {
                Ok(page) => {
                    let idle = page.revision == self.revision;
                    self.revision = page.revision;
                    self.queue(page.changes);
                    if idle {
                        let wake = from_now(self.api.options.poll);
                        tokio::time::sleep_until(wake.min(self.deadline)).await;
                    }
                }
                Err(error) => {
                    self.failed = true;
                    let object = status_object(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "ServiceUnavailable",
                        &error.to_string(),
                    );
                    return Some(format!("{}\n", json!({"type": "ERROR", "object": object})));
                }
            }
        }
    }
}

async fn watch(
    api: Arc<Api>,
    scope: Scope,
    as_table: bool,
    query: ListQuery,
) -> Result<Response, Failure> {
    if query.send_initial_events == Some(true) {
        // Clients that ask for this fall back to a list followed by a watch.
        return Err(Failure::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid",
            "sendInitialEvents is not supported",
        ));
    }
    let current = api.control.changes(None, 1).await?.revision;
    let from = match query.resource_version.as_deref() {
        None | Some("" | "0") => None,
        Some(text) => Some(text.parse::<u64>().map_err(|_| {
            Failure::bad_request(format!("`{text}` is not a resourceVersion of this server"))
        })?),
    };
    if from.is_some_and(|from| from > current) {
        return Err(Failure::new(
            StatusCode::GONE,
            "Expired",
            "the resourceVersion is ahead of the store: list again",
        ));
    }
    let timeout = query
        .timeout_seconds
        .map_or(WATCH_TIMEOUT, Duration::from_secs);
    let mut state = Watch {
        api,
        scope,
        as_table,
        revision: from.unwrap_or(current),
        queued: VecDeque::new(),
        deadline: from_now(timeout),
        failed: false,
    };
    // Without a revision to start from, the watch begins with what exists.
    if from.is_none() {
        let (revision, resources, _) = snapshot(&state.api, &state.scope, None, None).await?;
        state.revision = revision;
        state
            .queued
            .extend(resources.into_iter().map(|resource| ("ADDED", resource)));
    }
    let stream = futures::stream::unfold(state, |mut state| async move {
        let line = state.next().await?;
        Some((Ok::<_, std::convert::Infallible>(line), state))
    });
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        Body::from_stream(stream),
    )
        .into_response())
}

/// `duration` from now. A client can ask for more than the clock counts, which stands for a day.
fn from_now(duration: Duration) -> tokio::time::Instant {
    const DAY: Duration = Duration::from_secs(86_400);
    let now = tokio::time::Instant::now();
    now.checked_add(duration)
        .or_else(|| now.checked_add(DAY))
        .unwrap_or(now)
}
