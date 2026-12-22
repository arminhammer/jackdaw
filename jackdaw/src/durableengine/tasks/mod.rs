use crate::dsl::task::TaskDefinition;

use crate::context::Context;
use crate::output;
use crate::task_ext::TaskDefinitionExt;
use std::collections::HashMap;

use super::{DurableEngine, Result};

// Submodules for individual task types
mod call;
mod emit;
mod for_loop;
mod fork;
mod raise;
mod run;
mod switch;
mod try_catch;
mod wait;

// Re-export task execution methods
pub use call::exec_call_task;
pub use emit::exec_emit_task;
pub use for_loop::exec_for_task;
pub use fork::exec_fork_task;
pub use raise::exec_raise_task;
pub use run::exec_run_task;
pub use switch::exec_switch_task;
pub use try_catch::exec_try_task;
pub use wait::exec_wait_task;

tokio::task_local! {
    /// The JSON pointer of the task running here (see `exec_task`).
    static REFERENCE: String;
}

/// The reference (a JSON pointer into the workflow, such as `/do/1/check/do/0/fetch`) of the task running here, or
/// an empty string outside a task.
pub(crate) fn current_reference() -> String {
    REFERENCE.try_with(Clone::clone).unwrap_or_default()
}

/// The kind of a YAML engine error, for spans.
fn error_kind(error: &super::Error) -> &'static str {
    use super::Error;
    match error {
        Error::WorkflowExecution { .. } => "workflow_execution",
        Error::TaskExecution { .. } => "task_execution",
        Error::Listener { .. } => "listener",
        Error::Configuration { .. } => "configuration",
        Error::Timeout { .. } => "timeout",
        Error::Io { .. } => "io",
        Error::Executor { .. } => "executor",
        Error::Persistence { .. } => "persistence",
        Error::Cache { .. } => "cache",
        Error::Context { .. } => "context",
        Error::Expression { .. } => "expression",
        Error::Serialization { .. } => "serialization",
        Error::ListenerSetup { .. } => "listener_setup",
        #[cfg(feature = "grpc-listener")]
        Error::Protobuf { .. } | Error::ProtobufDescriptor { .. } => "protobuf",
    }
}

impl DurableEngine {
    /// Runs a task in its span. `at` is where it sits in the task that contains it (such as `do/2` or
    /// `fork/branches/0`), from which its reference is made.
    pub(super) async fn exec_task(
        &self,
        at: &str,
        task_name: &str,
        task: &TaskDefinition,
        ctx: &Context,
    ) -> Result<serde_json::Value> {
        use tracing::Instrument;
        let reference = format!("{}/{at}/{task_name}", current_reference());
        let task_type = task.type_name();
        let span = crate::api::observe::yaml_task_span(
            task_name,
            &task_type.to_lowercase(),
            &reference,
            &ctx.metadata.instance_id,
        );
        let started = std::time::Instant::now();
        let result = REFERENCE
            .scope(reference, self.exec_task_in_span(task_name, task, ctx))
            .instrument(span.clone())
            .await;
        let failure = result
            .as_ref()
            .err()
            .map(|error| (error_kind(error), error.to_string()));
        crate::api::observe::yaml_task_ended(
            &span,
            task_name,
            task_type,
            failure
                .as_ref()
                .map(|(kind, message)| (*kind, message.as_str())),
            started.elapsed(),
        );
        result
    }

    /// Main task execution dispatcher
    async fn exec_task_in_span(
        &self,
        task_name: &str,
        task: &TaskDefinition,
        ctx: &Context,
    ) -> Result<serde_json::Value> {
        // Check if workflow is cancelled before executing task
        if ctx.is_cancelled().await {
            let reason = ctx.state.cancellation_reason.read().await.clone();

            // Emit task.cancelled.v1 event
            ctx.services
                .persistence
                .save_event(crate::workflow::WorkflowEvent::TaskCancelled {
                    instance_id: ctx.metadata.instance_id.clone(),
                    task_name: task_name.to_string(),
                    reason: reason.clone(),
                    timestamp: ctx.services.clock.now(),
                })
                .await?;

            return Err(super::Error::WorkflowExecution {
                message: format!(
                    "Workflow cancelled: {}",
                    reason.unwrap_or_else(|| "No reason provided".to_string())
                ),
            });
        }

        // Check if workflow is suspended before executing task
        if ctx.is_suspended().await {
            let reason = ctx.state.suspension_reason.read().await.clone();
            return Err(super::Error::WorkflowExecution {
                message: format!(
                    "Workflow suspended: {}",
                    reason.unwrap_or_else(|| "No reason provided".to_string())
                ),
            });
        }

        // Emit task.created.v1 event
        ctx.services
            .persistence
            .save_event(crate::workflow::WorkflowEvent::TaskCreated {
                instance_id: ctx.metadata.instance_id.clone(),
                task_name: task_name.to_string(),
                task_type: task.type_name().to_string(),
                timestamp: ctx.services.clock.now(),
            })
            .await?;

        // Record task start time for duration calculation (on the engine's clock: `wait` measures from it)
        let task_start_time = self.clock.now();

        // Emit task.started.v1 event
        ctx.services
            .persistence
            .save_event(crate::workflow::WorkflowEvent::TaskStarted {
                instance_id: ctx.metadata.instance_id.clone(),
                task_name: task_name.to_string(),
                input: None,
                timestamp: task_start_time,
            })
            .await?;

        // Format task start
        output::format_task_start(task_name, task.type_name());

        // Show current context
        let current_context = ctx.state.data.read().await.clone();
        output::format_task_context(&current_context);

        // Apply input filtering if specified
        let _has_input_filter = self.apply_input_filter(task, ctx).await?;

        // Show input after filtering
        let input_data = ctx.state.data.read().await.clone();
        output::format_task_input(&input_data);

        // Execute the task
        // Note: We don't restore the original context after input filtering
        // because task outputs (via ctx.merge) should be preserved
        let task_execution_future = async {
            match task {
                TaskDefinition::Call(call_task) => {
                    exec_call_task(self, task_name, call_task, ctx).await
                }
                TaskDefinition::Set(set_task) => {
                    exec_set_task(self, task_name, set_task, ctx).await
                }
                TaskDefinition::Fork(fork_task) => {
                    exec_fork_task(self, task_name, fork_task, ctx).await
                }
                TaskDefinition::Run(run_task) => {
                    exec_run_task(self, task_name, run_task, ctx).await
                }
                TaskDefinition::Do(do_task) => exec_do_task(self, task_name, do_task, ctx).await,
                TaskDefinition::For(for_task) => {
                    exec_for_task(self, task_name, for_task, ctx).await
                }
                TaskDefinition::Switch(switch_task) => {
                    exec_switch_task(self, task_name, switch_task, ctx).await
                }
                TaskDefinition::Raise(raise_task) => {
                    exec_raise_task(self, task_name, raise_task, ctx).await
                }
                TaskDefinition::Try(try_task) => {
                    exec_try_task(self, task_name, try_task, ctx).await
                }
                TaskDefinition::Emit(emit_task) => {
                    exec_emit_task(self, task_name, emit_task, ctx).await
                }
                TaskDefinition::Listen(listen_task) => {
                    exec_listen_task(self, task_name, listen_task, ctx).await
                }
                TaskDefinition::Wait(wait_task) => {
                    exec_wait_task(self, task_name, wait_task, ctx).await
                }
            }
        };

        // Apply task-level timeout if specified
        if let Some(timeout_def) = task.timeout() {
            let timeout_duration = super::timeout::parse_timeout_duration(timeout_def)?;

            match tokio::time::timeout(timeout_duration, task_execution_future).await {
                Ok(result) => result,
                Err(_) => {
                    // Task timed out - emit TaskFaulted event
                    ctx.services
                        .persistence
                        .save_event(crate::workflow::WorkflowEvent::TaskFaulted {
                            instance_id: ctx.metadata.instance_id.clone(),
                            task_name: task_name.to_string(),
                            error: format!(
                                "Task '{}' timed out after {:?}",
                                task_name, timeout_duration
                            ),
                            timestamp: ctx.services.clock.now(),
                        })
                        .await?;

                    Err(super::Error::Timeout {
                        message: format!(
                            "Task '{}' exceeded timeout of {:?}",
                            task_name, timeout_duration
                        ),
                    })
                }
            }
        } else {
            // No timeout specified, execute normally
            task_execution_future.await
        }
    }

    /// Apply input filter to task
    pub(super) async fn apply_input_filter(
        &self,
        task: &TaskDefinition,
        ctx: &Context,
    ) -> Result<bool> {
        if let Some(input) = task.input()
            && let Some(from_expr) = &input.from
            && let Some(expr_str) = from_expr.as_str()
        {
            let current_data = ctx.state.data.read().await.clone();
            // Input filtering can use either:
            // 1. Wrapped expressions: ${ .field } (newer CTK examples)
            // 2. Bare JQ expressions: .field (older examples)
            let filtered = if expr_str.trim().starts_with("${") {
                // Wrapped expression - use evaluate_expression which handles ${ } syntax
                crate::expressions::evaluate_expression(expr_str, &current_data)?
            } else {
                // Bare JQ expression - use evaluate_jq directly
                crate::expressions::evaluate_jq(expr_str, &current_data)?
            };
            *ctx.state.data.write().await = filtered;
            return Ok(true);
        }

        Ok(false)
    }
}

/// Execute a Set task - sets variables in the context
async fn exec_set_task(
    _engine: &DurableEngine,
    _task_name: &str,
    set_task: &crate::dsl::task::SetTaskDefinition,
    ctx: &Context,
) -> Result<serde_json::Value> {
    use crate::dsl::task::SetValue;

    // Get current context data for expression evaluation
    let current_data = ctx.state.data.read().await.clone();

    let task_input = ctx.state.task_input.read().await.clone();

    match &set_task.set {
        SetValue::Map(map) => {
            // Handle map of key-value pairs - evaluate each value
            let mut result_map = serde_json::Map::new();
            for (key, value) in map {
                let evaluated_value = crate::expressions::evaluate_value_with_input(
                    value,
                    &current_data,
                    &task_input,
                )?;
                result_map.insert(key.clone(), evaluated_value);
            }
            Ok(serde_json::Value::Object(result_map))
        }
        SetValue::Expression(expr) => {
            // Handle runtime expression - evaluate it and return the result
            let evaluated_value = crate::expressions::evaluate_expression_with_input(
                expr,
                &current_data,
                &task_input,
            )?;
            Ok(evaluated_value)
        }
    }
}

/// Execute a Do task - sequential execution of subtasks
async fn exec_do_task(
    engine: &DurableEngine,
    _task_name: &str,
    do_task: &crate::dsl::task::DoTaskDefinition,
    ctx: &Context,
) -> Result<serde_json::Value> {
    let mut last_result = serde_json::Value::Null;

    // Execute subtasks sequentially in order
    for (index, entry) in do_task.do_.entries.iter().enumerate() {
        for (subtask_name, subtask) in entry {
            // Box the recursive call to avoid infinite sized future
            let at = format!("do/{index}");
            let result = Box::pin(engine.exec_task(&at, subtask_name, subtask, ctx)).await?;

            // Update task_input for the next subtask
            *ctx.state.task_input.write().await = result.clone();

            // Handle export.as for subtasks (same logic as main execution loop)
            super::export::apply_export_to_context(subtask, &result, ctx).await?;

            last_result = result;
        }
    }

    // Do task returns the last subtask's result
    Ok(last_result)
}

/// Execute a Listen task - listeners are initialized at workflow startup
#[allow(clippy::unnecessary_wraps)]
async fn exec_listen_task(
    engine: &DurableEngine,
    task_name: &str,
    listen_task: &crate::dsl::task::ListenTaskDefinition,
    ctx: &Context,
) -> Result<serde_json::Value> {
    if !super::listeners::is_endpoint(listen_task) {
        return listen_for_events(engine, task_name, listen_task, ctx).await;
    }
    // Listen tasks are initialized at workflow startup via initialize_listeners()
    // The listener is already running in the background.
    // According to the DSL spec, if 'until' is specified with eventConsumptionStrategy 'any',
    // we must keep listening until the condition evaluates to true.
    // If until evaluates to false, we block indefinitely to keep the workflow alive.

    let listen_def = &listen_task.listen;
    if let Some(until_box) = &listen_def.to.until {
        use crate::dsl::event::OneOfEventConsumptionStrategyDefinitionOrExpression;

        // Check if until is an expression (not a strategy with events)
        if let OneOfEventConsumptionStrategyDefinitionOrExpression::Expression(until_expr) =
            until_box.as_ref()
        {
            // Evaluate the until expression
            let current_data = ctx.state.data.read().await.clone();
            let until_value = crate::expressions::evaluate_expression(until_expr, &current_data)?;

            // If until evaluates to false, block indefinitely
            // This keeps the workflow (and container) alive while background listeners process events
            if let Some(false) = until_value.as_bool() {
                tracing::debug!("Blocking forever because until = false");
                use tokio::time::Duration;
                loop {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                }
            } else {
                tracing::debug!(
                    "NOT blocking, until_value.as_bool() = {:?}",
                    until_value.as_bool()
                );
            }
        }
        // Note: If until is a Strategy (not an Expression), we don't block here
        // because the strategy defines events that trigger completion, not a boolean condition
    }

    Ok(serde_json::json!({"status": "already_listening"}))
}

/// A `listen` task for events emitted on this engine: waits for the events its strategy names (`one`, `any` or `all`
/// of the filters) and returns them, as CloudEvents or (with `read: data`) their data.
///
/// A filter's `with` attributes match an event's attribute of the same name: a string is a regular expression the
/// whole attribute must match, a runtime expression is evaluated against the workflow's data and its value matched
/// the same way, and any other value must be equal. Its `correlate` keys extract a value from the event (`from`,
/// evaluated against the event) that must equal `expect` (a constant or a runtime expression), or, without `expect`,
/// the value the first matching event gave.
///
/// A task that resumes after a restart also sees the events emitted since it first started (they are kept in the
/// store), so an event sent while the engine was down is not lost.
async fn listen_for_events(
    engine: &DurableEngine,
    task_name: &str,
    listen_task: &crate::dsl::task::ListenTaskDefinition,
    ctx: &Context,
) -> Result<serde_json::Value> {
    let to = &listen_task.listen.to;
    let (filters, needs_all) = match (&to.one, &to.any, &to.all) {
        (Some(one), None, None) => (vec![one.clone()], false),
        (None, Some(any), None) => (any.clone(), false),
        (None, None, Some(all)) => (all.clone(), true),
        (None, None, None)
        | (Some(_), Some(_), _)
        | (Some(_), _, Some(_))
        | (_, Some(_), Some(_)) => {
            return Err(super::Error::Configuration {
                message: "a listen task names exactly one of `one`, `any` or `all`".to_string(),
            });
        }
    };
    let data = ctx.state.data.read().await.clone();
    let filters = filters
        .iter()
        .map(|filter| CompiledFilter::new(filter, &data))
        .collect::<Result<Vec<_>>>()?;
    let mut matcher = Matcher {
        filters,
        consumed: Vec::new(),
        correlations: HashMap::new(),
        seen: std::collections::HashSet::new(),
    };
    matcher.consumed = vec![None; matcher.filters.len()];
    let done = |matcher: &Matcher| {
        if needs_all {
            matcher.consumed.iter().all(Option::is_some)
        } else {
            matcher.consumed.iter().any(Option::is_some)
        }
    };

    // Subscribed before reading the store, so an event published in between is not missed (it is seen twice, and
    // the second time dropped).
    let mut events = engine.events.subscribe();
    if let Some(since) = ctx.services.history.started_at(task_name) {
        for event in engine.emitted_since(since).await? {
            matcher.offer(&event)?;
            if done(&matcher) {
                break;
            }
        }
    }
    while !done(&matcher) {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                return Err(super::Error::WorkflowExecution {
                    message: "the engine stopped while a listen task waited for events".to_string(),
                });
            }
        };
        matcher.offer(&event)?;
    }
    let read_data = listen_task.listen.read.as_deref() == Some("data");
    Ok(serde_json::Value::Array(
        matcher
            .consumed
            .into_iter()
            .flatten()
            .map(|event| {
                if read_data {
                    event
                        .get("data")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null)
                } else {
                    event
                }
            })
            .collect(),
    ))
}

/// One attribute of a filter's `with`.
enum Expected {
    /// Matches a string attribute that the whole pattern matches.
    Pattern(regex::Regex),
    /// Matches an attribute equal to the value.
    Equal(serde_json::Value),
}

impl Expected {
    fn new(value: &serde_json::Value, data: &serde_json::Value) -> Result<Self> {
        let value = match value.as_str() {
            Some(text) if is_runtime_expression(text) => {
                crate::expressions::evaluate_expression(text, data)?
            }
            Some(_) | None => value.clone(),
        };
        let Some(pattern) = value.as_str() else {
            return Ok(Self::Equal(value));
        };
        let compiled = regex::Regex::new(&format!("^(?:{pattern})$")).map_err(|e| {
            super::Error::Configuration {
                message: format!("`{pattern}` in a listen filter is not a regular expression: {e}"),
            }
        })?;
        Ok(Self::Pattern(compiled))
    }

    fn matches(&self, actual: Option<&serde_json::Value>) -> bool {
        match (self, actual) {
            (Self::Pattern(pattern), Some(serde_json::Value::String(actual))) => {
                pattern.is_match(actual)
            }
            (Self::Equal(expected), Some(actual)) => expected == actual,
            (Self::Pattern(_), Some(_) | None) | (Self::Equal(_), None) => false,
        }
    }
}

fn is_runtime_expression(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("${") && text.ends_with('}')
}

/// A `listen` filter, with its patterns compiled and its expressions evaluated.
struct CompiledFilter {
    with: Vec<(String, Expected)>,
    /// Correlation key, the expression that extracts it from an event, and its expected value if set.
    correlate: Vec<(String, String, Option<serde_json::Value>)>,
}

impl CompiledFilter {
    fn new(
        filter: &crate::dsl::event::EventFilterDefinition,
        data: &serde_json::Value,
    ) -> Result<Self> {
        let with = filter
            .with
            .iter()
            .flatten()
            .map(|(attribute, value)| Ok((attribute.clone(), Expected::new(value, data)?)))
            .collect::<Result<_>>()?;
        let correlate = filter
            .correlate
            .iter()
            .flatten()
            .map(|(key, correlation)| {
                let expect = correlation
                    .expect
                    .as_ref()
                    .map(|expect| crate::expressions::evaluate_expression(expect, data))
                    .transpose()?;
                Ok((key.clone(), correlation.from.clone(), expect))
            })
            .collect::<Result<_>>()?;
        Ok(Self { with, correlate })
    }
}

/// The state of one `listen` task: the event each filter consumed, and the correlation values seen so far.
struct Matcher {
    filters: Vec<CompiledFilter>,
    consumed: Vec<Option<serde_json::Value>>,
    correlations: HashMap<String, serde_json::Value>,
    /// `source` and `id` of the events already offered, so one replayed from the store and also received live counts
    /// once.
    seen: std::collections::HashSet<(String, String)>,
}

impl Matcher {
    /// Gives `event` to the first filter that has not consumed one and matches it.
    fn offer(&mut self, event: &serde_json::Value) -> Result<()> {
        let attribute = |name: &str| {
            event
                .get(name)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let identity = (attribute("source"), attribute("id"));
        if !identity.1.is_empty() && !self.seen.insert(identity) {
            return Ok(());
        }
        for (index, filter) in self.filters.iter().enumerate() {
            if self.consumed.get(index).is_none_or(Option::is_some)
                || !filter
                    .with
                    .iter()
                    .all(|(attribute, expected)| expected.matches(event.get(attribute)))
            {
                continue;
            }
            let mut correlated = Vec::new();
            let mut matches = true;
            for (key, from, expect) in &filter.correlate {
                let value = crate::expressions::evaluate_expression(from, event)?;
                let expected = expect.as_ref().or_else(|| self.correlations.get(key));
                if expected.is_some_and(|expected| *expected != value) {
                    matches = false;
                    break;
                }
                correlated.push((key.clone(), value));
            }
            if !matches {
                continue;
            }
            self.correlations.extend(correlated);
            if let Some(slot) = self.consumed.get_mut(index) {
                *slot = Some(event.clone());
            }
            break;
        }
        Ok(())
    }
}
