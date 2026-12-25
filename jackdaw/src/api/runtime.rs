//! The runtime for Rust workflows: instances, the journal, steps, and replay.
//!
//! A workflow's `#[run]` is ordinary async Rust. To make it durable, every step it takes (a task call, a child
//! workflow, a sleep, a wait for an event, a clock reading) is recorded in a journal as it completes. When an instance
//! has to be rebuilt, `#[run]` runs again from the top: steps that have a record return it, and the first step without
//! one runs live. Step identities are assigned when the step is *created* (in program order), not when it is polled,
//! so parallel combinators such as `futures::try_join!` replay correctly.
#[cfg(feature = "yaml")]
use super::catalog::{CatalogDef, CatalogEntry, EntryKind};
use super::clock::SharedClock;
use super::context::WorkflowContext;
use super::deletion::RunMetadata;
use super::engine::Status;
use super::error::{Divergence, Error, Fault, StepError, error_types};
use super::event::{Event, EventLog};
use super::task::{BoxFuture, NativeTask, Placement, Retry, TaskContext, TaskOptions, TaskTarget};
use super::workflow::{
    Dependency, ReplayMode, RunTarget, SyncWorkflowContext, WorkflowContextView, WorkflowDef,
    WorkflowId,
};
use crate::cache::{CacheEntry, CacheProvider, compute_cache_key};
#[cfg(feature = "yaml")]
use crate::dsl::workflow::WorkflowDefinition;
#[cfg(feature = "yaml")]
use crate::durableengine::DurableEngine;
use crate::persistence::{IndexedRun, PersistenceProvider};
use crate::workflow::WorkflowCheckpoint;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::any::TypeId;
#[cfg(feature = "yaml")]
use std::collections::HashSet;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tracing::Instrument;

/// Call types the engine provides itself; a native task may not take one of these names.
pub(crate) const BUILTIN_CALL_TYPES: &[&str] = &[
    "http",
    "rest",
    "openapi",
    "grpc",
    "asyncapi",
    "python",
    "javascript",
    "a2a",
    "mcp",
];

const INDEX_ID: &str = "__jackdaw_index__";

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------------------------------
// Registry: what the engine knows how to run
// ---------------------------------------------------------------------------------------------------------------

pub(crate) trait Runner: Send + Sync {
    fn spawn(
        &self,
        core: Arc<InstanceCore>,
        input: Value,
    ) -> BoxFuture<'static, Result<Value, Error>>;
}

struct TypedRunner<W>(PhantomData<fn() -> W>);

impl<W: WorkflowDef> Runner for TypedRunner<W> {
    fn spawn(
        &self,
        core: Arc<InstanceCore>,
        input: Value,
    ) -> BoxFuture<'static, Result<Value, Error>> {
        Box::pin(drive::<W>(core, input))
    }
}

pub(crate) struct WorkflowEntry {
    pub id: WorkflowId,
    type_id: TypeId,
    pub replay: ReplayMode,
    explicit: bool,
    pub description: super::registry::WorkflowDescription,
    pub dependencies: Vec<Dependency>,
    pub runner: Arc<dyn Runner>,
}

/// The tasks and workflows registered on an engine. Public only so a workflow can name how to register itself.
#[derive(Default)]
pub struct Registry {
    pub(crate) tasks: HashMap<&'static str, NativeTask>,
    pub(crate) workflows: HashMap<String, WorkflowEntry>,
    pub(crate) errors: Vec<String>,
    /// Test fakes that take the place of registered tasks (see `TestEngineBuilder::replace_task`).
    pub(crate) fakes: Vec<NativeTask>,
    /// Custom call types, by name.
    pub(crate) executors: HashMap<String, Arc<dyn super::executor::Executor>>,
}

impl Registry {
    pub(crate) fn add_executor(
        &mut self,
        name: String,
        executor: Arc<dyn super::executor::Executor>,
    ) {
        if BUILTIN_CALL_TYPES.contains(&name.as_str()) {
            self.errors.push(format!(
                "an executor cannot be named `{name}`: that is a built-in call type"
            ));
        } else if self.executors.insert(name.clone(), executor).is_some() {
            self.errors
                .push(format!("executor `{name}` is registered twice"));
        }
    }

    /// Adds the helper tasks (`jackdaw.shell`, ...) that are not registered already.
    pub(crate) fn add_builtins(&mut self) {
        #[cfg(not(target_family = "wasm"))]
        for task in super::helpers::builtin_tasks() {
            self.tasks.entry(task.name).or_insert(task);
        }
    }

    /// Puts the fakes in place of the tasks they replace.
    pub(crate) fn apply_fakes(&mut self) {
        for fake in self.fakes.drain(..) {
            self.tasks.insert(fake.name, fake);
        }
    }

    pub(crate) fn add_task(&mut self, task: NativeTask) {
        let name = task.name;
        if BUILTIN_CALL_TYPES.contains(&name) {
            self.errors.push(format!(
                "a task cannot be named `{name}`: that is a built-in call type"
            ));
        } else if self.tasks.insert(name, task).is_some() {
            self.errors
                .push(format!("task `{name}` is registered twice"));
        }
    }

    pub(crate) fn add_workflow<W: WorkflowDef>(&mut self, explicit: bool) {
        let id = WorkflowId::of::<W>();
        let key = id.key();
        if let Some(existing) = self.workflows.get_mut(&key) {
            if existing.type_id != TypeId::of::<W>() {
                self.errors
                    .push(format!("two different workflows have the identity {id}"));
            } else if explicit && existing.explicit {
                self.errors
                    .push(format!("workflow {id} is registered twice"));
            } else if explicit {
                existing.explicit = true;
            }
            return;
        }
        let dependencies = W::dependencies();
        let children: Vec<fn(&mut Registry)> = dependencies
            .iter()
            .filter_map(|dependency| match dependency {
                Dependency::Workflow(info) => Some(info.register),
                Dependency::Task(_) => None,
                #[cfg(feature = "yaml")]
                Dependency::CatalogWorkflow { .. } => None,
            })
            .collect();
        self.workflows.insert(
            key,
            WorkflowEntry {
                id,
                type_id: TypeId::of::<W>(),
                replay: W::REPLAY,
                explicit,
                description: super::registry::WorkflowDescription::of::<W>(),
                dependencies,
                runner: Arc::new(TypedRunner::<W>(PhantomData)),
            },
        );
        for register in children {
            register(self);
        }
    }

    /// Checks that everything a registered workflow refers to exists.
    pub(crate) fn validate(
        &self,
        #[cfg(feature = "yaml")] catalogs: &CatalogSet,
    ) -> Result<(), Error> {
        let mut problems = self.errors.clone();
        for entry in self.workflows.values() {
            for dependency in &entry.dependencies {
                match dependency {
                    Dependency::Task(TaskTarget::Native(name))
                        if !self.tasks.contains_key(name) =>
                    {
                        problems.push(format!(
                            "workflow {} calls task `{name}`, which is not registered",
                            entry.id
                        ))
                    }
                    #[cfg(feature = "yaml")]
                    Dependency::Task(TaskTarget::Catalog { name, version })
                    | Dependency::CatalogWorkflow { name, version }
                        if !catalogs.contains(name, version) =>
                    {
                        problems.push(format!(
                            "workflow {} uses catalog entry `{name}:{version}`, which no registered catalog declares",
                            entry.id
                        ));
                    }
                    Dependency::Task(_) | Dependency::Workflow(_) => {}
                    #[cfg(feature = "yaml")]
                    Dependency::CatalogWorkflow { .. } => {}
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Error::invalid(problems.join("; ")))
        }
    }
}

/// Registers workflow `W` (used for child workflows found by the macro).
pub fn register_workflow<W: WorkflowDef>(registry: &mut Registry) {
    registry.add_workflow::<W>(false);
}

// ---------------------------------------------------------------------------------------------------------------
// Catalogs
// ---------------------------------------------------------------------------------------------------------------

#[cfg(feature = "yaml")]
struct BoundEntry {
    source: &'static str,
    entry: CatalogEntry,
}

#[cfg(feature = "yaml")]
#[derive(Default)]
pub(crate) struct CatalogSet {
    entries: HashMap<(String, String), BoundEntry>,
}

#[cfg(feature = "yaml")]
impl CatalogSet {
    pub(crate) fn add<C: CatalogDef>(&mut self) {
        for entry in C::entries() {
            self.entries.insert(
                (entry.name.to_string(), entry.version.to_string()),
                BoundEntry {
                    source: C::SOURCE,
                    entry,
                },
            );
        }
    }

    fn contains(&self, name: &str, version: &str) -> bool {
        self.entries
            .contains_key(&(name.to_string(), version.to_string()))
    }

    fn file_of(source: &str, name: &str, version: &str) -> Option<String> {
        source.strip_prefix("file://").map(|path| {
            format!(
                "{}/{name}/{version}/function.yaml",
                path.trim_end_matches('/')
            )
        })
    }

    /// Every declared entry must exist, and must not contradict the Rust types it is bound to.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        let mut problems = Vec::new();
        for bound in self.entries.values() {
            let (name, version) = (bound.entry.name, bound.entry.version);
            let Some(file) = Self::file_of(bound.source, name, version) else {
                continue; // remote catalogs are checked when first used
            };
            let text = match std::fs::read_to_string(&file) {
                Ok(text) => text,
                Err(_) => {
                    problems.push(format!(
                        "catalog entry `{name}:{version}` was not found at {file}"
                    ));
                    continue;
                }
            };
            let Ok(document) = serde_saphyr::from_str::<Value>(&text) else {
                problems.push(format!(
                    "catalog entry `{name}:{version}` at {file} is not valid YAML"
                ));
                continue;
            };
            let kind = match bound.entry.kind {
                EntryKind::Task => "task",
                EntryKind::Workflow => "workflow",
            };
            if let Some(problem) =
                schema_conflict(name, version, kind, &document, &bound.entry.input_schema)
            {
                problems.push(problem);
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Error::invalid(problems.join("; ")))
        }
    }

    pub(crate) async fn load(
        &self,
        name: &str,
        version: &str,
    ) -> Result<WorkflowDefinition, Error> {
        let Some(bound) = self.entries.get(&(name.to_string(), version.to_string())) else {
            return Err(Error::invalid(format!(
                "no registered catalog declares `{name}:{version}`"
            )));
        };
        let text = if let Some(file) = Self::file_of(bound.source, name, version) {
            crate::blocking::read_to_string(&file).await.map_err(|e| {
                Error::invalid(format!(
                    "cannot read catalog entry `{name}:{version}` at {file}: {e}"
                ))
            })?
        } else {
            let url = format!(
                "{}/functions/{name}/{version}/function.yaml",
                bound.source.trim_end_matches('/')
            );
            crate::net::get_text(&url).await.map_err(|e| {
                Error::Engine(format!(
                    "cannot fetch catalog entry `{name}:{version}` from {url}: {e}"
                ))
            })?
        };
        serde_saphyr::from_str(&text).map_err(|e| {
            Error::invalid(format!(
                "catalog entry `{name}:{version}` is not a valid workflow: {e}"
            ))
        })
    }
}

/// If the entry's input schema requires a property the Rust input type does not have, says so.
#[cfg(feature = "yaml")]
fn schema_conflict(
    name: &str,
    version: &str,
    kind: &str,
    document: &Value,
    rust_input: &Value,
) -> Option<String> {
    let required = document.pointer("/input/schema/required")?.as_array()?;
    let properties = rust_input.get("properties")?.as_object()?;
    required
        .iter()
        .filter_map(Value::as_str)
        .find(|field| !properties.contains_key(*field))
        .map(|field| {
            format!("catalog {kind} `{name}:{version}` requires input `{field}`, which the Rust input type it is bound to does not have")
        })
}

// ---------------------------------------------------------------------------------------------------------------
// The journal
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum JournalStatus {
    /// Requested with `Engine::submit` and not started: no engine has claimed it yet.
    Pending,
    Running,
    Completed,
    Faulted,
    Cancelled,
}

impl JournalStatus {
    /// Whether the instance has not ended: it is waiting to be claimed, or running somewhere.
    pub(crate) fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum Outcome {
    Ok(Value),
    Fault(Fault),
    Timeout(String),
}

impl Outcome {
    fn into_result(self) -> Result<Value, StepError> {
        match self {
            Self::Ok(value) => Ok(value),
            Self::Fault(fault) => Err(StepError::Fault(fault)),
            Self::Timeout(detail) => Err(StepError::Timeout { detail }),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StepRecord {
    pub kind: String,
    pub name: String,
    pub ordinal: usize,
    pub input_hash: String,
    pub call_site: String,
    pub outcome: Outcome,
    /// Position in the instance's history: every record and every signal takes the next number. Replay uses it to
    /// apply signals at the point where they originally arrived.
    #[serde(default)]
    pub order: u64,
}

/// A signal as it was delivered, with its position in the history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SignalRecord {
    pub name: String,
    pub argument: Value,
    /// Set when this was an accepted `#[update]`: its id (for idempotency) and the result the caller got.
    #[serde(default)]
    pub update: Option<UpdateRecord>,
    /// 0 for journals written before signals were ordered: those are applied before `#[run]` starts.
    #[serde(default)]
    pub order: u64,
}

/// One change to an instance's journal, as it is appended to the store's journal log. Appending these instead of
/// rewriting the journal keeps the cost of a step independent of how many steps came before it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "entry")]
pub(crate) enum LogEntry {
    Step { key: usize, record: StepRecord },
    Signal(SignalRecord),
    Delivered { name: String, payload: Value },
    Consumed { name: String },
    Deadline { key: String, at: DateTime<Utc> },
    DeadlineCleared { key: String },
    Patch { id: String, applies: bool },
    NewRun { run: u32, input: Value },
}

/// The checkpoint that stores `snapshot`, a journal's header, for instance `id`.
pub(crate) fn journal_checkpoint(
    id: &str,
    snapshot: &Journal,
    codec: Option<&dyn super::codec::PayloadCodec>,
) -> Result<WorkflowCheckpoint, Error> {
    let current_task = snapshot
        .steps
        .values()
        .next_back()
        .map(|record| record.name.clone())
        .unwrap_or_default();
    let data = serde_json::to_value(snapshot)
        .map_err(|e| Error::Engine(format!("the journal could not be serialized: {e}")))?;
    let data = super::codec::encode(codec, &data)?;
    Ok(WorkflowCheckpoint {
        instance_id: id.to_string(),
        current_task,
        data: json!({ "jackdaw_native": data, "journal_format": JOURNAL_FORMAT }),
        timestamp: Utc::now(),
    })
}

/// The checkpoint format: 2 keeps steps, signals, events and deadlines in the journal log.
const JOURNAL_FORMAT: u64 = 2;

/// The part of a [`SignalRecord`] that only an update has.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UpdateRecord {
    pub id: Option<String>,
    pub result: Value,
}

/// How an instance ended, when it did not complete.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum Failure {
    Fault(Fault),
    Timeout(String),
    Cancelled,
    Engine(String),
}

impl Failure {
    pub(crate) fn of(error: &Error) -> Self {
        match error {
            Error::Faulted(fault) => Self::Fault(fault.clone()),
            Error::Timeout { detail } => Self::Timeout(detail.clone()),
            Error::Cancelled => Self::Cancelled,
            other @ (Error::Invalid(_)
            | Error::NonDeterminism(_)
            | Error::Persistence(_)
            | Error::Cache(_)
            | Error::NotFound(_)
            | Error::Engine(_)
            | Error::Rejected(_)) => Self::Engine(other.to_string()),
        }
    }

    pub(crate) fn to_error(&self) -> Error {
        match self {
            Self::Fault(fault) => Error::Faulted(fault.clone()),
            Self::Timeout(detail) => Error::Timeout {
                detail: detail.clone(),
            },
            Self::Cancelled => Error::Cancelled,
            Self::Engine(message) => Error::Engine(message.clone()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Journal {
    pub workflow: WorkflowId,
    pub input: Value,
    pub status: JournalStatus,
    pub steps: BTreeMap<usize, StepRecord>,
    pub signals: Vec<SignalRecord>,
    pub patches: BTreeMap<String, bool>,
    pub result: Option<Value>,
    /// Why the instance did not complete.
    #[serde(default)]
    pub failure: Option<Failure>,
    /// The instance that runs this one as a child step.
    #[serde(default)]
    pub parent: Option<String>,
    /// Absolute deadlines of durable timers and step timeouts that are in progress, by step key.
    #[serde(default)]
    pub deadlines: BTreeMap<String, DateTime<Utc>>,
    /// Events that were sent to the instance and not yet consumed by a `wait_for_event`.
    #[serde(default)]
    pub inbox: BTreeMap<String, VecDeque<Value>>,
    /// The last history position handed out (see [`StepRecord::order`]).
    #[serde(default)]
    pub history: u64,
    /// The position the next journal-log record gets in the store.
    #[serde(default)]
    pub log_next: u64,
    /// Whether this journal's content is already in the store's journal log (it was loaded from it).
    #[serde(skip)]
    pub logged: bool,
    /// A journal for an instance that does not exist in the store yet (made by `Journal::new`).
    #[serde(skip)]
    pub fresh: bool,
    /// Which run of the instance this journal belongs to (0 or 1: the first; see `continue_as_new`).
    #[serde(default)]
    pub run: u32,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    /// Labels and annotations given when the run was submitted.
    #[serde(default, skip_serializing_if = "RunMetadata::is_empty")]
    pub meta: RunMetadata,
    /// The input of the first run, once `continue_as_new` has replaced [`input`](Self::input).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_input: Option<Value>,
}

impl Journal {
    pub(crate) fn new(workflow: WorkflowId, input: Value) -> Self {
        Self {
            workflow,
            input,
            status: JournalStatus::Running,
            steps: BTreeMap::new(),
            signals: Vec::new(),
            patches: BTreeMap::new(),
            result: None,
            failure: None,
            parent: None,
            deadlines: BTreeMap::new(),
            inbox: BTreeMap::new(),
            history: 0,
            log_next: 0,
            logged: false,
            fresh: true,
            run: 1,
            created_at: None,
            updated_at: None,
            meta: RunMetadata::default(),
            first_input: None,
        }
    }

    /// A journal for an instance that was requested and has not started: it holds the workflow and its input, and
    /// whichever engine claims it runs it.
    pub(crate) fn pending(workflow: WorkflowId, input: Value) -> Self {
        let mut journal = Self::new(workflow, input);
        journal.status = JournalStatus::Pending;
        journal
    }

    fn next_order(&mut self) -> u64 {
        self.history = self.history.saturating_add(1);
        self.history
    }

    /// Records a step. Strict replay finds records by position, so the position is the key. Lenient replay finds them
    /// by kind, name and ordinal, so a new record takes a fresh key instead of overwriting an older step's record.
    fn insert(&mut self, mode: ReplayMode, seq: usize, mut record: StepRecord) -> LogEntry {
        record.order = self.next_order();
        let key = match mode {
            ReplayMode::Strict => seq,
            ReplayMode::Lenient => self
                .steps
                .keys()
                .next_back()
                .map_or(0, |last| last.saturating_add(1)),
        };
        self.steps.insert(key, record.clone());
        LogEntry::Step { key, record }
    }

    /// Reads a journal stored before the journal log existed (everything in one checkpoint).
    fn from_checkpoint(checkpoint: &WorkflowCheckpoint) -> Option<Self> {
        serde_json::from_value(checkpoint.data.get("jackdaw_native")?.clone()).ok()
    }

    /// The journal without the parts that live in the journal log: what the checkpoint stores.
    fn header(&self) -> Self {
        // Built field by field: cloning the whole journal here would make every write cost as much as the history.
        Self {
            workflow: self.workflow.clone(),
            input: self.input.clone(),
            status: self.status,
            steps: BTreeMap::new(),
            signals: Vec::new(),
            patches: BTreeMap::new(),
            result: self.result.clone(),
            failure: self.failure.clone(),
            parent: self.parent.clone(),
            deadlines: BTreeMap::new(),
            inbox: BTreeMap::new(),
            history: self.history,
            log_next: self.log_next,
            logged: self.logged,
            fresh: false,
            run: self.run,
            created_at: self.created_at,
            updated_at: self.updated_at,
            meta: self.meta.clone(),
            first_input: self.first_input.clone(),
        }
    }

    /// Log entries that recreate this journal's content (for a journal that is not in the log yet).
    fn entries(&self) -> Vec<LogEntry> {
        let mut entries: Vec<LogEntry> = self
            .steps
            .iter()
            .map(|(key, record)| LogEntry::Step {
                key: *key,
                record: record.clone(),
            })
            .collect();
        entries.extend(self.signals.iter().cloned().map(LogEntry::Signal));
        entries.extend(self.patches.iter().map(|(id, applies)| LogEntry::Patch {
            id: id.clone(),
            applies: *applies,
        }));
        entries.extend(self.deadlines.iter().map(|(key, at)| LogEntry::Deadline {
            key: key.clone(),
            at: *at,
        }));
        for (name, queue) in &self.inbox {
            entries.extend(queue.iter().map(|payload| LogEntry::Delivered {
                name: name.clone(),
                payload: payload.clone(),
            }));
        }
        entries
    }

    /// Folds the store's journal log into this header.
    fn apply_log(&mut self, records: Vec<crate::persistence::JournalRecord>) -> Result<(), Error> {
        for (position, body) in records {
            let entry: LogEntry = serde_json::from_value(body).map_err(|e| {
                Error::Engine(format!("journal record {position} cannot be read: {e}"))
            })?;
            self.log_next = self.log_next.max(position.saturating_add(1));
            match entry {
                LogEntry::Step { key, record } => {
                    self.history = self.history.max(record.order);
                    self.steps.insert(key, record);
                }
                LogEntry::Signal(signal) => {
                    self.history = self.history.max(signal.order);
                    self.signals.push(signal);
                }
                LogEntry::Delivered { name, payload } => {
                    self.inbox.entry(name).or_default().push_back(payload);
                }
                LogEntry::Consumed { name } => {
                    if let Some(queue) = self.inbox.get_mut(&name) {
                        queue.pop_front();
                        if queue.is_empty() {
                            self.inbox.remove(&name);
                        }
                    }
                }
                LogEntry::Deadline { key, at } => {
                    self.deadlines.insert(key, at);
                }
                LogEntry::DeadlineCleared { key } => {
                    self.deadlines.remove(&key);
                }
                LogEntry::Patch { id, applies } => {
                    self.patches.insert(id, applies);
                }
                LogEntry::NewRun { .. } => {
                    // The header already describes the newest run; everything before this marker belongs to an
                    // older run (normally pruned already).
                    self.steps.clear();
                    self.signals.clear();
                    self.patches.clear();
                    self.deadlines.retain(|key, _| key == WORKFLOW_DEADLINE);
                }
            }
        }
        self.logged = true;
        Ok(())
    }

    /// The instance's outcome, if it has ended.
    pub(crate) fn ended(&self) -> Option<Result<Value, Error>> {
        match self.status {
            JournalStatus::Pending | JournalStatus::Running => None,
            JournalStatus::Completed => Some(Ok(self.result.clone().unwrap_or(Value::Null))),
            JournalStatus::Cancelled => Some(Err(Error::Cancelled)),
            JournalStatus::Faulted => Some(Err(self.failure.as_ref().map_or_else(
                || Error::Engine("the workflow failed".to_string()),
                Failure::to_error,
            ))),
        }
    }
}

fn hash_of(value: &Value) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn site(location: &Location<'_>) -> String {
    format!("{}:{}", location.file(), location.line())
}

/// A copy of an instance's result for one more waiter. `Error` is not `Clone` because two variants wrap store errors;
/// those are passed on as their message.
pub(crate) fn duplicate(result: &Result<Value, Error>) -> Result<Value, Error> {
    match result {
        Ok(value) => Ok(value.clone()),
        Err(error) => Err(match error {
            Error::Faulted(fault) => Error::Faulted(fault.clone()),
            Error::Cancelled => Error::Cancelled,
            Error::Timeout { detail } => Error::Timeout {
                detail: detail.clone(),
            },
            Error::Invalid(message) => Error::Invalid(message.clone()),
            Error::Rejected(message) => Error::Rejected(message.clone()),
            Error::NonDeterminism(divergence) => Error::NonDeterminism(divergence.clone()),
            Error::Persistence(source) => {
                Error::Persistence(crate::persistence::Error::Persistence {
                    message: source.to_string(),
                })
            }
            Error::Cache(source) => Error::Cache(crate::cache::Error::Cache {
                message: source.to_string(),
            }),
            Error::NotFound(message) => Error::NotFound(message.clone()),
            Error::Engine(message) => Error::Engine(message.clone()),
        }),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Shared engine state
// ---------------------------------------------------------------------------------------------------------------

/// The YAML interpreter's part of an engine: the interpreter, and the catalogs (whose entries are YAML). Empty without
/// the `yaml` feature.
pub(crate) struct YamlRuntime {
    #[cfg(feature = "yaml")]
    pub catalogs: CatalogSet,
    #[cfg(feature = "yaml")]
    pub legacy: DurableEngine,
}

pub(crate) struct Shared {
    pub persistence: Arc<dyn PersistenceProvider>,
    pub cache: Arc<dyn CacheProvider>,
    pub registry: Registry,
    #[cfg_attr(not(feature = "yaml"), allow(dead_code))]
    pub yaml: YamlRuntime,
    /// The listeners this engine serves (see `EngineBuilder::listener`).
    #[cfg(any(feature = "http-listener", feature = "grpc-listener"))]
    pub listeners: Mutex<Vec<Arc<super::listener::Serving>>>,
    pub self_replay: bool,
    pub clock: SharedClock,
    pub codec: Option<Arc<dyn super::codec::PayloadCodec>>,
    instances: Mutex<HashMap<String, Arc<InstanceCore>>>,
    /// One gate for each instance being launched: a launch awaits (the store, the lease) between looking for the
    /// instance and listing it, so without a gate two launches of one id would both start it.
    launching: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    running: Mutex<Vec<JoinHandle<()>>>,
    index: tokio::sync::Mutex<()>,
    /// Serializes starts by id, so two concurrent `execute_with_id` calls create one instance.
    pub starts: tokio::sync::Mutex<()>,
    /// Task steps running right now (shutdown waits for them).
    pub active_tasks: Arc<ActiveTasks>,
    /// Set by `Engine::shutdown`: no new work is accepted.
    pub shutting_down: std::sync::atomic::AtomicBool,
    /// How long finished instances are kept (see `Engine::sweep`).
    pub retention: Option<Duration>,
    /// Test hook: after this many more live steps are recorded, every instance is abandoned (a simulated crash).
    pub crash_after: Mutex<Option<usize>>,
    /// Wakes the schedules when one is paused, resumed or removed.
    pub schedules_changed: Arc<Notify>,
    /// Several engines share the store: instances are leased (see `EngineBuilder::lease`).
    pub leasing: Option<Leasing>,
    /// How many calls of some tasks may run at once (see `EngineBuilder::limit`).
    pub limits: Arc<super::limits::Limits>,
    /// Whether step payloads go on spans (see `EngineBuilder::trace_payloads`).
    pub payloads: super::observe::Payloads,
    /// Where the branches of a fan-out run. Unset: in the worker (and `Engine::serve` sets it to a subprocess).
    pub remote_tasks: OnceLock<super::remote::RemoteMode>,
    /// Identifies the store `persistence` wraps (see `register_on_store`).
    store_address: usize,
}

/// Engines on a store without leases must be alone on it. Within a process that is checked: each engine records
/// the store it uses here.
static ENGINES_BY_STORE: Mutex<Vec<(usize, Weak<Shared>)>> = Mutex::new(Vec::new());

fn store_address(shared: &Shared) -> usize {
    shared.store_address
}

/// Records which store `shared` uses, failing if that store is in use by an engine it may not share it with: two
/// engines can share a store only if both hold leases. A dropped engine can take a moment to let go of its store
/// (its instance tasks are stopping), so a conflict is re-checked for up to half a second.
pub(crate) fn register_on_store(shared: &Arc<Shared>) -> Result<(), Error> {
    let address = store_address(shared);
    let started = std::time::Instant::now();
    loop {
        let conflict = {
            let mut engines = lock(&ENGINES_BY_STORE);
            engines.retain(|(_, engine)| engine.strong_count() > 0);
            let conflict = engines.iter().any(|(other, engine)| {
                *other == address
                    && engine
                        .upgrade()
                        .is_some_and(|other| other.leasing.is_none() || shared.leasing.is_none())
            });
            if !conflict {
                engines.push((address, Arc::downgrade(shared)));
            }
            conflict
        };
        if !conflict {
            return Ok(());
        }
        if started.elapsed() > Duration::from_millis(500) {
            return Err(Error::invalid(
                "the store is already in use by another engine: engines can share a store only with `lease` on \
                 (and a store that supports leases)",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Delivers messages from other engines and renews this engine's leases, until the engine is dropped.
pub(crate) async fn tend_leases(shared: Weak<Shared>) {
    let mut renewed = std::time::Instant::now();
    loop {
        let (poll, ttl, owner) = {
            let Some(shared) = shared.upgrade() else {
                return;
            };
            let Some(leasing) = &shared.leasing else {
                return;
            };
            (leasing.poll, leasing.ttl, leasing.owner.clone())
        };
        let asleep = std::time::Instant::now();
        tokio::time::sleep(poll).await;
        // Waking this late means the runtime's threads were busy elsewhere, and the leases went unrenewed meanwhile:
        // long enough, and another engine takes the instances over.
        let overslept = asleep.elapsed().saturating_sub(poll);
        super::observe::lease_tended(overslept);
        if overslept > ttl.checked_div(4).unwrap_or_default() {
            tracing::warn!(
                engine = %owner,
                late_ms = u64::try_from(overslept.as_millis()).unwrap_or(u64::MAX),
                lease_ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX),
                "lease renewal ran late: the async runtime's threads were busy for {overslept:?} (leases last \
                 {ttl:?}), so another engine may take this engine's instances over. Code that blocks or computes for \
                 long in an async task holds a runtime thread; make it a `#[task(blocking)]` task instead"
            );
        }
        let Some(shared) = shared.upgrade() else {
            return;
        };
        match shared.persistence.take_messages(&owner).await {
            Ok(messages) => {
                for (id, message) in messages {
                    shared.deliver_message(&id, message).await;
                }
            }
            Err(error) => tracing::warn!(%error, "messages from other engines could not be read"),
        }
        if renewed.elapsed() >= ttl.checked_div(3).unwrap_or_default() {
            shared.renew_leases().await;
            renewed = std::time::Instant::now();
        }
    }
}

/// How an engine that shares its store with others holds its instances.
#[derive(Debug, Clone)]
pub(crate) struct Leasing {
    /// This engine's id, the owner of its leases.
    pub owner: String,
    /// How long a lease lasts unless renewed.
    pub ttl: Duration,
    /// How often the engine looks for messages (signals sent through other engines) and renews its leases.
    pub poll: Duration,
    /// How long an instance claimed by `serve` has to be idle before the engine parks it (`None`: never).
    pub park_after: Option<Duration>,
}

/// A message for an instance, left in the store by an engine that does not run it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Message {
    Signal { name: String, argument: Value },
    Event { name: String, payload: Value },
    Cancel,
}

/// Counts running task steps and wakes shutdown when the count drops.
#[derive(Debug, Default)]
pub(crate) struct ActiveTasks {
    count: AtomicUsize,
    changed: Notify,
}

impl ActiveTasks {
    pub(crate) fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    pub(crate) async fn changed(&self) {
        self.changed.notified().await;
    }
}

/// Holds one running task step in the count (without holding the engine).
struct ActiveTask(Arc<ActiveTasks>);

impl ActiveTask {
    fn start(tasks: Arc<ActiveTasks>) -> Self {
        tasks.count.fetch_add(1, Ordering::SeqCst);
        super::observe::tasks_active(1.0);
        Self(tasks)
    }
}

impl Drop for ActiveTask {
    fn drop(&mut self) {
        super::observe::tasks_active(-1.0);
        self.0.count.fetch_sub(1, Ordering::SeqCst);
        self.0.changed.notify_waiters();
    }
}

/// A launch's turn for its instance (see [`Shared::launch_gate`]). The gate leaves the map when nobody else waits.
struct LaunchGate<'a> {
    held: Option<tokio::sync::OwnedMutexGuard<()>>,
    shared: &'a Shared,
    id: String,
}

impl Drop for LaunchGate<'_> {
    fn drop(&mut self) {
        let mut launching = lock(&self.shared.launching);
        // The guard still holds its reference, which makes two with the map's: a waiter would make three.
        if let Some(gate) = launching.get(&self.id)
            && Arc::strong_count(gate) <= 2
        {
            launching.remove(&self.id);
        }
        drop(self.held.take());
    }
}

impl Drop for Shared {
    /// Dropping the engine abandons its instances: they are stopped without a terminal record, so a new engine over
    /// the same store can resume them.
    fn drop(&mut self) {
        for handle in lock(&self.running).drain(..) {
            handle.abort();
        }
        #[cfg(any(feature = "http-listener", feature = "grpc-listener"))]
        for listener in lock(&self.listeners).drain(..) {
            listener.abort();
        }
    }
}

/// An instance that has been started.
pub(crate) struct Launched {
    pub core: Arc<InstanceCore>,
}

/// One instance found by [`Shared::summaries`].
#[derive(Debug, Clone)]
pub(crate) struct Summary {
    pub id: String,
    pub journal: Journal,
}

impl Shared {
    pub(crate) fn new(
        persistence: Arc<dyn PersistenceProvider>,
        cache: Arc<dyn CacheProvider>,
        registry: Registry,
        yaml: YamlRuntime,
        self_replay: bool,
        clock: SharedClock,
        codec: Option<Arc<dyn super::codec::PayloadCodec>>,
    ) -> Self {
        let store_address = Arc::as_ptr(&persistence).cast::<()>().addr();
        Self {
            persistence: super::observe::traced_store(persistence, false),
            store_address,
            cache,
            registry,
            yaml,
            #[cfg(any(feature = "http-listener", feature = "grpc-listener"))]
            listeners: Mutex::new(Vec::new()),
            self_replay,
            clock,
            codec,
            instances: Mutex::new(HashMap::new()),
            launching: Mutex::new(HashMap::new()),
            running: Mutex::new(Vec::new()),
            index: tokio::sync::Mutex::new(()),
            starts: tokio::sync::Mutex::new(()),
            active_tasks: Arc::new(ActiveTasks::default()),
            shutting_down: std::sync::atomic::AtomicBool::new(false),
            retention: None,
            schedules_changed: Arc::new(Notify::new()),
            crash_after: Mutex::new(None),
            leasing: None,
            limits: Arc::default(),
            payloads: super::observe::Payloads::default(),
            remote_tasks: OnceLock::new(),
        }
    }

    pub(crate) fn find_workflow(&self, id: &WorkflowId) -> Result<&WorkflowEntry, Error> {
        self.registry.workflows.get(&id.key()).ok_or_else(|| {
            Error::invalid(format!(
                "workflow {id} is not registered; add it with `EngineBuilder::workflow`"
            ))
        })
    }

    /// The instance if it is running in this engine.
    pub(crate) fn instance(&self, id: &str) -> Option<Arc<InstanceCore>> {
        lock(&self.instances).get(id).cloned()
    }

    /// Waits for the turn to launch instance `id`, which lasts until the returned guard is dropped.
    async fn launch_gate(&self, id: &str) -> LaunchGate<'_> {
        let gate = Arc::clone(lock(&self.launching).entry(id.to_string()).or_default());
        LaunchGate {
            held: Some(gate.lock_owned().await),
            shared: self,
            id: id.to_string(),
        }
    }

    /// Lists the instance as running here. Before its task is spawned: the task forgets it when it ends, which it may do
    /// before `spawn` returns.
    fn remember(&self, core: &Arc<InstanceCore>) {
        lock(&self.instances).insert(core.id.clone(), Arc::clone(core));
    }

    /// Keeps the handle of an instance's task, so that the engine can stop it.
    fn track(&self, handle: JoinHandle<()>) {
        let mut running = lock(&self.running);
        running.retain(|handle| !handle.is_finished());
        running.push(handle);
    }

    pub(crate) fn forget(&self, id: &str) {
        lock(&self.instances).remove(id);
    }

    /// Takes or renews the lease on `id` for this engine. `Ok(None)` when this engine holds it (or leases are off),
    /// `Ok(Some(owner))` when another engine does.
    pub(crate) async fn take_lease(
        &self,
        id: &str,
    ) -> Result<Option<(String, DateTime<Utc>)>, Error> {
        let Some(leasing) = &self.leasing else {
            return Ok(None);
        };
        let now = self.clock.now();
        let until = super::clock::after(now, leasing.ttl);
        let lease = self
            .persistence
            .acquire_lease(id, &leasing.owner, now, until)
            .await?;
        if lease.owner == leasing.owner {
            if let Some(core) = self.instance(id) {
                *lock(&core.lease_until) = Some(lease.expires_at);
            }
            Ok(None)
        } else {
            Ok(Some((lease.owner, lease.expires_at)))
        }
    }

    /// Delivers a message another engine left for one of this engine's instances.
    pub(crate) async fn deliver_message(&self, id: &str, message: Value) {
        let Some(core) = self.instance(id) else {
            // Not running here (yet): leave it for whoever runs the instance.
            if let Err(error) = self.persistence.post_message(id, message).await {
                tracing::warn!(instance.id = %id, %error, "a message could not be put back");
            }
            return;
        };
        match serde_json::from_value::<Message>(message) {
            Ok(Message::Signal { name, argument }) => {
                if let Err(error) = core.deliver_signal(&name, argument).await {
                    tracing::warn!(instance.id = %id, signal = %name, %error, "a signal from another engine failed");
                }
            }
            Ok(Message::Event { name, payload }) => {
                if let Err(error) = core.deliver_event(&name, payload).await {
                    tracing::warn!(instance.id = %id, event = %name, %error, "an event from another engine failed");
                }
            }
            Ok(Message::Cancel) => {
                core.request_cancel();
                self.cancel(id);
            }
            Err(error) => {
                tracing::warn!(instance.id = %id, %error, "an unreadable message was dropped")
            }
        }
    }

    /// Renews the leases of this engine's running instances; an instance whose lease another engine took is stopped.
    pub(crate) async fn renew_leases(&self) {
        let owner = self
            .leasing
            .as_ref()
            .map(|leasing| leasing.owner.as_str())
            .unwrap_or_default();
        let span = super::observe::lease_span("renew", owner);
        async {
            let cores: Vec<Arc<InstanceCore>> =
                lock(&self.instances).values().cloned().collect();
            let mut held = 0usize;
            for core in cores {
                let leased = !core.ephemeral || core.leased.load(Ordering::SeqCst);
                if !leased || core.remote.get().is_some() || core.has_ended() {
                    continue;
                }
                let result = match self.take_lease(&core.id).await {
                    Ok(None) => {
                        held = held.saturating_add(1);
                        "renewed"
                    }
                    Ok(Some((holder, _))) => {
                        core.lose_lease(&holder);
                        "lost"
                    }
                    Err(error) => {
                        tracing::warn!(instance.id = %core.id, %error, "a lease could not be renewed");
                        "error"
                    }
                };
                super::observe::lease_renewed(result);
            }
            tracing::Span::current().record("lease.instances", held);
            super::observe::leases_held(held);
        }
        .instrument(span)
        .await;
    }

    /// Test hook: abandons every instance once `steps` more live steps are recorded.
    pub(crate) fn crash_after_steps(&self, steps: usize) {
        *lock(&self.crash_after) = Some(steps);
    }

    /// Test hook: counts down the live steps recorded; true when the count runs out and the engine should "crash".
    pub(crate) fn step_recorded(&self) -> bool {
        let mut left = lock(&self.crash_after);
        match left.as_mut() {
            Some(n) if *n <= 1 => {
                *left = None;
                true
            }
            Some(n) => {
                *n = n.saturating_sub(1);
                false
            }
            None => false,
        }
    }

    /// Stops every instance task without ending the instances (their journals stay "running"), and returns the ids of
    /// the instances this engine was running.
    pub(crate) fn abandon_all(&self) -> Vec<String> {
        for handle in lock(&self.running).drain(..) {
            handle.abort();
        }
        let mut instances = lock(&self.instances);
        let ids = instances.keys().cloned().collect();
        instances.clear();
        ids
    }

    /// Parks the instances this engine claimed that have been idle for `after` (see `EngineBuilder::park_idle_after`).
    ///
    /// An instance is idle when no step is working, nothing arrived for it in that time, and it waits for a timer
    /// that is not due within `after` or for a signal. Its task is stopped, its journal is already in the store, and
    /// its lease is exchanged for one that nobody holds until the timer is due (or a message arrives). Any worker can
    /// then claim it and resume it from its journal.
    pub(crate) async fn park_idle(&self, after: Duration) {
        let Some(leasing) = &self.leasing else {
            return;
        };
        if !self.persistence.supports_parking() {
            return;
        }
        let candidates: Vec<Arc<InstanceCore>> = lock(&self.instances)
            .values()
            .filter(|core| core.parking.parkable.load(Ordering::SeqCst))
            .cloned()
            .collect();
        for core in candidates {
            self.park_instance(&core, after, &leasing.owner).await;
        }
    }

    async fn park_instance(&self, core: &Arc<InstanceCore>, after: Duration, owner: &str) {
        let parking = &core.parking;
        if core.ephemeral
            || core.has_ended()
            || core.cancel_requested()
            || core.lost.load(Ordering::SeqCst)
            || core.remote.get().is_some()
            || core.is_parked()
            || parking.busy_steps.load(Ordering::SeqCst) > 0
            || lock(&parking.last_active).elapsed() < after
            || !lock(&core.pending_signals).is_empty()
        {
            return;
        }
        let seen = parking.epoch.load(Ordering::SeqCst);
        let wake_at = {
            let journal = lock(&core.journal);
            if journal.status != JournalStatus::Running || journal.parent.is_some() {
                return;
            }
            journal.deadlines.values().min().copied()
        };
        if let Some(wake) = wake_at
            && wake.signed_duration_since(self.clock.now())
                < chrono::Duration::from_std(after).unwrap_or(chrono::Duration::MAX)
        {
            // The timer fires soon: not worth leaving for.
            return;
        }
        if core.persist().await.is_err() {
            return;
        }
        // From here, messages for the instance go to the store. One that arrived since `seen` was counted: do not park.
        parking.parked.store(true, Ordering::SeqCst);
        if parking.epoch.load(Ordering::SeqCst) != seen
            || parking.busy_steps.load(Ordering::SeqCst) > 0
        {
            parking.parked.store(false, Ordering::SeqCst);
            return;
        }
        if let Some(abort) = core.abort.get() {
            abort.abort();
        }
        self.forget(&core.id);
        if let Err(error) = self.persistence.park(&core.id, owner, wake_at).await {
            tracing::warn!(instance.id = %core.id, %error, "an instance could not be parked; letting it go instead");
            self.yield_lease(&core.id).await;
        }
        super::observe::instance_parked(&core.workflow);
    }

    /// Gives up this engine's lease on `id`, so that another engine can take the instance over without waiting for the
    /// lease to run out. Does nothing when leases are off.
    pub(crate) async fn release_lease(&self, id: &str) {
        let Some(leasing) = &self.leasing else {
            return;
        };
        if let Err(error) = self.persistence.release_lease(id, &leasing.owner).await {
            tracing::warn!(instance.id = %id, %error, "a lease could not be released");
        }
    }

    /// Gives up this engine's lease on `id` but leaves the instance on offer, so that the next worker to look takes it
    /// (the instance has not ended). Does nothing when leases are off.
    pub(crate) async fn yield_lease(&self, id: &str) {
        let Some(leasing) = &self.leasing else {
            return;
        };
        if let Err(error) = self.persistence.yield_lease(id, &leasing.owner).await {
            tracing::warn!(instance.id = %id, %error, "a lease could not be yielded");
        }
    }

    /// Puts the run in the store's change feed. Returns whether that worked: after a run's last change, its lease is
    /// kept when it did not, so that another claim records it.
    pub(crate) async fn record_change(&self, id: &str, run: &IndexedRun) -> bool {
        match self.persistence.record_change(id, run).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(instance.id = %id, %error, "a change could not be recorded");
                false
            }
        }
    }

    /// What the store's run index keeps about the run with this journal.
    pub(crate) fn indexed_run(&self, journal: &Journal) -> IndexedRun {
        IndexedRun {
            namespace: journal.workflow.namespace.clone(),
            name: journal.workflow.name.clone(),
            version: journal.workflow.version.clone(),
            status: Status::from(journal.status).name().to_string(),
            started_at: journal.created_at.unwrap_or_else(|| self.clock.now()),
        }
    }

    /// Records a request to run `workflow` as instance `id`, without running it. Returns whether it was recorded now
    /// (`false`: the instance already exists).
    pub(crate) async fn submit(
        &self,
        workflow: WorkflowId,
        id: &str,
        input: Value,
        meta: RunMetadata,
    ) -> Result<bool, Error> {
        let now = self.clock.now();
        let mut journal = Journal::pending(workflow.clone(), input);
        journal.meta = meta;
        journal.created_at = Some(now);
        journal.updated_at = Some(now);
        // An empty log: later records are appended to it.
        journal.logged = true;
        let checkpoint = journal_checkpoint(id, &journal.header(), self.codec.as_deref())?;
        if self.persistence.create_checkpoint(checkpoint).await? {
            if self.persistence.list_instances().await?.is_none() {
                self.add_to_index(id).await?;
            }
            // So that workers find it with a query. If this fails the instance is still stored: a worker's
            // periodic full scan picks it up.
            if let Err(error) = self.persistence.offer(id, &workflow.key()).await {
                tracing::warn!(instance.id = %id, %error, "a submitted instance could not be put on offer");
            }
            self.record_change(id, &self.indexed_run(&journal)).await;
            return Ok(true);
        }
        match self.load_header(id).await? {
            Some(existing) if existing.workflow == workflow => {
                // The first request may have stopped before it recorded the change.
                self.record_change(id, &self.indexed_run(&existing)).await;
                Ok(false)
            }
            Some(existing) => Err(Error::invalid(format!(
                "instance `{id}` already exists and runs {}, not {workflow}",
                existing.workflow
            ))),
            None => Err(Error::invalid(format!(
                "instance `{id}` already exists and is not a workflow this engine can submit"
            ))),
        }
    }

    /// Runs a background task (a schedule) that stops with the engine.
    pub(crate) fn spawn_background(&self, task: impl Future<Output = ()> + Send + 'static) {
        let handle = super::observe::spawn(task);
        lock(&self.running).push(handle);
    }

    pub(crate) fn check_accepting(&self) -> Result<(), Error> {
        if self.shutting_down.load(Ordering::SeqCst) {
            Err(Error::Engine("the engine is shutting down".to_string()))
        } else {
            Ok(())
        }
    }

    /// Cancels an instance that runs in this engine, and its children.
    pub(crate) fn cancel(&self, id: &str) {
        let targets: Vec<Arc<InstanceCore>> = lock(&self.instances).values().cloned().collect();
        let mut doomed = vec![id.to_string()];
        let mut i = 0;
        while let Some(parent) = doomed.get(i).cloned() {
            for core in &targets {
                if lock(&core.journal).parent.as_deref() == Some(parent.as_str())
                    && !doomed.contains(&core.id)
                {
                    doomed.push(core.id.clone());
                }
            }
            i = i.saturating_add(1);
        }
        for core in targets {
            if doomed.contains(&core.id) {
                core.request_cancel();
            }
        }
    }

    pub(crate) async fn add_to_index(&self, id: &str) -> Result<(), Error> {
        let _guard = self.index.lock().await;
        let mut instances = self.indexed().await?;
        if !instances.iter().any(|known| known == id) {
            instances.push(id.to_string());
            let checkpoint = WorkflowCheckpoint {
                instance_id: INDEX_ID.to_string(),
                current_task: String::new(),
                data: json!({ "instances": instances }),
                timestamp: Utc::now(),
            };
            self.persistence.save_checkpoint(checkpoint).await?;
        }
        Ok(())
    }

    /// Every instance id the store knows: from the store's own listing when it has one, otherwise from the index the
    /// engine keeps for stores that cannot list.
    pub(crate) async fn indexed(&self) -> Result<Vec<String>, Error> {
        if let Some(ids) = self.persistence.list_instances().await? {
            return Ok(ids
                .into_iter()
                .filter(|id| id != INDEX_ID && !id.ends_with("#journal"))
                .collect());
        }
        Ok(match self.persistence.get_checkpoint(INDEX_ID).await? {
            Some(checkpoint) => checkpoint
                .data
                .get("instances")
                .and_then(Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            None => Vec::new(),
        })
    }

    pub(crate) async fn load_journal(&self, id: &str) -> Result<Option<Journal>, Error> {
        self.read_journal(id, true).await
    }

    /// The journal's header (no steps, signals, events or deadlines): enough for status and listing.
    pub(crate) async fn load_header(&self, id: &str) -> Result<Option<Journal>, Error> {
        self.read_journal(id, false).await
    }

    async fn read_journal(&self, id: &str, with_log: bool) -> Result<Option<Journal>, Error> {
        if let Some(core) = self.instance(id) {
            return Ok(Some(lock(&core.journal).clone()));
        }
        let Some(mut checkpoint) = self.persistence.get_checkpoint(id).await? else {
            return Ok(None);
        };
        let codec = self.codec.as_deref();
        if let Some(header) = checkpoint.data.get_mut("jackdaw_native") {
            *header = super::codec::decode(codec, header.take())?;
        }
        let Some(mut journal) = Journal::from_checkpoint(&checkpoint) else {
            return Ok(None); // not a Rust workflow's journal (the YAML engine keeps checkpoints too)
        };
        let format = checkpoint
            .data
            .get("journal_format")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        if format >= JOURNAL_FORMAT {
            if with_log {
                let records = self
                    .persistence
                    .load_journal(id)
                    .await?
                    .into_iter()
                    .map(|(position, body)| Ok((position, super::codec::decode(codec, body)?)))
                    .collect::<Result<Vec<_>, Error>>()?;
                journal.apply_log(records)?;
            } else {
                journal.logged = true;
            }
        }
        Ok(Some(journal))
    }

    /// Every stored native instance with its journal header.
    pub(crate) async fn summaries(&self) -> Result<Vec<Summary>, Error> {
        let mut found = Vec::new();
        for id in self.indexed().await? {
            if let Some(journal) = self.load_header(&id).await? {
                found.push(Summary { id, journal });
            }
        }
        Ok(found)
    }

    /// Starts (or, with an existing journal, resumes) a native workflow instance. If the instance is already running
    /// in this engine, returns it instead of starting it twice.
    pub(crate) async fn launch(
        self: &Arc<Self>,
        id: String,
        entry: &WorkflowEntry,
        input: Value,
        journal: Journal,
    ) -> Result<Launched, Error> {
        self.launch_in(id, entry, input, journal, super::observe::Parent::Current)
            .await
    }

    /// [`launch`](Self::launch), with the instance's span placed in the trace as `parent` says.
    pub(crate) async fn launch_in(
        self: &Arc<Self>,
        id: String,
        entry: &WorkflowEntry,
        input: Value,
        journal: Journal,
        parent: super::observe::Parent,
    ) -> Result<Launched, Error> {
        if let Some(core) = self.instance(&id) {
            return Ok(Launched { core });
        }
        // Look again once it is this launch's turn: the one before may have started the instance.
        let _gate = self.launch_gate(&id).await;
        if let Some(core) = self.instance(&id) {
            return Ok(Launched { core });
        }
        if self.leasing.is_some() && journal.parent.is_none() {
            // Keep the instance findable by a query if this engine stops before it ends.
            if let Err(error) = self.persistence.offer(&id, &entry.id.key()).await {
                tracing::warn!(instance.id = %id, %error, "an instance could not be put on offer");
            }
        }
        let span = super::observe::workflow_span(&super::observe::WorkflowSpan {
            workflow: &entry.id,
            instance: &id,
            replay: !journal.fresh,
            parent_instance: journal.parent.as_deref(),
            engine: super::observe::EngineKind::Native,
            parent,
        });
        self.launch_spanned(id, entry, input, journal, span.clone())
            .instrument(span)
            .await
    }

    async fn launch_spanned(
        self: &Arc<Self>,
        id: String,
        entry: &WorkflowEntry,
        input: Value,
        mut journal: Journal,
        span: tracing::Span,
    ) -> Result<Launched, Error> {
        let now = self.clock.now();
        if let Some((holder, _)) = self.take_lease(&id).await? {
            return Err(Error::invalid(format!(
                "instance `{id}` is run by engine `{holder}`"
            )));
        }
        journal.created_at.get_or_insert(now);
        journal.updated_at = Some(now);
        if journal.status == JournalStatus::Pending {
            // Claimed: from here on it is an instance like any other, and the persist below records that.
            journal.status = JournalStatus::Running;
        }
        let fresh = journal.fresh;
        let core = InstanceCore::new(
            id,
            entry.id.clone(),
            entry.replay,
            Arc::downgrade(self),
            journal,
            None,
            false,
        );
        if fresh && !core.ephemeral && core.replay_only.is_none() {
            // The claim writes the first checkpoint, so it stands in for the first persist.
            if !core.claim().await? {
                return Err(Error::invalid(format!(
                    "workflow instance `{}` already exists (another engine started it)",
                    core.id
                )));
            }
            if !lock(&core.tail).is_empty() {
                core.persist().await?;
            }
        } else {
            core.persist().await?;
        }
        if self.persistence.list_instances().await?.is_none() {
            self.add_to_index(&core.id).await?;
        }

        let root = !core.ephemeral && lock(&core.journal).parent.is_none();
        if root {
            let run = self.indexed_run(&lock(&core.journal));
            self.record_change(&core.id, &run).await;
        }

        if fresh {
            super::observe::workflow_started(&entry.id);
        } else {
            super::observe::workflow_resumed(&entry.id);
        }
        let running = super::observe::workflow_running(&entry.id);
        let launched_at = std::time::Instant::now();
        let run = entry.runner.spawn(Arc::clone(&core), input);
        let runner = Arc::clone(&entry.runner);
        let weak = Arc::downgrade(self);
        let for_task = Arc::clone(&core);
        let workflow = entry.id.clone();
        self.remember(&core);
        let handle = super::observe::spawn(async move {
            let publish = PublishOnDrop(Arc::clone(&for_task));
            // The workflow's span closes with this block, before its result is published: a caller with the result
            // finds the span complete, and the clean-up that follows is not part of the run.
            let (result, recorded) = async {
                let _running = running;
                let mut result = run.await;
                let self_replay = weak.upgrade().is_some_and(|shared| shared.self_replay);
                if let Ok(value) = &result
                    && self_replay
                    && let Err(error) = verify_replay(&for_task, runner, value.clone())
                        .instrument(super::observe::engine_span("verify replay", &for_task.id))
                        .await
                {
                    if let Error::NonDeterminism(divergence) = &error {
                        super::observe::diverged(&divergence.workflow);
                    }
                    result = Err(error);
                }
                super::observe::workflow_ended(&workflow, &result, launched_at.elapsed());
                let span = tracing::Span::current();
                span.record("workflow.run", lock(&for_task.journal).run.max(1));
                super::observe::workflow_outcome(&span, &result);
                // Recorded before anyone waiting hears of the end, so that they find it in the feed.
                let mut recorded = true;
                if root
                    && for_task.ended_durably.load(Ordering::SeqCst)
                    && let Some(shared) = weak.upgrade()
                {
                    let run = shared.indexed_run(&lock(&for_task.journal));
                    recorded = shared.record_change(&for_task.id, &run).await;
                }
                (result, recorded)
            }
            .instrument(span)
            .await;
            // Forgotten before the result is published: a caller with the result can restart or purge the instance at
            // once, without being told it is still running.
            if for_task.ended_durably.load(Ordering::SeqCst)
                && let Some(shared) = weak.upgrade()
            {
                shared.forget(&for_task.id);
            }
            publish.0.publish(result);
            if let Some(shared) = weak.upgrade()
                && for_task.ended_durably.load(Ordering::SeqCst)
            {
                let mut recorded = recorded;
                if root {
                    let created_at = lock(&for_task.journal).created_at;
                    recorded &= shared.finish_deletion(&for_task.id, created_at).await;
                }
                if recorded
                    && let Some(leasing) = &shared.leasing
                    && let Err(error) = shared
                        .persistence
                        .release_lease(&for_task.id, &leasing.owner)
                        .await
                {
                    tracing::warn!(instance.id = %for_task.id, %error, "a lease could not be released");
                }
            }
        });
        if let Some(leasing) = &self.leasing {
            *lock(&core.lease_until) = Some(super::clock::after(now, leasing.ttl));
        }
        core.abort.get_or_init(|| handle.abort_handle());
        self.track(handle);
        if root {
            // The cancellation that came with a deletion request may have been lost with an earlier engine. The instance
            // is running now, so a failure to look is only logged.
            let created_at = lock(&core.journal).created_at;
            match self.deletion_requested(&core.id, created_at).await {
                Ok(Some(_)) => core.request_cancel(),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(instance.id = %core.id, %error, "a deletion request could not be read");
                }
            }
        }
        Ok(Launched { core })
    }

    /// Runs a YAML definition on the YAML engine and mirrors its events and result into one instance.
    #[cfg(feature = "yaml")]
    pub(crate) async fn launch_definition(
        self: &Arc<Self>,
        definition: &WorkflowDefinition,
        input: Value,
    ) -> Result<Launched, Error> {
        self.launch_definition_as(definition, input, None).await
    }

    /// [`launch_definition`](Self::launch_definition) under an instance id of the caller's choosing.
    #[cfg(feature = "yaml")]
    pub(crate) async fn launch_definition_as(
        self: &Arc<Self>,
        definition: &WorkflowDefinition,
        input: Value,
        id: Option<String>,
    ) -> Result<Launched, Error> {
        self.validate_definition(definition)?;
        if let Some(id) = &id {
            self.lease_yaml(id).await?;
        }
        let legacy = match id {
            Some(id) => {
                self.yaml
                    .legacy
                    .execute_with_id(definition.clone(), input.clone(), id)
                    .await
            }
            None => {
                self.yaml
                    .legacy
                    .execute(definition.clone(), input.clone())
                    .await
            }
        }
        .map_err(|e| Error::Engine(e.to_string()))?;
        if self.persistence.list_instances().await?.is_none() {
            // Stores that cannot list instances find them through the index; recovery looks there.
            self.add_to_index(legacy.instance_id()).await?;
        }
        // A generated id is new, so its lease is free.
        self.lease_yaml(legacy.instance_id()).await?;
        Ok(self.mirror_definition(definition, input, legacy, 0))
    }

    /// Continues a YAML instance that was interrupted (see [`launch_definition`](Self::launch_definition)): the YAML
    /// engine resumes it from its checkpoint, and tasks that completed are not run again.
    #[cfg(feature = "yaml")]
    pub(crate) async fn resume_definition(
        self: &Arc<Self>,
        definition: &WorkflowDefinition,
        id: String,
        input: Value,
    ) -> Result<Launched, Error> {
        self.lease_yaml(&id).await?;
        // What the store holds now was done before this run: it is reported as replayed.
        let done = self.persistence.get_events(&id).await?.len();
        let legacy = self
            .yaml
            .legacy
            .resume_instance(definition.clone(), id)
            .await
            .map_err(|e| Error::Engine(e.to_string()))?;
        Ok(self.mirror_definition(definition, input, legacy, done))
    }

    /// Takes the lease on a YAML instance before it runs here (with leases on). The YAML engine writes to the store
    /// directly, so its writes are not checked against the lease as a native instance's are: an engine that loses
    /// the lease stops the run when it next renews (within the poll interval).
    #[cfg(feature = "yaml")]
    async fn lease_yaml(&self, id: &str) -> Result<(), Error> {
        match self.take_lease(id).await? {
            None => Ok(()),
            Some((holder, _)) => Err(Error::invalid(format!(
                "instance `{id}` is run by engine `{holder}`"
            ))),
        }
    }

    /// Mirrors a YAML engine run's events and result into one instance of this engine.
    #[cfg(feature = "yaml")]
    fn mirror_definition(
        self: &Arc<Self>,
        definition: &WorkflowDefinition,
        input: Value,
        mut legacy: crate::execution_handle::ExecutionHandle,
        done: usize,
    ) -> Launched {
        let id = legacy.instance_id().to_string();
        let workflow = WorkflowId {
            namespace: definition.document.namespace.clone(),
            name: definition.document.name.clone(),
            version: definition.document.version.clone(),
        };
        let core = InstanceCore::new(
            id,
            workflow.clone(),
            ReplayMode::Strict,
            Arc::downgrade(self),
            Journal::new(workflow, input),
            None,
            true,
        );
        let for_task = Arc::clone(&core);
        let weak = Arc::downgrade(self);
        let persistence = Arc::clone(&self.persistence);
        self.remember(&core);
        let handle = super::observe::spawn(async move {
            let publish = PublishOnDrop(Arc::clone(&for_task));
            // The YAML engine hands over only the run's opening and ending; its tasks' events are in the store, so
            // they are read from there, as they are written.
            let mut tasks = TaskEvents {
                persistence,
                id: legacy.instance_id().to_string(),
                history: done,
                seen: 0,
            };
            // The run's opening event comes first, then its tasks' (which it writes after sending the opening one):
            // the channel is read before the store, and the store only once the opening event is in.
            let mut opened = false;
            if let Some(shared) = weak.upgrade() {
                let run = shared.indexed_run(&lock(&for_task.journal));
                shared.record_change(&publish.0.id, &run).await;
            }
            let mut tick = tokio::time::interval(TASK_EVENT_POLL);
            let mut result = Err(Error::Engine(
                "the workflow ended without producing a result".to_string(),
            ));
            // Without a terminal event the run was stopped (the engine dropped): its lease runs out on its own.
            let mut ended = false;
            loop {
                let stored = tokio::select! {
                    biased;
                    stored = legacy.next_event() => match stored {
                        Some(stored) => stored,
                        None => break,
                    },
                    _ = tick.tick(), if opened => {
                        tasks.publish(&for_task.log).await;
                        continue;
                    }
                };
                if let crate::workflow::WorkflowEvent::WorkflowCompleted { final_data, .. } =
                    &stored
                {
                    result = Ok(final_data.clone());
                } else if let crate::workflow::WorkflowEvent::WorkflowFailed { error, .. } = &stored
                {
                    result = Err(Error::Faulted(Fault::runtime(error)));
                } else if matches!(
                    stored,
                    crate::workflow::WorkflowEvent::WorkflowCancelled { .. }
                ) {
                    result = Err(Error::Cancelled);
                }
                let event = Event::from_stored(stored);
                let terminal = event.is_terminal();
                if terminal {
                    tasks.publish(&for_task.log).await;
                }
                for_task.log.push(event);
                if !opened {
                    opened = true;
                    // What the store already has: the steps done before a resume, and any since.
                    tasks.publish(&for_task.log).await;
                }
                if terminal {
                    ended = true;
                    break;
                }
            }
            for_task.finish(&result);
            for_task.log.close();
            let mut recorded = true;
            if ended && let Some(shared) = weak.upgrade() {
                let run = shared.indexed_run(&lock(&for_task.journal));
                recorded = shared.record_change(&publish.0.id, &run).await;
            }
            // Forgotten before the result is published, as for a Rust workflow.
            if let Some(shared) = weak.upgrade() {
                shared.forget(&publish.0.id);
            }
            publish.0.publish(result);
            if ended
                && recorded
                && let Some(shared) = weak.upgrade()
                && let Some(leasing) = &shared.leasing
                && let Err(error) = shared
                    .persistence
                    .release_lease(&publish.0.id, &leasing.owner)
                    .await
            {
                tracing::warn!(instance.id = %publish.0.id, %error, "a lease could not be released");
            }
        });
        if let Some(leasing) = &self.leasing {
            core.leased.store(true, Ordering::SeqCst);
            *lock(&core.lease_until) = Some(super::clock::after(self.clock.now(), leasing.ttl));
        }
        core.abort.get_or_init(|| handle.abort_handle());
        self.track(handle);
        Launched { core }
    }

    /// Starts a native child workflow, resuming it if an earlier attempt left a journal. Returns the running child,
    /// or its result if it had already ended.
    async fn start_native_child(
        self: &Arc<Self>,
        parent: &str,
        id: String,
        target: &WorkflowId,
        input: Value,
    ) -> Result<Child, Error> {
        let entry = self.find_workflow(target)?;
        let journal = match self.load_journal(&id).await? {
            Some(journal) if journal.workflow == *target => {
                if let Some(ended) = journal.ended() {
                    return Ok(Child::Ended(ended));
                }
                journal
            }
            Some(_) | None => {
                let mut journal = Journal::new(target.clone(), input.clone());
                journal.parent = Some(parent.to_string());
                journal
            }
        };
        let launched = self.launch(id, entry, input, journal).await?;
        Ok(Child::Running(launched.core))
    }

    /// Fails fast on a YAML workflow that calls something nobody provides.
    #[cfg(feature = "yaml")]
    pub(crate) fn validate_definition(&self, definition: &WorkflowDefinition) -> Result<(), Error> {
        let mut unknown = Vec::new();
        let functions: HashSet<String> = definition
            .use_
            .as_ref()
            .and_then(|use_| use_.functions.as_ref())
            .map(|functions| functions.keys().cloned().collect())
            .unwrap_or_default();
        for call in crate::durableengine::called_names(definition) {
            let known = self.registry.tasks.contains_key(call.as_str())
                || self.registry.executors.contains_key(&call)
                || BUILTIN_CALL_TYPES.contains(&call.as_str())
                || functions.contains(&call)
                || call.contains(':')
                || call.starts_with("http://")
                || call.starts_with("https://")
                || call.starts_with("file://");
            if !known {
                unknown.push(call);
            }
        }
        let directives = crate::durableengine::unknown_directives(definition);
        if !directives.is_empty() {
            return Err(Error::invalid(format!(
                "workflow {}/{} has `then` directives that name no task in their list: `{}`",
                definition.document.namespace,
                definition.document.name,
                directives.join("`, `")
            )));
        }
        if unknown.is_empty() {
            Ok(())
        } else {
            Err(Error::invalid(format!(
                "workflow {}/{} calls `{}`, which is not a registered task, a built-in call type, or one of its own functions",
                definition.document.namespace,
                definition.document.name,
                unknown.join("`, `")
            )))
        }
    }
}

/// A child step's instance: still running, or already ended on an earlier attempt.
enum Child {
    Running(Arc<InstanceCore>),
    Ended(Result<Value, Error>),
}

impl Child {
    async fn outcome(self) -> Result<Value, Error> {
        match self {
            Self::Running(core) => core.outcome().await,
            Self::Ended(result) => result,
        }
    }
}

/// Applies `f` to the payloads a stored history event carries (inputs, results, outputs).
pub(crate) fn map_payloads(
    event: crate::workflow::WorkflowEvent,
    f: impl Fn(Value) -> Result<Value, Error>,
) -> Result<crate::workflow::WorkflowEvent, Error> {
    use crate::workflow::WorkflowEvent as Stored;
    Ok(match event {
        Stored::WorkflowStarted {
            instance_id,
            workflow_id,
            timestamp,
            initial_data,
        } => Stored::WorkflowStarted {
            instance_id,
            workflow_id,
            timestamp,
            initial_data: f(initial_data)?,
        },
        Stored::TaskCompleted {
            instance_id,
            task_name,
            result,
            timestamp,
            duration_ms,
        } => Stored::TaskCompleted {
            instance_id,
            task_name,
            result: f(result)?,
            timestamp,
            duration_ms,
        },
        Stored::TaskStarted {
            instance_id,
            task_name,
            input,
            timestamp,
        } => Stored::TaskStarted {
            instance_id,
            task_name,
            input: input.map(&f).transpose()?,
            timestamp,
        },
        Stored::WorkflowCompleted {
            instance_id,
            final_data,
            timestamp,
            duration_ms,
        } => Stored::WorkflowCompleted {
            instance_id,
            final_data: f(final_data)?,
            timestamp,
            duration_ms,
        },
        Stored::WorkflowContinuedAsNew {
            instance_id,
            run,
            input,
            timestamp,
        } => Stored::WorkflowContinuedAsNew {
            instance_id,
            run,
            input: f(input)?,
            timestamp,
        },
        Stored::EventEmitted {
            instance_id,
            event,
            timestamp,
        } => Stored::EventEmitted {
            instance_id,
            event: f(event)?,
            timestamp,
        },
        other @ (Stored::TaskEntered { .. }
        | Stored::TaskCreated { .. }
        | Stored::TaskRetried { .. }
        | Stored::WorkflowCorrelationStarted { .. }
        | Stored::WorkflowCorrelationCompleted { .. }
        | Stored::WorkflowFailed { .. }
        | Stored::WorkflowCancelled { .. }
        | Stored::WorkflowSuspended { .. }
        | Stored::WorkflowResumed { .. }
        | Stored::TaskCancelled { .. }
        | Stored::TaskSuspended { .. }
        | Stored::TaskResumed { .. }
        | Stored::TaskFaulted { .. }) => other,
    })
}

/// Publishes "the engine stopped" if the task running an instance is aborted before it publishes a result, so nobody
/// waits forever on an instance whose engine was dropped.
struct PublishOnDrop(Arc<InstanceCore>);

impl Drop for PublishOnDrop {
    fn drop(&mut self) {
        if self.0.result.borrow().is_none() {
            self.0.publish(Err(Error::Engine(
                "the engine stopped before the workflow finished".to_string(),
            )));
        }
    }
}

/// Replays a finished instance against its own journal and checks that it reaches the same result.
async fn verify_replay(
    original: &Arc<InstanceCore>,
    runner: Arc<dyn Runner>,
    expected: Value,
) -> Result<(), Error> {
    let journal = lock(&original.journal).clone();
    let input = journal.input.clone();
    let core = InstanceCore::new(
        format!("{}#replay", original.id),
        original.workflow.clone(),
        original.replay,
        Weak::clone(&original.shared),
        journal,
        Some(ReplayOnly {
            allow_frontier: false,
        }),
        true,
    );
    let replayed = runner.spawn(core, input).await?;
    if replayed == expected {
        Ok(())
    } else {
        Err(Error::NonDeterminism(Box::new(Divergence {
            instance_id: original.id.clone(),
            workflow: original.workflow.to_string(),
            step: original.next_seq.load(Ordering::SeqCst),
            expected: format!("result {replayed}"),
            recorded: Some(format!("result {expected}")),
            call_site: "the end of #[run]".to_string(),
        })))
    }
}

// ---------------------------------------------------------------------------------------------------------------
// One running workflow instance
// ---------------------------------------------------------------------------------------------------------------

pub(crate) struct ReplayOnly {
    /// Reaching a step with no record is the end of the history (true), or a divergence (false).
    pub allow_frontier: bool,
}

type UpdateDispatch = Box<
    dyn Fn(&str, Value) -> Result<Result<Value, super::error::UpdateError>, Error> + Send + Sync,
>;

pub(crate) struct Dispatch {
    pub signal: Box<dyn Fn(&str, Value) -> Result<(), Error> + Send + Sync>,
    pub update: UpdateDispatch,
    pub query: Box<dyn Fn(&str) -> Result<Value, Error> + Send + Sync>,
}

/// What an engine tracks to decide whether to park an instance (see `EngineBuilder::park_idle_after`).
#[derive(Debug)]
pub(crate) struct Parking {
    /// Set on an instance that `serve` claimed: only those are parked.
    pub parkable: std::sync::atomic::AtomicBool,
    /// Set once the engine has decided to park the instance: from then on, messages for it go to the store.
    pub parked: std::sync::atomic::AtomicBool,
    /// Counts what happens to the instance (steps starting and ending, messages): a change tells a parker that decided
    /// on an older state that it must not park.
    pub epoch: std::sync::atomic::AtomicU64,
    /// Steps that are working right now, not those that wait for a timer or an event.
    pub busy_steps: AtomicUsize,
    /// When something last happened.
    pub last_active: Mutex<std::time::Instant>,
}

impl Parking {
    fn new() -> Self {
        Self {
            parkable: std::sync::atomic::AtomicBool::new(false),
            parked: std::sync::atomic::AtomicBool::new(false),
            epoch: std::sync::atomic::AtomicU64::new(0),
            busy_steps: AtomicUsize::new(0),
            last_active: Mutex::new(std::time::Instant::now()),
        }
    }
}

/// Holds one working step in the count of its instance's busy steps.
struct BusyStep(Arc<InstanceCore>);

impl BusyStep {
    fn start(core: &Arc<InstanceCore>) -> Self {
        core.touch();
        core.parking.busy_steps.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(core))
    }
}

impl Drop for BusyStep {
    fn drop(&mut self) {
        self.0.parking.busy_steps.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }
}

pub(crate) struct InstanceCore {
    pub id: String,
    pub workflow: WorkflowId,
    pub replay: ReplayMode,
    pub shared: Weak<Shared>,
    pub journal: Mutex<Journal>,
    pub log: Arc<EventLog>,
    pub ephemeral: bool,
    pub replay_only: Option<ReplayOnly>,
    pub clock: SharedClock,
    /// How many steps were already recorded when this run started.
    boundary: AtomicUsize,
    next_seq: AtomicUsize,
    ordinals: Mutex<HashMap<(String, String), usize>>,
    pub cancel: watch::Sender<bool>,
    pub state_changed: Notify,
    /// Recorded signals that this incarnation has not applied yet (it is replaying the history before them).
    pending_signals: Mutex<VecDeque<SignalRecord>>,
    /// How many inbox entries per event name live `wait_for_event` steps have claimed but not yet recorded.
    claims: Mutex<HashMap<String, usize>>,
    inbox_changed: Notify,
    dispatch: OnceLock<Dispatch>,
    dispatch_ready: Notify,
    pub frontier: Notify,
    persist_lock: tokio::sync::Mutex<()>,
    result: watch::Sender<Option<Arc<Result<Value, Error>>>>,
    /// Journal changes not yet appended to the store's journal log.
    tail: Mutex<Vec<LogEntry>>,
    /// Whether the instance's end was written to the store. An instance whose end could not be written stays in the
    /// engine's memory, so its status is not misreported from the stale store.
    ended_durably: std::sync::atomic::AtomicBool,
    /// Until when this engine's lease on the instance lasts (with leases on).
    pub lease_until: Mutex<Option<DateTime<Utc>>>,
    /// Set when another engine took the instance over: nothing more is written.
    pub lost: std::sync::atomic::AtomicBool,
    /// Stops the instance's task.
    pub abort: OnceLock<tokio::task::AbortHandle>,
    /// For a handle to an instance another engine runs: that engine's id.
    pub remote: OnceLock<String>,
    /// Set on the mirror of a YAML run (which is otherwise `ephemeral`): it holds the instance's lease, renewed like a
    /// native instance's.
    pub leased: std::sync::atomic::AtomicBool,
    /// The span of the steps this incarnation replayed from the journal so far, and how many (see `replayed`).
    replay_span: Mutex<Option<super::observe::Replay>>,
    /// What decides whether the engine parks the instance.
    pub parking: Parking,
}

/// A step, ready to run.
pub(crate) struct StepSpec {
    pub seq: usize,
    pub ordinal: usize,
    pub kind: &'static str,
    pub name: String,
    pub input: Value,
    pub location: &'static Location<'static>,
    pub exec: StepExec,
    /// Fails the step with a timeout when it runs longer than this. The deadline is durable.
    pub timeout: Option<Duration>,
    /// Runs even after the instance is cancelled (for clean-up).
    pub shielded: bool,
}

pub(crate) enum StepExec {
    Task {
        target: TaskTarget,
        options: TaskOptions,
    },
    Child(RunTarget),
    /// Starts a workflow and returns its instance id without waiting for it.
    Start(RunTarget),
    Sleep(Duration),
    Event,
    /// Publishes a `CloudEvent` (the step's input) on the instance's event stream and history.
    Emit,
}

impl InstanceCore {
    pub(crate) fn new(
        id: String,
        workflow: WorkflowId,
        replay: ReplayMode,
        shared: Weak<Shared>,
        journal: Journal,
        replay_only: Option<ReplayOnly>,
        ephemeral: bool,
    ) -> Arc<Self> {
        let (cancel, _) = watch::channel(false);
        let (result, _) = watch::channel(None);
        let boundary = journal.steps.len();
        let clock = shared.upgrade().map_or_else(
            || -> SharedClock { Arc::new(super::clock::SystemClock) },
            |shared| Arc::clone(&shared.clock),
        );
        let pending = journal
            .signals
            .iter()
            .filter(|signal| signal.order > 0)
            .cloned()
            .collect();
        // A journal that is not in the store's log yet (new, or stored in the old format) is written out in full.
        let tail = if journal.logged || ephemeral || replay_only.is_some() {
            Vec::new()
        } else {
            journal.entries()
        };
        Arc::new(Self {
            id,
            workflow,
            replay,
            shared,
            journal: Mutex::new(journal),
            log: Arc::new(EventLog::default()),
            ephemeral,
            replay_only,
            clock,
            boundary: AtomicUsize::new(boundary),
            next_seq: AtomicUsize::new(0),
            ordinals: Mutex::new(HashMap::new()),
            cancel,
            state_changed: Notify::new(),
            pending_signals: Mutex::new(pending),
            claims: Mutex::new(HashMap::new()),
            inbox_changed: Notify::new(),
            dispatch: OnceLock::new(),
            dispatch_ready: Notify::new(),
            frontier: Notify::new(),
            persist_lock: tokio::sync::Mutex::new(()),
            result,
            tail: Mutex::new(tail),
            ended_durably: std::sync::atomic::AtomicBool::new(false),
            lease_until: Mutex::new(None),
            lost: std::sync::atomic::AtomicBool::new(false),
            abort: OnceLock::new(),
            remote: OnceLock::new(),
            leased: std::sync::atomic::AtomicBool::new(false),
            replay_span: Mutex::new(None),
            parking: Parking::new(),
        })
    }

    /// Records that something happened to the instance.
    pub(crate) fn touch(&self) {
        self.parking.epoch.fetch_add(1, Ordering::SeqCst);
        *lock(&self.parking.last_active) = std::time::Instant::now();
    }

    /// Whether the engine decided to park the instance, so that messages for it belong in the store.
    pub(crate) fn is_parked(&self) -> bool {
        self.parking.parked.load(Ordering::SeqCst)
    }

    pub(crate) fn shared(&self) -> Result<Arc<Shared>, Error> {
        self.shared
            .upgrade()
            .ok_or_else(|| Error::Engine("the engine was dropped".to_string()))
    }

    pub(crate) fn status(&self) -> JournalStatus {
        lock(&self.journal).status
    }

    /// Records how the instance ended. The event stream is closed separately, after the terminal event is in it.
    pub(crate) fn finish(&self, result: &Result<Value, Error>) {
        let mut journal = lock(&self.journal);
        match result {
            Ok(output) => {
                journal.status = JournalStatus::Completed;
                journal.result = Some(output.clone());
            }
            Err(Error::Cancelled) => {
                journal.status = JournalStatus::Cancelled;
                journal.failure = Some(Failure::Cancelled);
            }
            // A divergence leaves the journal resumable (once the code is fixed).
            Err(Error::NonDeterminism(_)) => journal.status = JournalStatus::Running,
            Err(error) => {
                journal.status = JournalStatus::Faulted;
                journal.failure = Some(Failure::of(error));
            }
        }
    }

    /// Makes the instance's result available to everyone waiting on it.
    pub(crate) fn publish(&self, result: Result<Value, Error>) {
        self.result.send_replace(Some(Arc::new(result)));
    }

    /// Whether a result has been published.
    pub(crate) fn has_ended(&self) -> bool {
        self.result.borrow().is_some()
    }

    /// Waits for the instance's result.
    pub(crate) async fn outcome(&self) -> Result<Value, Error> {
        let mut receiver = self.result.subscribe();
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return duplicate(&result);
            }
            if receiver.changed().await.is_err() {
                return Err(Error::Engine(
                    "the engine stopped before the workflow finished".to_string(),
                ));
            }
        }
    }

    // ---- creating steps (synchronous: this is what fixes a step's identity) ----

    pub(crate) fn spec(
        &self,
        kind: &'static str,
        name: String,
        input: Value,
        location: &'static Location<'static>,
        exec: StepExec,
    ) -> StepSpec {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        let ordinal = {
            let mut ordinals = lock(&self.ordinals);
            let count = ordinals
                .entry((kind.to_string(), name.clone()))
                .or_insert(0);
            let ordinal = *count;
            *count = count.saturating_add(1);
            ordinal
        };
        StepSpec {
            seq,
            ordinal,
            kind,
            name,
            input,
            location,
            exec,
            timeout: None,
            shielded: false,
        }
    }

    /// The key under which a step's durable deadlines are stored.
    fn step_key(&self, spec: &StepSpec) -> String {
        match self.replay {
            ReplayMode::Strict => spec.seq.to_string(),
            ReplayMode::Lenient => format!("{}/{}/{}", spec.kind, spec.name, spec.ordinal),
        }
    }

    fn find_record(&self, kind: &str, spec: &StepSpec) -> Option<StepRecord> {
        let journal = lock(&self.journal);
        match self.replay {
            ReplayMode::Strict => journal.steps.get(&spec.seq).cloned(),
            ReplayMode::Lenient => journal
                .steps
                .values()
                .find(|record| record.kind == kind && record.ordinal == spec.ordinal)
                .cloned(),
        }
    }

    /// A value that must be the same on replay (the clock, randomness, an id).
    pub(crate) fn recorded_value(
        &self,
        kind: &'static str,
        location: &'static Location<'static>,
        produce: impl FnOnce() -> Value,
    ) -> Value {
        let spec = self.spec(
            kind,
            kind.to_string(),
            Value::Null,
            location,
            StepExec::Event,
        );
        if let Some(record) = self.find_record(kind, &spec)
            && let Outcome::Ok(value) = &record.outcome
        {
            self.apply_signals_before(record.order);
            return value.clone();
        }
        self.apply_all_pending();
        let value = produce();
        let entry = lock(&self.journal).insert(
            self.replay,
            spec.seq,
            StepRecord {
                kind: kind.to_string(),
                name: kind.to_string(),
                ordinal: spec.ordinal,
                input_hash: String::new(),
                call_site: site(location),
                outcome: Outcome::Ok(value.clone()),
                order: 0,
            },
        );
        self.log(entry);
        value
    }

    /// Queues a journal change for the store's journal log (written by the next `persist`).
    fn log(&self, entry: LogEntry) {
        if !self.ephemeral && self.replay_only.is_none() {
            lock(&self.tail).push(entry);
        }
    }

    /// For `select!`: which branch won on the run that is being replayed, if there is a record.
    pub(crate) fn recorded_winner(&self, spec: &StepSpec) -> Option<usize> {
        let record = self.find_record("race", spec)?;
        match &record.outcome {
            Outcome::Ok(winner) => {
                let winner = winner
                    .as_u64()
                    .and_then(|index| usize::try_from(index).ok())?;
                self.apply_signals_before(record.order);
                Some(winner)
            }
            Outcome::Fault(_) | Outcome::Timeout(_) => None,
        }
    }

    pub(crate) fn record_winner(&self, spec: &StepSpec, winner: usize) {
        let entry = lock(&self.journal).insert(
            self.replay,
            spec.seq,
            StepRecord {
                kind: "race".to_string(),
                name: "race".to_string(),
                ordinal: spec.ordinal,
                input_hash: String::new(),
                call_site: site(spec.location),
                outcome: Outcome::Ok(json!(winner)),
                order: 0,
            },
        );
        self.log(entry);
    }

    /// `ctx.patched(id)`: true for new executions, false when replaying a history that started before the patch.
    pub(crate) fn patched(&self, id: &str) -> bool {
        let mut journal = lock(&self.journal);
        if let Some(known) = journal.patches.get(id) {
            return *known;
        }
        let boundary = self.boundary.load(Ordering::SeqCst);
        let replaying_old_history =
            boundary > 0 && self.next_seq.load(Ordering::SeqCst) <= boundary;
        let applies = !replaying_old_history;
        journal.patches.insert(id.to_string(), applies);
        self.log(LogEntry::Patch {
            id: id.to_string(),
            applies,
        });
        applies
    }

    // ---- signals in replay ----

    fn apply_signal(&self, signal: &SignalRecord) {
        if let Some(dispatch) = self.dispatch.get() {
            let applied = if signal.update.is_some() {
                (dispatch.update)(&signal.name, signal.argument.clone()).map(|_| ())
            } else {
                (dispatch.signal)(&signal.name, signal.argument.clone())
            };
            if let Err(error) = applied {
                tracing::warn!(%error, instance.id = %self.id, signal = %signal.name, "a recorded signal could not be re-applied");
            }
        }
        self.state_changed.notify_waiters();
    }

    /// Applies the recorded signals that arrived before history position `order`.
    fn apply_signals_before(&self, order: u64) {
        loop {
            let next = {
                let mut pending = lock(&self.pending_signals);
                match pending.front() {
                    Some(signal) if signal.order < order => pending.pop_front(),
                    Some(_) | None => None,
                }
            };
            match next {
                Some(signal) => self.apply_signal(&signal),
                None => return,
            }
        }
    }

    /// Applies every recorded signal: the instance has reached the end of its history.
    fn apply_all_pending(&self) {
        self.apply_signals_before(u64::MAX);
    }

    /// Applies the next recorded signal, if any. A replaying `wait_condition` uses it to move through history.
    pub(crate) fn apply_next_pending(&self) -> bool {
        let next = lock(&self.pending_signals).pop_front();
        match next {
            Some(signal) => {
                self.apply_signal(&signal);
                true
            }
            None => false,
        }
    }

    // ---- events and persistence ----

    pub(crate) async fn emit(&self, event: Event) -> Result<(), Error> {
        if !self.ephemeral
            && self.replay_only.is_none()
            && !self.lost.load(Ordering::SeqCst)
            && let Some(stored) = event.to_stored()
        {
            let (persistence, codec) = {
                let shared = self.shared()?;
                (Arc::clone(&shared.persistence), shared.codec.clone())
            };
            let stored = map_payloads(stored, |value| {
                super::codec::encode(codec.as_deref(), &value)
            })?;
            persistence.save_event(stored).await?;
        }
        if self.replay_only.is_none() {
            super::observe::event_logged(&event);
            self.log.push(event);
        }
        Ok(())
    }

    /// Writes the journal to the store. A failure here means the instance is no longer durable, so it is returned.
    pub(crate) async fn persist(&self) -> Result<(), Error> {
        if self.ephemeral || self.replay_only.is_some() {
            return Ok(());
        }
        let (persistence, codec) = {
            let shared = self.shared()?;
            (Arc::clone(&shared.persistence), shared.codec.clone())
        };
        let span = super::observe::persist_span(&self.id);
        self.persist_journal(persistence, codec.as_deref())
            .instrument(span)
            .await
    }

    async fn persist_journal(
        &self,
        persistence: Arc<dyn PersistenceProvider>,
        codec: Option<&dyn super::codec::PayloadCodec>,
    ) -> Result<(), Error> {
        let _guard = self.persist_lock.lock().await;
        self.ensure_lease().await?;
        let (snapshot, records) = {
            let mut journal = lock(&self.journal);
            journal.updated_at = Some(self.clock.now());
            let mut records = Vec::new();
            for entry in lock(&self.tail).drain(..) {
                let body = serde_json::to_value(&entry).map_err(|e| {
                    Error::Engine(format!("a journal record could not be serialized: {e}"))
                })?;
                let body = super::codec::encode(codec, &body)?;
                records.push((journal.log_next, body));
                journal.log_next = journal.log_next.saturating_add(1);
            }
            journal.logged = true;
            (journal.header(), records)
        };
        tracing::Span::current().record("journal.records", records.len());
        if !records.is_empty() {
            persistence.append_journal(&self.id, records).await?;
        }
        let checkpoint = self.checkpoint_of(&snapshot, codec)?;
        persistence.save_checkpoint(checkpoint).await?;
        Ok(())
    }

    /// With leases on, makes sure this engine still holds the instance before writing: a lease that is less than half
    /// left is renewed, and one another engine took stops the instance.
    async fn ensure_lease(&self) -> Result<(), Error> {
        let leasing = match self.shared() {
            Ok(shared) => shared.leasing.clone(),
            Err(_) => None,
        };
        let Some(leasing) = leasing else {
            return Ok(());
        };
        if self.lost.load(Ordering::SeqCst) {
            return Err(self.lost_error());
        }
        let now = self.clock.now();
        let fresh_enough = lock(&self.lease_until).is_some_and(|until| {
            until > super::clock::after(now, leasing.ttl.checked_div(2).unwrap_or_default())
        });
        if fresh_enough {
            return Ok(());
        }
        let taken = self.shared()?.take_lease(&self.id).await?;
        match taken {
            None => Ok(()),
            Some((holder, _)) => {
                self.lose_lease(&holder);
                Err(self.lost_error())
            }
        }
    }

    fn lost_error(&self) -> Error {
        Error::Engine(format!(
            "instance `{}` is now run by another engine: this engine lost its lease and stopped it",
            self.id
        ))
    }

    /// Another engine took the instance over: stop it here without writing anything more.
    pub(crate) fn lose_lease(&self, holder: &str) {
        if self.lost.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::warn!(instance.id = %self.id, holder, "the instance's lease was taken by another engine; stopping it");
        super::observe::lease_lost(&self.workflow);
        self.publish(Err(self.lost_error()));
        self.log.close();
        if let Ok(shared) = self.shared() {
            shared.forget(&self.id);
        }
        if let Some(abort) = self.abort.get() {
            abort.abort();
        }
    }

    /// Claims the instance's id in the store: writes its first checkpoint only if no instance has the id yet.
    /// Returns false if another engine (or an earlier start) already created it.
    async fn claim(&self) -> Result<bool, Error> {
        let (persistence, codec) = {
            let shared = self.shared()?;
            (Arc::clone(&shared.persistence), shared.codec.clone())
        };
        let header = {
            let mut journal = lock(&self.journal);
            journal.updated_at = Some(self.clock.now());
            // An empty log: later records are appended to it.
            journal.logged = true;
            journal.header()
        };
        let checkpoint = self.checkpoint_of(&header, codec.as_deref())?;
        Ok(persistence.create_checkpoint(checkpoint).await?)
    }

    fn checkpoint_of(
        &self,
        snapshot: &Journal,
        codec: Option<&dyn super::codec::PayloadCodec>,
    ) -> Result<WorkflowCheckpoint, Error> {
        journal_checkpoint(&self.id, snapshot, codec)
    }

    // ---- signals, queries and events from outside ----

    async fn dispatch(&self) -> Result<&Dispatch, Error> {
        loop {
            let ready = self.dispatch_ready.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if let Some(dispatch) = self.dispatch.get() {
                return Ok(dispatch);
            }
            if self.status() != JournalStatus::Running || self.has_ended() {
                return Err(self.not_running());
            }
            ready.await;
        }
    }

    fn not_running(&self) -> Error {
        Error::invalid(format!(
            "workflow instance `{}` is not running (it is {:?})",
            self.id,
            self.status()
        ))
    }

    pub(crate) async fn deliver_signal(&self, name: &str, argument: Value) -> Result<(), Error> {
        let span = super::observe::message_span("signal", name, &self.id);
        let result = self
            .deliver_signal_inner(name, argument)
            .instrument(span.clone())
            .await;
        super::observe::message_delivered(&span, "signal", &result);
        result
    }

    async fn deliver_signal_inner(&self, name: &str, argument: Value) -> Result<(), Error> {
        // Counted first, so that an engine deciding to park this instance sees that something arrived.
        self.touch();
        if self.remote.get().is_some() || self.is_parked() {
            tracing::Span::current().record("message.remote", true);
            // Another engine runs the instance: leave the signal in the store for it.
            if self.has_ended() {
                return Err(self.not_running());
            }
            let message = serde_json::to_value(Message::Signal {
                name: name.to_string(),
                argument,
            })
            .map_err(|e| Error::invalid(format!("the signal could not be serialized: {e}")))?;
            let persistence = Arc::clone(&self.shared()?.persistence);
            return Ok(persistence.post_message(&self.id, message).await?);
        }
        if self.status() != JournalStatus::Running || self.has_ended() {
            return Err(self.not_running());
        }
        let dispatch = self.dispatch().await?;
        let replaying = !lock(&self.pending_signals).is_empty();
        let record = {
            let mut journal = lock(&self.journal);
            SignalRecord {
                name: name.to_string(),
                argument: argument.clone(),
                update: None,
                order: journal.next_order(),
            }
        };
        if replaying {
            // Older signals have not been re-applied yet; this one goes after them.
            lock(&self.pending_signals).push_back(record.clone());
        } else {
            (dispatch.signal)(name, argument)?;
        }
        lock(&self.journal).signals.push(record.clone());
        self.log(LogEntry::Signal(record));
        self.state_changed.notify_waiters();
        self.persist().await
    }

    /// Runs an `#[update]` handler and records it if it accepts. With an `id`, an update that was already accepted
    /// returns its recorded result instead of running again.
    pub(crate) async fn deliver_update(
        &self,
        name: &str,
        argument: Value,
        id: Option<String>,
    ) -> Result<Value, Error> {
        let span = super::observe::message_span("update", name, &self.id);
        let result = self
            .deliver_update_inner(name, argument, id)
            .instrument(span.clone())
            .await;
        super::observe::message_delivered(&span, "update", &result);
        result
    }

    async fn deliver_update_inner(
        &self,
        name: &str,
        argument: Value,
        id: Option<String>,
    ) -> Result<Value, Error> {
        self.touch();
        if self.status() != JournalStatus::Running || self.has_ended() {
            return Err(self.not_running());
        }
        if self.is_parked() {
            return Err(Error::invalid(format!(
                "workflow instance `{}` is being parked; try again",
                self.id
            )));
        }
        if let Some(id) = &id
            && let Some(result) = lock(&self.journal).signals.iter().find_map(|signal| {
                signal
                    .update
                    .as_ref()
                    .filter(|update| update.id.as_deref() == Some(id.as_str()))
                    .map(|update| update.result.clone())
            })
        {
            return Ok(result);
        }
        let dispatch = self.dispatch().await?;
        // An update answers the caller, so it is applied on top of the whole history.
        self.caught_up().await;
        let result = match (dispatch.update)(name, argument.clone())? {
            Ok(result) => result,
            Err(rejection) => return Err(Error::Rejected(rejection.to_string())),
        };
        {
            let mut journal = lock(&self.journal);
            let order = journal.next_order();
            let record = SignalRecord {
                name: name.to_string(),
                argument,
                update: Some(UpdateRecord {
                    id,
                    result: result.clone(),
                }),
                order,
            };
            journal.signals.push(record.clone());
            self.log(LogEntry::Signal(record));
        }
        self.state_changed.notify_waiters();
        self.persist().await?;
        Ok(result)
    }

    pub(crate) async fn query(&self, name: &str) -> Result<Value, Error> {
        let span = super::observe::message_span("query", name, &self.id);
        let result = self.query_inner(name).instrument(span.clone()).await;
        super::observe::message_delivered(&span, "query", &result);
        result
    }

    async fn query_inner(&self, name: &str) -> Result<Value, Error> {
        let dispatch = self.dispatch().await?;
        self.caught_up().await;
        (dispatch.query)(name)
    }

    /// Waits (briefly) until a rebuilt instance has re-applied the signals in its history, so a query or update sees
    /// the state the instance had, not the state it starts from. Replay applies them as soon as the workflow reaches
    /// the point where they arrived, which is normally within moments of a resume.
    async fn caught_up(&self) {
        let started = std::time::Instant::now();
        while !lock(&self.pending_signals).is_empty() && started.elapsed() < Duration::from_secs(5)
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Stores an event for a `wait_for_event`. It is persisted before this returns, so it survives a crash.
    pub(crate) async fn deliver_event(&self, name: &str, payload: Value) -> Result<(), Error> {
        let span = super::observe::message_span("event", name, &self.id);
        let result = self
            .deliver_event_inner(name, payload)
            .instrument(span.clone())
            .await;
        super::observe::message_delivered(&span, "event", &result);
        result
    }

    async fn deliver_event_inner(&self, name: &str, payload: Value) -> Result<(), Error> {
        self.touch();
        if self.status() != JournalStatus::Running || self.has_ended() {
            return Err(self.not_running());
        }
        if self.is_parked() {
            return Err(Error::invalid(format!(
                "workflow instance `{}` is being parked; try again",
                self.id
            )));
        }
        lock(&self.journal)
            .inbox
            .entry(name.to_string())
            .or_default()
            .push_back(payload.clone());
        self.log(LogEntry::Delivered {
            name: name.to_string(),
            payload,
        });
        self.inbox_changed.notify_waiters();
        self.persist().await
    }

    /// Starts the next run of this instance (`continue_as_new`): a fresh journal with `input`, keeping the workflow's
    /// deadline and the events nobody consumed yet.
    async fn begin_next_run(&self, input: Value) -> Result<(), Error> {
        let run = {
            let mut journal = lock(&self.journal);
            journal.run = journal.run.max(1).saturating_add(1);
            journal.steps.clear();
            journal.signals.clear();
            journal.patches.clear();
            let deadline = journal.deadlines.remove(WORKFLOW_DEADLINE);
            journal.deadlines.clear();
            if let Some(deadline) = deadline {
                journal
                    .deadlines
                    .insert(WORKFLOW_DEADLINE.to_string(), deadline);
            }
            if journal.first_input.is_none() {
                journal.first_input = Some(journal.input.clone());
            }
            journal.input = input.clone();
            journal.result = None;
            journal.run
        };
        let marker = {
            let mut tail = lock(&self.tail);
            tail.clear();
            tail.push(LogEntry::NewRun {
                run,
                input: input.clone(),
            });
            lock(&self.journal).log_next
        };
        self.next_seq.store(0, Ordering::SeqCst);
        self.boundary.store(0, Ordering::SeqCst);
        lock(&self.ordinals).clear();
        lock(&self.pending_signals).clear();
        lock(&self.claims).clear();
        self.persist().await?;
        if !self.ephemeral
            && self.replay_only.is_none()
            && let Ok(shared) = self.shared()
        {
            let root = lock(&self.journal).parent.is_none();
            if root {
                let run = shared.indexed_run(&lock(&self.journal));
                shared.record_change(&self.id, &run).await;
            }
            // The new run is complete in the log from the marker on; the older runs' records can go.
            let persistence = Arc::clone(&shared.persistence);
            drop(shared);
            persistence.prune_journal(&self.id, marker).await?;
        }
        super::observe::continued_as_new(&self.workflow);
        self.emit(Event::ContinuedAsNew {
            instance_id: self.id.clone(),
            run,
            input,
            timestamp: self.clock.now(),
        })
        .await
    }

    pub(crate) fn request_cancel(&self) {
        self.touch();
        self.cancel.send_replace(true);
    }

    pub(crate) fn cancel_requested(&self) -> bool {
        *self.cancel.borrow()
    }

    // ---- running steps ----

    fn lookup(&self, spec: &StepSpec, hash: &str) -> Result<Option<StepRecord>, Error> {
        let journal = lock(&self.journal);
        match self.replay {
            ReplayMode::Strict => match journal.steps.get(&spec.seq) {
                None => Ok(None),
                Some(record)
                    if record.kind == spec.kind
                        && record.name == spec.name
                        && record.input_hash == hash =>
                {
                    Ok(Some(record.clone()))
                }
                Some(record) => {
                    Err(self.divergence(spec, Some(format!("{} {}", record.kind, record.name))))
                }
            },
            ReplayMode::Lenient => Ok(journal
                .steps
                .values()
                .find(|record| {
                    record.kind == spec.kind
                        && record.name == spec.name
                        && record.ordinal == spec.ordinal
                })
                .cloned()),
        }
    }

    fn divergence(&self, spec: &StepSpec, recorded: Option<String>) -> Error {
        Error::NonDeterminism(Box::new(Divergence {
            instance_id: self.id.clone(),
            workflow: self.workflow.to_string(),
            step: spec.seq,
            expected: format!("{} {}", spec.kind, spec.name),
            recorded,
            call_site: site(spec.location),
        }))
    }

    fn event_task_name(spec: &StepSpec) -> Option<String> {
        matches!(spec.kind, "call" | "run").then(|| spec.name.clone())
    }

    pub(crate) async fn run_step(self: &Arc<Self>, spec: StepSpec) -> Result<Value, StepError> {
        let hash = hash_of(&spec.input);
        if let Some(record) = self.lookup(&spec, &hash)? {
            self.apply_signals_before(record.order);
            let replay = self.replayed(&spec, &record.outcome);
            self.emit_step_events(&spec, &record.outcome, true)
                .instrument(replay)
                .await?;
            return record.outcome.into_result();
        }
        if let Some(replay_only) = &self.replay_only {
            return if replay_only.allow_frontier {
                self.frontier.notify_one();
                std::future::pending().await
            } else {
                Err(self.divergence(&spec, None).into())
            };
        }
        // The history ends here: whatever arrived after its last record has happened by now.
        self.end_replay();
        self.apply_all_pending();

        let key = self.step_key(&spec);
        let span = super::observe::step_span(&super::observe::StepSpan {
            kind: spec.kind,
            name: &spec.name,
            seq: spec.seq,
            ordinal: spec.ordinal,
            key: &key,
            location: spec.location,
            run: lock(&self.journal).run,
            sleep: match &spec.exec {
                StepExec::Sleep(duration) => Some(*duration),
                StepExec::Task { .. }
                | StepExec::Child(_)
                | StepExec::Start(_)
                | StepExec::Event
                | StepExec::Emit => None,
            },
            timeout: spec.timeout,
            shielded: spec.shielded,
        });
        self.payloads().record(&span, "step.input", &spec.input);
        let result = self
            .run_live_step(&spec, &key, hash)
            .instrument(span.clone())
            .await;
        match &result {
            Err(StepError::Cancelled) => {
                super::observe::step_outcome(
                    &span,
                    &super::observe::StepEnd::Cancelled,
                    self.payloads(),
                );
            }
            Err(StepError::Engine(error)) => super::observe::step_outcome(
                &span,
                &super::observe::StepEnd::Error(error),
                self.payloads(),
            ),
            // Recorded where the outcome was known.
            Ok(_)
            | Err(StepError::Fault(_) | StepError::Timeout { .. } | StepError::ContinuedAsNew(_)) =>
                {}
        }
        result
    }

    /// The trace's view of the instance's payloads (see `EngineBuilder::trace_payloads`).
    fn payloads(&self) -> super::observe::Payloads {
        self.shared()
            .map(|shared| shared.payloads)
            .unwrap_or_default()
    }

    /// Notes a step replayed from the journal in the instance's replay span (opening it at the first one), and
    /// returns that span.
    fn replayed(&self, spec: &StepSpec, outcome: &Outcome) -> tracing::Span {
        let mut replay = lock(&self.replay_span);
        let replay = replay.get_or_insert_with(|| super::observe::Replay::new(&self.id));
        let outcome = match outcome {
            Outcome::Ok(_) => "ok",
            Outcome::Fault(_) => "fault",
            Outcome::Timeout(_) => "timeout",
        };
        replay.step(spec.kind, &spec.name, outcome);
        super::observe::step_replayed_metric(&self.workflow);
        replay.span.clone()
    }

    /// Closes the replay span: the instance has caught up with its journal.
    pub(crate) fn end_replay(&self) {
        lock(&self.replay_span).take();
    }

    /// Runs a step that has no record, inside its step span, and records it.
    async fn run_live_step(
        self: &Arc<Self>,
        spec: &StepSpec,
        key: &str,
        hash: String,
    ) -> Result<Value, StepError> {
        if let Some(task_name) = Self::event_task_name(spec) {
            self.emit(Event::TaskStarted {
                instance_id: self.id.clone(),
                task_name,
                input: spec.input.clone(),
                replayed: false,
                timestamp: self.clock.now(),
            })
            .await?;
        }
        if !spec.shielded && self.cancel_requested() {
            return Err(StepError::Cancelled);
        }
        // A task step counts as in flight until its result is recorded, so shutdown waits for the record too.
        let _active = match (&spec.exec, self.shared()) {
            (StepExec::Task { .. }, Ok(shared)) => {
                Some(ActiveTask::start(Arc::clone(&shared.active_tasks)))
            }
            _ => None,
        };
        // Working steps keep the instance from being parked; a timer or an event being waited for does not.
        let _busy = match spec.exec {
            StepExec::Sleep(_) | StepExec::Event => None,
            StepExec::Task { .. } | StepExec::Child(_) | StepExec::Start(_) | StepExec::Emit => {
                Some(BusyStep::start(self))
            }
        };
        let started = std::time::Instant::now();
        let live = self.run_live(spec, key);
        let outcome = if spec.shielded {
            live.await?
        } else {
            tokio::select! {
                outcome = live => outcome?,
                () = cancelled(self.cancel.subscribe()) => {
                    if matches!(spec.exec, StepExec::Child(_))
                        && let Ok(shared) = self.shared()
                    {
                        shared.cancel(&format!("{}/{}", self.id, spec.seq));
                    }
                    return Err(StepError::Cancelled);
                }
            }
        };
        let end = match &outcome {
            Outcome::Ok(value) => super::observe::StepEnd::Ok(value),
            Outcome::Fault(fault) => super::observe::StepEnd::Fault(fault),
            Outcome::Timeout(detail) => super::observe::StepEnd::Timeout(detail),
        };
        super::observe::step_finished(&spec.name, spec.kind, end.as_str(), started.elapsed());
        super::observe::step_outcome(&tracing::Span::current(), &end, self.payloads());
        self.record(spec, key, hash, &outcome);
        self.persist().await?;
        if let Ok(shared) = self.shared()
            && shared.step_recorded()
        {
            // A simulated crash right after this step was made durable: every instance (this one included) stops.
            shared.abandon_all();
            drop(shared);
            return std::future::pending().await;
        }
        self.emit_step_events(spec, &outcome, false).await?;
        outcome.into_result()
    }

    /// Runs a step that has no record, applying its timeout.
    async fn run_live(self: &Arc<Self>, spec: &StepSpec, key: &str) -> Result<Outcome, Error> {
        Ok(match spec.timeout {
            Some(limit) => {
                let deadline = self.deadline(format!("timeout:{key}"), limit).await?;
                let clock = Arc::clone(&self.clock);
                tokio::select! {
                    outcome = self.execute_live(spec, key) => outcome?,
                    () = clock.sleep_until(deadline) => {
                        if matches!(spec.exec, StepExec::Child(_))
                            && let Ok(shared) = self.shared()
                        {
                            // A child that ran out of time is stopped, not left running unobserved.
                            shared.cancel(&format!("{}/{}", self.id, spec.seq));
                        }
                        Outcome::Timeout(format!(
                            "{} `{}` exceeded its timeout of {limit:?}",
                            step_noun(spec.kind),
                            spec.name
                        ))
                    }
                }
            }
            None => self.execute_live(spec, key).await?,
        })
    }

    /// Writes a live step's outcome into the journal (in memory; the caller persists).
    fn record(&self, spec: &StepSpec, key: &str, hash: String, outcome: &Outcome) {
        {
            let mut journal = lock(&self.journal);
            for deadline in [format!("timeout:{key}"), format!("sleep:{key}")] {
                if journal.deadlines.remove(&deadline).is_some() {
                    self.log(LogEntry::DeadlineCleared { key: deadline });
                }
            }
            if spec.kind == "event" && matches!(outcome, Outcome::Ok(_)) {
                // The event moves from the inbox into the step's record in one write.
                if let Some(queue) = journal.inbox.get_mut(&spec.name) {
                    queue.pop_front();
                    if queue.is_empty() {
                        journal.inbox.remove(&spec.name);
                    }
                }
                self.log(LogEntry::Consumed {
                    name: spec.name.clone(),
                });
                let mut claims = lock(&self.claims);
                if let Some(claimed) = claims.get_mut(&spec.name) {
                    *claimed = claimed.saturating_sub(1);
                }
            }
            let entry = journal.insert(
                self.replay,
                spec.seq,
                StepRecord {
                    kind: spec.kind.to_string(),
                    name: spec.name.clone(),
                    ordinal: spec.ordinal,
                    input_hash: hash,
                    call_site: site(spec.location),
                    outcome: outcome.clone(),
                    order: 0,
                },
            );
            self.log(entry);
        }
    }

    /// The durable deadline stored under `key`, recording `now + duration` the first time.
    async fn deadline(&self, key: String, duration: Duration) -> Result<DateTime<Utc>, Error> {
        let existing = lock(&self.journal).deadlines.get(&key).copied();
        if let Some(deadline) = existing {
            return Ok(deadline);
        }
        let deadline = super::clock::after(self.clock.now(), duration);
        lock(&self.journal).deadlines.insert(key.clone(), deadline);
        self.log(LogEntry::Deadline { key, at: deadline });
        self.persist().await?;
        Ok(deadline)
    }

    async fn emit_step_events(
        &self,
        spec: &StepSpec,
        outcome: &Outcome,
        replayed: bool,
    ) -> Result<(), Error> {
        let Some(task_name) = Self::event_task_name(spec) else {
            return Ok(());
        };
        let now = self.clock.now();
        if replayed {
            self.emit(Event::TaskStarted {
                instance_id: self.id.clone(),
                task_name: task_name.clone(),
                input: spec.input.clone(),
                replayed: true,
                timestamp: now,
            })
            .await?;
        }
        let event = match outcome {
            Outcome::Ok(result) => Event::TaskCompleted {
                instance_id: self.id.clone(),
                task_name,
                result: result.clone(),
                replayed,
                timestamp: now,
            },
            Outcome::Fault(fault) => Event::TaskFaulted {
                instance_id: self.id.clone(),
                task_name,
                error: fault.to_string(),
                replayed,
                timestamp: now,
            },
            Outcome::Timeout(detail) => Event::TaskFaulted {
                instance_id: self.id.clone(),
                task_name,
                error: detail.clone(),
                replayed,
                timestamp: now,
            },
        };
        self.emit(event).await
    }

    async fn execute_live(self: &Arc<Self>, spec: &StepSpec, key: &str) -> Result<Outcome, Error> {
        match &spec.exec {
            StepExec::Task {
                target: TaskTarget::Native(name),
                options,
            } => self.run_native(spec, name, options).await,
            // The engine's shared state is only borrowed to start things: holding it while a step waits would keep a
            // dropped engine (and its store) alive for as long as the step runs.
            #[cfg(feature = "yaml")]
            StepExec::Task {
                target: TaskTarget::Catalog { name, version },
                ..
            } => {
                let child = {
                    let shared = self.shared()?;
                    let definition = shared.yaml.catalogs.load(name, version).await?;
                    Child::Running(
                        shared
                            .launch_definition(&definition, spec.input.clone())
                            .await?
                            .core,
                    )
                };
                Ok(into_outcome(child.outcome().await))
            }
            StepExec::Child(target) => {
                let child = {
                    let shared = self.shared()?;
                    match target {
                        RunTarget::Native(info) => {
                            tracing::Span::current().record(
                                "child.instance.id",
                                format!("{}/{}", self.id, spec.seq).as_str(),
                            );
                            shared
                                .start_native_child(
                                    &self.id,
                                    format!("{}/{}", self.id, spec.seq),
                                    &info.id,
                                    spec.input.clone(),
                                )
                                .await
                        }
                        #[cfg(feature = "yaml")]
                        RunTarget::Definition(definition) => shared
                            .launch_definition(definition, spec.input.clone())
                            .await
                            .map(|launched| Child::Running(launched.core)),
                        #[cfg(feature = "yaml")]
                        RunTarget::Catalog { name, version } => {
                            match shared.yaml.catalogs.load(name, version).await {
                                Ok(definition) => shared
                                    .launch_definition(&definition, spec.input.clone())
                                    .await
                                    .map(|launched| Child::Running(launched.core)),
                                Err(error) => Err(error),
                            }
                        }
                    }
                };
                let result = match child {
                    Ok(child) => child.outcome().await,
                    Err(error) => Err(error),
                };
                Ok(into_outcome(result))
            }
            StepExec::Start(target) => {
                let shared = self.shared()?;
                let id = format!("{}/{}", self.id, spec.seq);
                match target {
                    RunTarget::Native(info) => {
                        let entry = shared.find_workflow(&info.id)?;
                        // A started workflow is on its own: no parent, so it is recovered and listed by itself.
                        let journal = match shared.load_journal(&id).await? {
                            Some(journal) => journal,
                            None => Journal::new(info.id.clone(), spec.input.clone()),
                        };
                        tracing::Span::current().record("child.instance.id", id.as_str());
                        shared
                            .launch_in(
                                id.clone(),
                                entry,
                                spec.input.clone(),
                                journal,
                                super::observe::Parent::Detached,
                            )
                            .await?;
                        Ok(Outcome::Ok(Value::String(id)))
                    }
                    #[cfg(feature = "yaml")]
                    RunTarget::Definition(definition) => {
                        let launched = shared
                            .launch_definition(definition, spec.input.clone())
                            .await?;
                        Ok(Outcome::Ok(Value::String(launched.core.id.clone())))
                    }
                    #[cfg(feature = "yaml")]
                    RunTarget::Catalog { name, version } => {
                        let definition = shared.yaml.catalogs.load(name, version).await?;
                        let launched = shared
                            .launch_definition(&definition, spec.input.clone())
                            .await?;
                        Ok(Outcome::Ok(Value::String(launched.core.id.clone())))
                    }
                }
            }
            StepExec::Emit => {
                let mut event: super::event::CloudEvent =
                    serde_json::from_value(spec.input.clone())
                        .map_err(|e| Error::invalid(format!("the event could not be read: {e}")))?;
                if event.id.is_empty() {
                    // Stable across replays and restarts, so a consumer can drop duplicates.
                    event.id = format!("{}/{key}", self.id);
                }
                if event.source.is_empty() {
                    event.source = format!("jackdaw:{}", self.workflow);
                }
                // Live only: a replayed `emit` has its record and does not reach this code again.
                #[cfg(feature = "yaml")]
                if let Ok(shared) = self.shared()
                    && let Ok(json) = serde_json::to_value(&event)
                {
                    shared.yaml.legacy.publish(json).await;
                }
                super::observe::event_emitted(&event.event_type);
                self.emit(Event::Emitted {
                    instance_id: self.id.clone(),
                    event,
                    timestamp: self.clock.now(),
                })
                .await?;
                Ok(Outcome::Ok(Value::Null))
            }
            StepExec::Sleep(duration) => {
                let deadline = self.deadline(format!("sleep:{key}"), *duration).await?;
                self.clock.sleep_until(deadline).await;
                Ok(Outcome::Ok(Value::Null))
            }
            StepExec::Event => loop {
                let arrived = self.inbox_changed.notified();
                tokio::pin!(arrived);
                arrived.as_mut().enable();
                {
                    let journal = lock(&self.journal);
                    let mut claims = lock(&self.claims);
                    let claimed = claims.entry(spec.name.clone()).or_insert(0);
                    if let Some(payload) = journal
                        .inbox
                        .get(&spec.name)
                        .and_then(|queue| queue.get(*claimed))
                    {
                        *claimed = claimed.saturating_add(1);
                        return Ok(Outcome::Ok(payload.clone()));
                    }
                }
                arrived.await;
            },
        }
    }

    async fn run_native(
        self: &Arc<Self>,
        spec: &StepSpec,
        name: &str,
        options: &TaskOptions,
    ) -> Result<Outcome, Error> {
        let (task, cache, limits, outside, store) = {
            let shared = self.shared()?;
            let task = shared
                .registry
                .tasks
                .get(name)
                .ok_or_else(|| Error::invalid(format!("no task named `{name}` is registered")))?
                .clone();
            // A task whose heartbeats the worker waits for has to run where it can hear them.
            let outside = match (options.placement, shared.remote_tasks.get()) {
                (_, None | Some(super::remote::RemoteMode::InProcess))
                | (Placement::Call | Placement::Local, _) => None,
                (Placement::FanOut | Placement::Remote, Some(mode)) => {
                    options.heartbeat_timeout.is_none().then(|| mode.clone())
                }
            };
            (
                task,
                Arc::clone(&shared.cache),
                Arc::clone(&shared.limits),
                outside,
                Arc::clone(&shared.persistence),
            )
        };
        let cache_key = compute_cache_key(name, &spec.input);
        let cached = options.cache.unwrap_or(task.cached);
        if cached {
            let hit = cache.get(&cache_key).await?;
            tracing::Span::current().record("cache.hit", hit.is_some());
            super::observe::cache_lookup(name, hit.is_some());
            if let Some(hit) = hit {
                return Ok(Outcome::Ok(hit.output));
            }
        }
        let attempts = options.retry.as_ref().map_or(1, Retry::attempts);
        let heartbeat = super::task::Heartbeat::new();
        let idempotency_key = format!("{}/{}", self.id, spec.seq);
        let mut attempt = 1;
        // `attempt` is recorded once, when the step is done: a trace backend keeps every value a field is given.
        let outcome = loop {
            let attempt_span = super::observe::attempt_span(name, attempt, &idempotency_key);
            let started = std::time::Instant::now();
            let result = async {
                // Taken before the heartbeat watch starts: a call waiting for its permit cannot send heartbeats.
                let permit = limits.acquire(&task).await;
                let context = TaskContext::new(&self.id, name, attempt, idempotency_key.clone())
                    .with_cancel(self.cancel.subscribe())
                    .with_heartbeat(Arc::clone(&heartbeat));
                let call = match &outside {
                    Some(super::remote::RemoteMode::Subprocess { program }) => {
                        let request = super::remote::Request {
                            task: name.to_string(),
                            instance_id: self.id.clone(),
                            attempt,
                            idempotency_key: idempotency_key.clone(),
                            input: spec.input.clone(),
                        };
                        let program = program.clone();
                        let call: BoxFuture<'static, Result<Value, super::error::TaskError>> =
                            Box::pin(async move {
                                // Held for as long as the child runs, like the permit of a call in the worker.
                                let _permit = permit;
                                super::remote::run_in_subprocess(program, request).await
                            });
                        call
                    }
                    Some(super::remote::RemoteMode::Kubernetes) => {
                        let record = crate::persistence::TaskAttempt {
                            id: super::remote::attempt_id(&self.id, spec.seq, attempt),
                            task: name.to_string(),
                            workflow: format!("{}/{}", self.workflow.namespace, self.workflow.name),
                            version: self.workflow.version.clone(),
                            instance_id: self.id.clone(),
                            attempt,
                            idempotency_key: idempotency_key.clone(),
                            input: spec.input.clone(),
                            reply: None,
                            created_at: self.clock.now(),
                        };
                        let store = Arc::clone(&store);
                        let call: BoxFuture<'static, Result<Value, super::error::TaskError>> =
                            Box::pin(async move {
                                let _permit = permit;
                                super::remote::run_in_kubernetes(store, record).await
                            });
                        call
                    }
                    Some(super::remote::RemoteMode::InProcess) | None => {
                        task.invoke(context, spec.input.clone(), permit)
                    }
                };
                match options.heartbeat_timeout {
                    Some(limit) => {
                        tokio::select! {
                            result = call => result,
                            () = self.watch_heartbeats(&heartbeat, limit) => {
                                super::observe::heartbeat_timed_out(name);
                                Err(super::error::TaskError::retryable(
                                    format!("task `{name}` sent no heartbeat for {limit:?}"),
                                ))
                            }
                        }
                    }
                    None => call.await,
                }
            }
            .instrument(attempt_span.clone())
            .await;
            super::observe::attempt_ended(
                &attempt_span,
                name,
                result
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| (&*error.fault, error.retryable)),
                started.elapsed(),
            );
            match result {
                Ok(value) => {
                    if cached {
                        cache
                            .set(CacheEntry {
                                key: cache_key,
                                inputs: spec.input.clone(),
                                output: value.clone(),
                                timestamp: Utc::now(),
                            })
                            .await?;
                    }
                    break Outcome::Ok(value);
                }
                Err(error) if error.retryable && attempt < attempts => {
                    super::observe::task_retried(name);
                    self.emit(Event::TaskRetried {
                        instance_id: self.id.clone(),
                        task_name: name.to_string(),
                        attempt,
                        timestamp: self.clock.now(),
                    })
                    .await?;
                    let delay = error
                        .next_retry_delay
                        .or_else(|| {
                            options
                                .retry
                                .as_ref()
                                .map(|retry| retry.delay_after(attempt))
                        })
                        .unwrap_or_default();
                    super::clock::sleep(self.clock.as_ref(), delay)
                        .instrument(super::observe::backoff_span(name, attempt, delay))
                        .await;
                    attempt = attempt.saturating_add(1);
                }
                Err(error) => break Outcome::Fault(*error.fault),
            }
        };
        tracing::Span::current().record("attempt", attempt);
        Ok(outcome)
    }
}

impl InstanceCore {
    /// Resolves when `limit` passes without a heartbeat.
    async fn watch_heartbeats(&self, heartbeat: &super::task::Heartbeat, limit: Duration) {
        let mut beats = heartbeat.beats.subscribe();
        beats.borrow_and_update();
        loop {
            let silence = super::clock::sleep(self.clock.as_ref(), limit);
            tokio::select! {
                () = silence => return,
                changed = beats.changed() => {
                    if changed.is_err() {
                        return std::future::pending().await;
                    }
                }
            }
        }
    }
}

fn step_noun(kind: &str) -> &'static str {
    match kind {
        "call" => "task",
        "run" => "child workflow",
        "sleep" => "sleep",
        "event" => "wait for event",
        _ => "step",
    }
}

fn into_outcome(result: Result<Value, Error>) -> Outcome {
    match result {
        Ok(value) => Outcome::Ok(value),
        Err(Error::Faulted(fault)) => Outcome::Fault(fault),
        Err(Error::Timeout { detail }) => Outcome::Timeout(detail),
        Err(other) => Outcome::Fault(Fault {
            kind: error_types::RUNTIME.to_string(),
            status: None,
            title: None,
            detail: Some(other.to_string()),
            instance: None,
        }),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Driving a workflow
// ---------------------------------------------------------------------------------------------------------------

/// How long a cancelled workflow may take to finish its clean-up before it is stopped.
const CANCEL_GRACE: Duration = Duration::from_secs(60);

/// The journal key of a workflow's own deadline (see `ExecuteOptions::timeout`).
pub(crate) const WORKFLOW_DEADLINE: &str = "workflow";

enum Ended<T> {
    Finished(T),
    Cancelled,
    TimedOut,
    Frontier,
}

async fn cancelled(mut cancel: watch::Receiver<bool>) {
    while !*cancel.borrow_and_update() {
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Runs workflow `W` for `core` until it finishes, is cancelled, or (when only replaying) reaches the end of its history.
pub(crate) async fn drive<W: WorkflowDef>(
    core: Arc<InstanceCore>,
    input: Value,
) -> Result<Value, Error> {
    let view = WorkflowContextView::new(&core.id);
    let state = Arc::new(Mutex::new(W::init(&view)));

    let signals: HashMap<&'static str, _> = W::signals()
        .into_iter()
        .map(|handler| (handler.name, handler))
        .collect();
    let queries: HashMap<&'static str, _> = W::queries()
        .into_iter()
        .map(|handler| (handler.name, handler))
        .collect();
    let updates: HashMap<&'static str, _> = W::updates()
        .into_iter()
        .map(|handler| (handler.name, handler))
        .collect();
    let (signal_state, query_state, update_state) =
        (Arc::clone(&state), Arc::clone(&state), Arc::clone(&state));
    let (signal_id, query_id, update_id) = (core.id.clone(), core.id.clone(), core.id.clone());
    let dispatch = Dispatch {
        signal: Box::new(move |name, argument| {
            let handler = signals
                .get(name)
                .ok_or_else(|| Error::invalid(format!("workflow has no signal named `{name}`")))?;
            let mut state = lock(&signal_state);
            let mut context = SyncWorkflowContext::<W>::new(&signal_id);
            (handler.apply)(&mut state, &mut context, argument).map_err(Error::invalid)
        }),
        update: Box::new(move |name, argument| {
            let handler = updates
                .get(name)
                .ok_or_else(|| Error::invalid(format!("workflow has no update named `{name}`")))?;
            let mut state = lock(&update_state);
            let mut context = SyncWorkflowContext::<W>::new(&update_id);
            (handler.apply)(&mut state, &mut context, argument).map_err(Error::invalid)
        }),
        query: Box::new(move |name| {
            let handler = queries
                .get(name)
                .ok_or_else(|| Error::invalid(format!("workflow has no query named `{name}`")))?;
            let view = WorkflowContextView::new(&query_id);
            (handler.read)(&lock(&query_state), &view).map_err(Error::Engine)
        }),
    };
    core.dispatch.get_or_init(|| dispatch);
    core.dispatch_ready.notify_waiters();

    // Signals from journals written before signals were ordered are applied up front, as they always were. Ordered
    // signals are applied as replay reaches the point in history where they arrived.
    let unordered: Vec<SignalRecord> = lock(&core.journal)
        .signals
        .iter()
        .filter(|signal| signal.order == 0)
        .cloned()
        .collect();
    for signal in unordered {
        core.apply_signal(&signal);
    }

    let mut input = input;
    let mut first_run = true;
    let ended = loop {
        let typed: W::In = serde_json::from_value(input.clone()).map_err(|e| {
            Error::Faulted(Fault::validation(format!(
                "the workflow's input does not match its type: {e}"
            )))
        })?;

        if first_run {
            let resumed = core.boundary.load(Ordering::SeqCst) > 0;
            core.emit(if resumed {
                Event::WorkflowResumed {
                    instance_id: core.id.clone(),
                    timestamp: core.clock.now(),
                }
            } else {
                Event::WorkflowStarted {
                    instance_id: core.id.clone(),
                    workflow: core.workflow.to_string(),
                    input: lock(&core.journal).input.clone(),
                    timestamp: core.clock.now(),
                }
            })
            .await?;
        }
        first_run = false;

        let mut context = WorkflowContext::<W>::new(Arc::clone(&core), Arc::clone(&state));
        let frontier_possible = core
            .replay_only
            .as_ref()
            .is_some_and(|replay| replay.allow_frontier);
        let run = W::run(&mut context, typed);
        tokio::pin!(run);
        let deadline = lock(&core.journal)
            .deadlines
            .get(WORKFLOW_DEADLINE)
            .copied();
        let timed_out = async {
            match deadline {
                Some(deadline) if core.replay_only.is_none() => {
                    core.clock.sleep_until(deadline).await
                }
                Some(_) | None => std::future::pending().await,
            }
        };
        let ended = tokio::select! {
            result = &mut run => Ended::Finished(result),
            () = timed_out => Ended::TimedOut,
            () = cancelled(core.cancel.subscribe()) => {
                // Pending steps now fail with `StepError::Cancelled`; give the workflow the chance to clean up.
                match tokio::time::timeout(CANCEL_GRACE, &mut run).await {
                    Ok(result) => Ended::Finished(result),
                    Err(_) => Ended::Cancelled,
                }
            }
            () = core.frontier.notified(), if frontier_possible => Ended::Frontier,
        };
        match ended {
            Ended::Finished(Err(StepError::ContinuedAsNew(next))) => {
                if core.replay_only.is_some() {
                    // A replay covers one run; reaching its end is reaching the end of that history.
                    break Ended::Frontier;
                }
                core.begin_next_run((*next).clone()).await?;
                *lock(&state) = W::init(&view);
                input = *next;
            }
            other @ (Ended::Finished(_) | Ended::Cancelled | Ended::TimedOut | Ended::Frontier) => {
                break other;
            }
        }
    };

    let mut result = match ended {
        Ended::Finished(Ok(output)) => serde_json::to_value(output).map_err(|e| {
            Error::Engine(format!(
                "the workflow's output could not be serialized: {e}"
            ))
        }),
        Ended::Finished(Err(error)) => Err(Error::from(error)),
        Ended::Cancelled => Err(Error::Cancelled),
        Ended::TimedOut => Err(Error::Timeout {
            detail: format!("workflow {} ran past its execution timeout", core.workflow),
        }),
        Ended::Frontier => Ok(Value::Null),
    };
    if core.replay_only.is_some() {
        return result;
    }

    core.finish(&result);
    match core.persist().await {
        Ok(()) => core.ended_durably.store(true, Ordering::SeqCst),
        Err(error) => {
            // The end could not be recorded: report that instead. The store still says "running", so a new engine
            // will resume the instance.
            result = Err(error);
        }
    }
    let terminal = match &result {
        Ok(output) => Event::WorkflowCompleted {
            instance_id: core.id.clone(),
            output: output.clone(),
            timestamp: core.clock.now(),
        },
        Err(Error::Cancelled) => Event::WorkflowCancelled {
            instance_id: core.id.clone(),
            timestamp: core.clock.now(),
        },
        Err(error) => Event::WorkflowFailed {
            instance_id: core.id.clone(),
            error: error.to_string(),
            timestamp: core.clock.now(),
        },
    };
    if let Err(error) = core.emit_terminal(terminal).await
        && result.is_ok()
    {
        result = Err(error);
    }
    result
}

impl InstanceCore {
    /// Emits a terminal event and closes the stream after it.
    async fn emit_terminal(&self, event: Event) -> Result<(), Error> {
        self.end_replay();
        let emitted = self.emit(event).await;
        self.log.close();
        emitted
    }

    /// Waits until `condition` holds for the workflow's state. While replaying, recorded signals are applied one at a
    /// time until it does, which is how the original run got past this point.
    pub(crate) async fn wait_until(
        &self,
        condition: &(dyn Fn() -> bool + Send + Sync),
        location: &'static Location<'static>,
    ) -> Result<(), StepError> {
        loop {
            let changed = self.state_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if condition() {
                return Ok(());
            }
            if self.apply_next_pending() {
                continue;
            }
            if self.replay_only.is_none() && self.cancel_requested() {
                return Err(StepError::Cancelled);
            }
            if let Some(replay_only) = &self.replay_only {
                // No signal is left to apply, so nothing in the history ever satisfied the condition.
                if replay_only.allow_frontier {
                    self.frontier.notify_one();
                    return std::future::pending().await;
                }
                return Err(Error::NonDeterminism(Box::new(Divergence {
                    instance_id: self.id.clone(),
                    workflow: self.workflow.to_string(),
                    step: self.next_seq.load(Ordering::SeqCst),
                    expected: "a signal that satisfies wait_condition".to_string(),
                    recorded: None,
                    call_site: site(location),
                }))
                .into());
            }
            let mut cancel = self.cancel.subscribe();
            tokio::select! {
                () = &mut changed => {}
                _ = cancel.changed() => {}
            }
        }
    }
}

/// What `Engine::replay_all` does for one stored instance: replay its journal and see whether the code still agrees.
pub(crate) async fn replay_instance(
    shared: &Arc<Shared>,
    id: &str,
) -> Result<Option<Divergence>, Error> {
    let Some(journal) = shared.load_journal(id).await? else {
        return Ok(None);
    };
    let Ok(entry) = shared.find_workflow(&journal.workflow) else {
        return Ok(None); // not a workflow this engine knows
    };
    let core = InstanceCore::new(
        id.to_string(),
        entry.id.clone(),
        entry.replay,
        Arc::downgrade(shared),
        journal.clone(),
        Some(ReplayOnly {
            allow_frontier: true,
        }),
        true,
    );
    match entry.runner.spawn(core, journal.input).await {
        Err(Error::NonDeterminism(divergence)) => Ok(Some(*divergence)),
        // A store failure is a real error; anything else is how the workflow itself ended, which a replay reproduces.
        Err(error @ (Error::Persistence(_) | Error::Cache(_))) => Err(error),
        Ok(_)
        | Err(
            Error::Faulted(_)
            | Error::Cancelled
            | Error::Timeout { .. }
            | Error::Invalid(_)
            | Error::NotFound(_)
            | Error::Engine(_)
            | Error::Rejected(_),
        ) => Ok(None),
    }
}

/// How often the events a YAML instance's tasks wrote to the store are looked for.
#[cfg(feature = "yaml")]
const TASK_EVENT_POLL: Duration = Duration::from_millis(100);

/// Publishes the task events of a YAML instance as the YAML engine stores them.
#[cfg(feature = "yaml")]
struct TaskEvents {
    persistence: Arc<dyn PersistenceProvider>,
    id: String,
    /// How many events the instance had stored before this run: those are replayed.
    history: usize,
    /// How many of the instance's stored events have been looked at.
    seen: usize,
}

#[cfg(feature = "yaml")]
impl TaskEvents {
    /// Publishes the task events stored since the last call; those stored before the run are marked as replayed.
    // Only a task's own events are published; the workflow's come from the YAML engine's channel.
    #[allow(clippy::wildcard_enum_match_arm)]
    async fn publish(&mut self, log: &EventLog) {
        let Ok(stored) = self.persistence.get_events(&self.id).await else {
            return;
        };
        let total = stored.len();
        for (index, event) in stored.into_iter().enumerate().skip(self.seen) {
            let event = Event::from_stored(event);
            let before = index < self.history;
            let event = match event {
                Event::TaskStarted {
                    instance_id,
                    task_name,
                    input,
                    timestamp,
                    ..
                } => Event::TaskStarted {
                    instance_id,
                    task_name,
                    input,
                    replayed: before,
                    timestamp,
                },
                Event::TaskCompleted {
                    instance_id,
                    task_name,
                    result,
                    timestamp,
                    ..
                } => Event::TaskCompleted {
                    instance_id,
                    task_name,
                    result,
                    replayed: before,
                    timestamp,
                },
                Event::TaskFaulted {
                    instance_id,
                    task_name,
                    error,
                    timestamp,
                    ..
                } => Event::TaskFaulted {
                    instance_id,
                    task_name,
                    error,
                    replayed: before,
                    timestamp,
                },
                event @ Event::TaskRetried { .. } if !before => event,
                _ => continue,
            };
            log.push(event);
        }
        self.seen = total;
    }
}
