//! The control plane as an MCP server: the operations of [`Control`] as tools, so an agent can start, inspect, signal and
//! cancel runs.
use super::control::ListParams;
use super::{Control, SubmitRequest};
use crate::api::{Error, ListFilter, WorkflowCatalogEntry};
use rmcp::ServiceExt;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

type McpError = rmcp::ErrorData;

/// The MCP server over a [`Control`]. One per client session; they share the control.
#[derive(Clone)]
pub struct ControlServer {
    control: Arc<dyn Control>,
}

impl ControlServer {
    /// A server for `control`.
    #[must_use]
    pub fn new(control: Arc<dyn Control>) -> Self {
        Self { control }
    }

    /// Serves one client over standard input and output, until it disconnects.
    ///
    /// # Errors
    /// If the MCP handshake or the transport fails.
    pub async fn serve_stdio(self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let running = self.serve(rmcp::transport::io::stdio()).await?;
        running.waiting().await?;
        Ok(())
    }
}

/// Serves `control` over MCP's Streamable HTTP transport as a service to mount (an axum `Router` can
/// `nest_service` it). `allowed_hosts` are the `Host` header values the service accepts.
#[must_use]
pub fn http_service(
    control: Arc<dyn Control>,
    allowed_hosts: Vec<String>,
) -> StreamableHttpService<ControlServer, LocalSessionManager> {
    let mut config = StreamableHttpServerConfig::default();
    config.allowed_hosts = allowed_hosts;
    StreamableHttpService::new(
        move || Ok(ControlServer::new(Arc::clone(&control))),
        Arc::new(LocalSessionManager::default()),
        config,
    )
}

fn schema(value: &Value) -> Arc<serde_json::Map<String, Value>> {
    Arc::new(value.as_object().cloned().unwrap_or_default())
}

fn tools() -> Vec<Tool> {
    vec![
        Tool::new(
            "submit_run",
            "Start a workflow run. Records the request; a worker runs it. Repeating a request with the same id is safe.",
            schema(&json!({
                "type": "object",
                "properties": {
                    "namespace": {"type": "string"},
                    "name": {"type": "string"},
                    "version": {"type": "string"},
                    "id": {"type": "string", "description": "The run's id. Generated when omitted."},
                    "input": {"description": "The workflow's input, as JSON."},
                    "labels": {"type": "object", "additionalProperties": {"type": "string"}},
                    "annotations": {"type": "object", "additionalProperties": {"type": "string"}}
                },
                "required": ["namespace", "name", "version"]
            })),
        ),
        Tool::new(
            "get_run",
            "One run: its workflow, status (pending, running, completed, faulted, cancelled), steps, timers and input.",
            schema(&json!({
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            })),
        ),
        Tool::new(
            "get_run_history",
            "What has happened in a run, oldest first: starts, task results, retries, failures and the output.",
            schema(&json!({
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            })),
        ),
        Tool::new(
            "list_runs",
            "List runs a page at a time: pass `next` from the answer as `after` to get the following page.",
            schema(&json!({
                "type": "object",
                "properties": {
                    "status": {"type": "string", "enum": ["pending", "running", "completed", "faulted", "cancelled"]},
                    "workflow": {"type": "string", "description": "`namespace/name` or `namespace/name/version`."},
                    "search": {"type": "string", "description": "Part of the run id."},
                    "order": {"type": "string", "enum": ["oldest", "newest"]},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "50 unless set."},
                    "after": {"type": "string", "description": "`next` of the page before."}
                }
            })),
        ),
        Tool::new(
            "count_runs",
            "How many runs there are, by workflow version and status.",
            schema(&json!({
                "type": "object",
                "properties": {
                    "workflow": {"type": "string", "description": "`namespace/name` or `namespace/name/version`."},
                    "search": {"type": "string", "description": "Part of the run id."}
                }
            })),
        ),
        Tool::new(
            "signal_run",
            "Send a signal to a run that is pending or running.",
            schema(&json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "signal": {"type": "string", "description": "The signal's name."},
                    "argument": {"description": "The signal's argument, as JSON. Null if it takes none."}
                },
                "required": ["id", "signal"]
            })),
        ),
        Tool::new(
            "list_workflows",
            "The workflows live workers can run, with each one's input schema and its signals.",
            schema(&json!({"type": "object", "properties": {}})),
        ),
        Tool::new(
            "list_changes",
            "What happened to runs after a revision: added, modified (status changed) and deleted. Without `since`, \
             only the current revision. Ask again from the returned revision to keep watching.",
            schema(&json!({
                "type": "object",
                "properties": {
                    "since": {"type": "integer", "minimum": 0},
                    "limit": {"type": "integer", "minimum": 1}
                }
            })),
        ),
        Tool::new(
            "list_workers",
            "The live workers and the workflows each registers.",
            schema(&json!({"type": "object", "properties": {}})),
        ),
        Tool::new(
            "delete_run",
            "Delete a run. A running one is cancelled first and removed when it has ended (`deleted: false`).",
            schema(&json!({
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            })),
        ),
        Tool::new(
            "cancel_run",
            "Cancel a run that is pending or running.",
            schema(&json!({
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            })),
        ),
    ]
}

/// The name of the tool that starts `workflow`: its identity with every character a tool name may not have replaced.
fn start_tool_name(id: &crate::api::WorkflowId) -> String {
    let clean = |text: &str| {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    format!(
        "start_{}_{}_v{}",
        clean(&id.namespace),
        clean(&id.name),
        clean(&id.version)
    )
}

/// The input schema of a workflow's start tool: `input` (the workflow's own schema) and an optional `id`. The schema's
/// `$defs` move to the root, where its `$ref`s expect them.
fn start_tool(entry: &WorkflowCatalogEntry) -> Tool {
    let mut input = entry.description.input_schema.clone();
    let mut definitions = None;
    if let Some(fields) = input.as_object_mut() {
        fields.remove("$schema");
        definitions = fields.remove("$defs");
    }
    let mut root = json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": "The run's id. Generated when omitted."},
            "input": input
        },
        "required": ["input"]
    });
    if let (Some(definitions), Some(fields)) = (definitions, root.as_object_mut()) {
        fields.insert("$defs".to_string(), definitions);
    }
    let signals: Vec<&str> = entry
        .description
        .signals
        .iter()
        .map(|signal| signal.name.as_str())
        .collect();
    let mut description = format!(
        "Start a run of {}. A worker runs it; the result is the run's id.",
        entry.description.id
    );
    if !signals.is_empty() {
        description.push_str(&format!(
            " It accepts the signals {} (use signal_run).",
            signals.join(", ")
        ));
    }
    Tool::new(
        start_tool_name(&entry.description.id),
        description,
        schema(&root),
    )
}

#[derive(Deserialize)]
struct StartArgs {
    id: Option<String>,
    #[serde(default)]
    input: Value,
}

#[derive(Deserialize)]
struct SubmitArgs {
    namespace: String,
    name: String,
    version: String,
    id: Option<String>,
    #[serde(default)]
    input: Value,
    #[serde(default)]
    labels: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    annotations: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct IdArgs {
    id: String,
}

#[derive(Deserialize)]
struct ChangesArgs {
    since: Option<u64>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct SignalArgs {
    id: String,
    signal: String,
    #[serde(default)]
    argument: Value,
}

fn args<T: serde::de::DeserializeOwned>(request: &CallToolRequestParams) -> Result<T, McpError> {
    serde_json::from_value(Value::Object(request.arguments.clone().unwrap_or_default()))
        .map_err(|e| McpError::invalid_params(format!("bad arguments: {e}"), None))
}

fn list_filter(request: &CallToolRequestParams) -> Result<ListFilter, McpError> {
    args::<ListParams>(request)?
        .filter()
        .map_err(|message| McpError::invalid_params(message, None))
}

fn done(value: &Value) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
    result.structured_content = Some(value.clone());
    result
}

fn failed(error: &Error) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(error.to_string())])
}

impl ControlServer {
    async fn run_tool(&self, request: &CallToolRequestParams) -> Result<CallToolResult, McpError> {
        let outcome: Result<Value, Error> = match request.name.as_ref() {
            "submit_run" => {
                let a: SubmitArgs = args(request)?;
                self.control
                    .submit(SubmitRequest {
                        workflow: crate::api::WorkflowId::new(a.namespace, a.name, a.version),
                        id: a.id,
                        input: a.input,
                        labels: a.labels,
                        annotations: a.annotations,
                    })
                    .await
                    .map(|s| json!({"id": s.id, "created": s.created}))
            }
            "get_run" => {
                let a: IdArgs = args(request)?;
                self.control.get(&a.id).await.map(|run| json!(run))
            }
            "list_runs" => {
                let filter = list_filter(request)?;
                self.control.list(&filter).await.map(|page| json!(page))
            }
            "count_runs" => {
                let filter = list_filter(request)?;
                self.control
                    .count(&filter)
                    .await
                    .map(|items| json!({ "items": items }))
            }
            "get_run_history" => {
                let a: IdArgs = args(request)?;
                self.control
                    .history(&a.id)
                    .await
                    .map(|items| json!({ "items": items }))
            }
            "delete_run" => {
                let a: IdArgs = args(request)?;
                self.control
                    .delete(&a.id)
                    .await
                    .map(|deletion| json!({"deleted": deletion == crate::api::Deletion::Deleted}))
            }
            "list_changes" => {
                let a: ChangesArgs = args(request)?;
                self.control
                    .changes(a.since, a.limit.unwrap_or(super::control::CHANGE_PAGE))
                    .await
                    .map(|page| json!(page))
            }
            "signal_run" => {
                let a: SignalArgs = args(request)?;
                self.control
                    .signal(&a.id, &a.signal, a.argument)
                    .await
                    .map(|()| json!({"accepted": true}))
            }
            "list_workflows" => self
                .control
                .workflows()
                .await
                .map(|items| json!({ "items": items })),
            "list_workers" => self
                .control
                .workers()
                .await
                .map(|items| json!({ "items": items })),
            "cancel_run" => {
                let a: IdArgs = args(request)?;
                self.control
                    .cancel(&a.id)
                    .await
                    .map(|()| json!({"accepted": true}))
            }
            other => {
                // A tool for one workflow, as `list_tools` builds them from what workers register.
                let catalog = match self.control.workflows().await {
                    Ok(catalog) => catalog,
                    Err(error) => return Ok(failed(&error)),
                };
                let Some(entry) = catalog
                    .iter()
                    .find(|entry| start_tool_name(&entry.description.id) == other)
                else {
                    return Err(McpError::invalid_params(
                        format!("unknown tool `{other}`"),
                        None,
                    ));
                };
                let a: StartArgs = args(request)?;
                self.control
                    .submit(SubmitRequest {
                        workflow: entry.description.id.clone(),
                        id: a.id,
                        input: a.input,
                        labels: std::collections::BTreeMap::new(),
                        annotations: std::collections::BTreeMap::new(),
                    })
                    .await
                    .map(|s| json!({"id": s.id, "created": s.created}))
            }
        };
        Ok(match outcome {
            Ok(value) => done(&value),
            Err(error) => failed(&error),
        })
    }
}

impl ServerHandler for ControlServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(
                "Start, inspect, list, signal and cancel workflow runs. Runs are executed by workers; a new run is \
                 `pending` until one claims it.",
            )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut all = tools();
        // One tool per workflow a live worker registers. A store that cannot be read leaves the fixed tools.
        if let Ok(catalog) = self.control.workflows().await {
            all.extend(catalog.iter().map(start_tool));
        }
        Ok(ListToolsResult::with_all_items(all))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        self.run_tool(&request).await.map(Into::into)
    }
}
