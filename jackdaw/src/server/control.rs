use crate::api::{
    Deletion, Engine, Error, Event, InstanceDetails, InstanceInfo, ListFilter, RunMetadata,
    RunOrder, Status, Submitted, WorkerInfo, WorkflowCatalogEntry, WorkflowId,
};
use crate::persistence::TaskAttempt;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// A request to start a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitRequest {
    /// The workflow to run.
    pub workflow: WorkflowId,
    /// The run's id. Without one, the server generates it. Repeating a request with the same id is safe.
    #[serde(default)]
    pub id: Option<String>,
    /// The workflow's input. `null` if it takes none.
    #[serde(default)]
    pub input: Value,
    /// Short key-value pairs to find the run by.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Anything else to keep with the run.
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
}

/// A run in a list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunSummary {
    /// The run's id.
    pub id: String,
    /// The workflow it runs.
    pub workflow: WorkflowId,
    /// `pending`, `running`, `completed`, `faulted` or `cancelled`.
    pub status: String,
    /// When it started.
    pub started_at: Option<DateTime<Utc>>,
    /// When its journal last changed.
    pub updated_at: Option<DateTime<Utc>>,
    /// The input it was first started with, where the engine keeps it.
    pub input: Option<Value>,
    /// The labels it was submitted with.
    pub labels: BTreeMap<String, String>,
    /// The annotations it was submitted with.
    pub annotations: BTreeMap<String, String>,
    /// When its deletion was asked for, while it is still being cancelled.
    pub deletion_requested_at: Option<DateTime<Utc>>,
}

/// One run in detail.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunDetails {
    /// The run's id, workflow, status and times.
    #[serde(flatten)]
    pub summary: RunSummary,
    /// Which run of the instance this is (see `continue_as_new`); the first is 1.
    pub run: u32,
    /// How many steps the current run has recorded.
    pub steps: usize,
    /// Durable timers that have not fired, as `key` and the time they fire.
    pub timers: Vec<(String, DateTime<Utc>)>,
}

/// Something that happened in a run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RunEvent {
    /// The event's name, e.g. `TaskCompleted` (see [`Event::name`](crate::api::Event::name)).
    pub kind: String,
    /// When it happened.
    pub at: Option<DateTime<Utc>>,
    /// The task or child workflow it is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// The attempt that just failed, for a retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// Its payload: the input of a start, the result of a task, the output of the workflow, a published event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// Why it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl From<Event> for RunEvent {
    fn from(event: Event) -> Self {
        let mut record = Self {
            kind: event.name().to_string(),
            ..Self::default()
        };
        let at = match event {
            Event::WorkflowStarted {
                input, timestamp, ..
            } => {
                record.data = Some(input);
                timestamp
            }
            Event::WorkflowResumed { timestamp, .. }
            | Event::WorkflowCancelled { timestamp, .. } => timestamp,
            Event::TaskStarted {
                task_name,
                input,
                timestamp,
                ..
            } => {
                record.task = Some(task_name);
                record.data = Some(input);
                timestamp
            }
            Event::TaskCompleted {
                task_name,
                result,
                timestamp,
                ..
            } => {
                record.task = Some(task_name);
                record.data = Some(result);
                timestamp
            }
            Event::TaskFaulted {
                task_name,
                error,
                timestamp,
                ..
            } => {
                record.task = Some(task_name);
                record.error = Some(error);
                timestamp
            }
            Event::TaskRetried {
                task_name,
                attempt,
                timestamp,
                ..
            } => {
                record.task = Some(task_name);
                record.attempt = Some(attempt);
                timestamp
            }
            Event::WorkflowCompleted {
                output, timestamp, ..
            } => {
                record.data = Some(output);
                timestamp
            }
            Event::WorkflowFailed {
                error, timestamp, ..
            } => {
                record.error = Some(error);
                timestamp
            }
            Event::ContinuedAsNew {
                input, timestamp, ..
            } => {
                record.data = Some(input);
                timestamp
            }
            Event::Emitted {
                event, timestamp, ..
            } => {
                record.data = serde_json::to_value(event).ok();
                timestamp
            }
            // A YAML engine event without a variant of its own: its name is all this says.
            Event::Other(_) => return record,
        };
        record.at = Some(at);
        record
    }
}

/// What happened to a run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    /// It appeared after the revision asked about.
    Added,
    /// It existed, and its status (or run number) changed.
    Modified,
    /// It was purged.
    Deleted,
}

/// A change to one run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunChange {
    /// What happened.
    pub kind: ChangeKind,
    /// The run's id.
    pub id: String,
    /// The revision of the change.
    pub revision: u64,
    /// The run as it is now (which may be newer than `revision`). `None` once deleted.
    pub run: Option<RunSummary>,
}

/// A page of the change feed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Changes {
    /// Ask for the changes after this revision next.
    pub revision: u64,
    /// The changes, in revision order.
    pub changes: Vec<RunChange>,
}

/// The most changes one call to [`Control::changes`] looks at.
pub(super) const CHANGE_PAGE: usize = 500;

/// The parameters of the HTTP and MCP lists.
#[derive(Debug, Default, Deserialize)]
pub(super) struct ListParams {
    pub status: Option<String>,
    pub workflow: Option<String>,
    pub search: Option<String>,
    /// `newest` or `oldest` (the default).
    pub order: Option<String>,
    pub limit: Option<usize>,
    pub after: Option<String>,
}

impl ListParams {
    /// The filter they stand for, or what is wrong with them.
    pub(super) fn filter(self) -> Result<ListFilter, String> {
        let limit = self.limit.unwrap_or(RUN_PAGE).clamp(1, RUN_PAGE_MAX);
        let mut filter = ListFilter::new().limit(limit);
        if let Some(name) = &self.status {
            let status = parse_status(name).ok_or_else(|| format!("unknown status `{name}`"))?;
            filter = filter.status(status);
        }
        if let Some(workflow) = self.workflow {
            filter = filter.workflow(workflow);
        }
        if let Some(search) = self.search {
            filter = filter.search(search);
        }
        match self.order.as_deref() {
            None | Some("oldest") => {}
            Some("newest") => filter = filter.order(RunOrder::NewestFirst),
            Some(other) => return Err(format!("unknown order `{other}`")),
        }
        if let Some(after) = self.after {
            filter = filter.after(after);
        }
        Ok(filter)
    }
}

pub(super) fn parse_status(name: &str) -> Option<Status> {
    [
        Status::Pending,
        Status::Running,
        Status::Completed,
        Status::Faulted,
        Status::Cancelled,
    ]
    .into_iter()
    .find(|status| status.name() == name)
}

impl From<InstanceInfo> for RunSummary {
    fn from(info: InstanceInfo) -> Self {
        Self {
            id: info.id,
            workflow: info.workflow,
            status: info.status.name().to_string(),
            started_at: info.started_at,
            updated_at: info.updated_at,
            input: info.input,
            labels: info.metadata.labels,
            annotations: info.metadata.annotations,
            deletion_requested_at: info.deletion_requested_at,
        }
    }
}

impl From<InstanceDetails> for RunDetails {
    fn from(details: InstanceDetails) -> Self {
        Self {
            summary: RunSummary {
                id: details.id,
                workflow: details.workflow,
                status: details.status.name().to_string(),
                started_at: details.started_at,
                updated_at: details.updated_at,
                input: details.submitted_input,
                labels: details.metadata.labels,
                annotations: details.metadata.annotations,
                deletion_requested_at: details.deletion_requested_at,
            },
            run: details.run,
            steps: details.steps,
            timers: details
                .timers
                .into_iter()
                .map(|timer| (timer.key, timer.fires_at))
                .collect(),
        }
    }
}

/// Part of a list of runs.
#[derive(Debug, Clone, Serialize)]
pub struct RunPage {
    /// The runs.
    pub items: Vec<RunSummary>,
    /// Where the next page starts, for [`ListFilter::after`]; `None` after the last one.
    pub next: Option<String>,
}

/// How many runs of one workflow version have one status.
#[derive(Debug, Clone, Serialize)]
pub struct RunTally {
    /// The workflow version.
    pub workflow: WorkflowId,
    /// `pending`, `running`, `completed`, `faulted` or `cancelled`.
    pub status: String,
    /// The number of runs.
    pub count: u64,
}

/// What the runs of one workflow version need from workers. A pool of workers is sized from it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunDemand {
    /// Runs a worker can claim now: not claimed yet, yielded by a worker that stopped, or whose worker's lease ran out.
    pub ready: u64,
    /// Runs a worker holds.
    pub held: u64,
    /// Runs that no worker holds because they wait for a timer or a signal (see
    /// [`EngineBuilder::park_idle_after`](crate::EngineBuilder::park_idle_after)). A message wakes one at once.
    pub parked: u64,
    /// When the first parked run with a timer is due. Runs parked for a signal have no time.
    pub next_wake: Option<DateTime<Utc>>,
}

/// The demand of `workflow` as the counts of its runs by status show it: a pending run is ready, a running one is held.
fn demand_from_counts(tallies: &[RunTally], workflow: &WorkflowId) -> RunDemand {
    let mut demand = RunDemand::default();
    for tally in tallies.iter().filter(|tally| tally.workflow == *workflow) {
        match tally.status.as_str() {
            "pending" => demand.ready = demand.ready.saturating_add(tally.count),
            "running" => demand.held = demand.held.saturating_add(tally.count),
            _ => {}
        }
    }
    demand
}

/// How many runs a page of the HTTP and MCP lists has when none is asked for, and at most.
pub(super) const RUN_PAGE: usize = 50;
pub(super) const RUN_PAGE_MAX: usize = 500;

/// What a control plane does with runs. Implemented by [`Engine`]; the HTTP API of [`router`](super::router) is
/// written against it.
#[async_trait]
pub trait Control: Send + Sync + 'static {
    /// Records a request to run a workflow. Idempotent on the id.
    async fn submit(&self, request: SubmitRequest) -> Result<Submitted, Error>;

    /// One run.
    async fn get(&self, id: &str) -> Result<RunDetails, Error>;

    /// The runs that match `filter`, a page at a time (see [`Engine::page`]).
    async fn list(&self, filter: &ListFilter) -> Result<RunPage, Error>;

    /// How many runs match `filter`, by workflow version and status.
    async fn count(&self, filter: &ListFilter) -> Result<Vec<RunTally>, Error>;

    /// What has happened in a run, oldest first. Signals and timers are not events; see [`get`](Self::get) for the
    /// timers a run waits on.
    async fn history(&self, id: &str) -> Result<Vec<RunEvent>, Error>;

    /// Delivers the signal `name` with `argument` to a run.
    async fn signal(&self, id: &str, name: &str, argument: Value) -> Result<(), Error>;

    /// Cancels a run.
    async fn cancel(&self, id: &str) -> Result<(), Error>;

    /// Deletes a run. One that is running is cancelled first and removed when it has ended.
    async fn delete(&self, id: &str) -> Result<Deletion, Error>;

    /// What happened to runs after revision `since`, at most `limit` (and 500) changes at a time. With `None`, no
    /// changes and the current revision: the place to watch from. To watch, read the revision, list the runs, then keep
    /// asking from the revision each answer returns.
    async fn changes(&self, since: Option<u64>, limit: usize) -> Result<Changes, Error>;

    /// The workflows live workers register, with their input and signal schemas.
    async fn workflows(&self) -> Result<Vec<WorkflowCatalogEntry>, Error>;

    /// The live workers.
    async fn workers(&self) -> Result<Vec<WorkerInfo>, Error>;

    /// The task attempts that run outside the workers (see `RemoteMode::Kubernetes`), oldest first. The default is
    /// none: a control plane over a store that keeps none has nothing to run.
    async fn task_attempts(&self) -> Result<Vec<TaskAttempt>, Error> {
        Ok(Vec::new())
    }

    /// Answers the attempt `id` with a failure, because whatever ran it is gone (its Pod failed, or no template can run
    /// it). A `retryable` failure is retried by the step's retry policy. Returns whether this was the first answer.
    async fn fail_task_attempt(
        &self,
        id: &str,
        message: &str,
        retryable: bool,
    ) -> Result<bool, Error> {
        let _ = (id, message, retryable);
        Ok(false)
    }

    /// What the runs of `workflow` need from workers now. The default reads the counts by status, with no parked runs
    /// (a pending run is ready, a running one is held); a store that can say more does.
    async fn demand(&self, workflow: &WorkflowId) -> Result<RunDemand, Error> {
        let tallies = self
            .count(&ListFilter::new().workflow(workflow.key()))
            .await?;
        Ok(demand_from_counts(&tallies, workflow))
    }
}

/// Checks `value` against `schema`, with the problems in the error.
fn validate(schema: &Value, value: &Value, what: &str) -> Result<(), Error> {
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(schema)
        .map_err(|e| Error::invalid(format!("the schema of {what} is not valid: {e}")))?;
    let problems: Vec<String> = validator
        .iter_errors(value)
        .map(|error| format!("{error} (at `{}`)", error.instance_path()))
        .collect();
    if problems.is_empty() {
        Ok(())
    } else {
        Err(Error::invalid(format!(
            "{what} is not valid: {}",
            problems.join("; ")
        )))
    }
}

#[async_trait]
impl Control for Engine {
    async fn submit(&self, request: SubmitRequest) -> Result<Submitted, Error> {
        // Checked against the schema a live worker registered. With no such worker (they may be restarting) the
        // request is accepted as it is, and waits for one.
        let catalog = self.workflow_catalog().await?;
        if let Some(entry) = catalog
            .iter()
            .find(|entry| entry.description.id == request.workflow)
        {
            validate(
                &entry.description.input_schema,
                &request.input,
                &format!("the input of {}", request.workflow),
            )?;
        }
        self.submit_with_metadata(
            &request.workflow,
            request.id.as_deref(),
            request.input,
            RunMetadata {
                labels: request.labels,
                annotations: request.annotations,
            },
        )
        .await
    }

    async fn get(&self, id: &str) -> Result<RunDetails, Error> {
        self.describe(id).await.map(RunDetails::from)
    }

    async fn list(&self, filter: &ListFilter) -> Result<RunPage, Error> {
        let page = self.page(filter).await?;
        Ok(RunPage {
            items: page.items.into_iter().map(RunSummary::from).collect(),
            next: page.next,
        })
    }

    async fn count(&self, filter: &ListFilter) -> Result<Vec<RunTally>, Error> {
        Ok(Engine::count(self, filter)
            .await?
            .into_iter()
            .map(|count| RunTally {
                status: count.status.name().to_string(),
                workflow: count.workflow,
                count: count.count,
            })
            .collect())
    }

    async fn history(&self, id: &str) -> Result<Vec<RunEvent>, Error> {
        // So that an unknown id is `NotFound`, not an empty history.
        self.status(id).await?;
        Ok(Engine::history(self, id)
            .await?
            .into_iter()
            .map(RunEvent::from)
            .collect())
    }

    async fn signal(&self, id: &str, name: &str, argument: Value) -> Result<(), Error> {
        let run = self.describe(id).await?;
        let catalog = self.workflow_catalog().await?;
        if let Some(entry) = catalog
            .iter()
            .find(|entry| entry.description.id == run.workflow)
        {
            let signal = entry
                .description
                .signals
                .iter()
                .find(|signal| signal.name == name)
                .ok_or_else(|| {
                    Error::invalid(format!("{} has no signal `{name}`", run.workflow))
                })?;
            validate(
                &signal.schema,
                &argument,
                &format!("the argument of signal `{name}`"),
            )?;
        }
        self.signal_instance(id, name, argument).await
    }

    async fn cancel(&self, id: &str) -> Result<(), Error> {
        self.cancel_instance(id).await
    }

    async fn delete(&self, id: &str) -> Result<Deletion, Error> {
        Engine::delete(self, id).await
    }

    async fn changes(&self, since: Option<u64>, limit: usize) -> Result<Changes, Error> {
        let current = self.revision().await?;
        let Some(since) = since else {
            return Ok(Changes {
                revision: current,
                changes: Vec::new(),
            });
        };
        if since > current {
            return Err(Error::invalid(format!(
                "revision {since} is ahead of the store, which is at {current}: list the runs again"
            )));
        }
        let mut page = Changes {
            revision: since,
            changes: Vec::new(),
        };
        for change in Engine::changes(self, since, limit.clamp(1, CHANGE_PAGE)).await? {
            page.revision = change.revision;
            let new = change.created > since;
            let (kind, run) = if change.deleted {
                if new {
                    // Appeared and went between two looks: the watcher never heard of it.
                    continue;
                }
                (ChangeKind::Deleted, None)
            } else {
                let run = match self.describe(&change.instance_id).await {
                    Ok(details) => RunDetails::from(details).summary,
                    // Purged since the feed was read: its removal has a later revision.
                    Err(Error::NotFound(_)) => continue,
                    Err(error) => return Err(error),
                };
                let kind = if new {
                    ChangeKind::Added
                } else {
                    ChangeKind::Modified
                };
                (kind, Some(run))
            };
            page.changes.push(RunChange {
                kind,
                id: change.instance_id,
                revision: change.revision,
                run,
            });
        }
        Ok(page)
    }

    async fn workflows(&self) -> Result<Vec<WorkflowCatalogEntry>, Error> {
        self.workflow_catalog().await
    }

    async fn demand(&self, workflow: &WorkflowId) -> Result<RunDemand, Error> {
        match self.claim_summary(workflow).await? {
            Some(summary) => Ok(RunDemand {
                ready: summary.ready,
                held: summary.held,
                parked: summary.parked,
                next_wake: summary.next_wake,
            }),
            None => {
                let tallies =
                    Control::count(self, &ListFilter::new().workflow(workflow.key())).await?;
                Ok(demand_from_counts(&tallies, workflow))
            }
        }
    }

    async fn workers(&self) -> Result<Vec<WorkerInfo>, Error> {
        Engine::workers(self).await
    }

    async fn task_attempts(&self) -> Result<Vec<TaskAttempt>, Error> {
        Engine::task_attempts(self).await
    }

    async fn fail_task_attempt(
        &self,
        id: &str,
        message: &str,
        retryable: bool,
    ) -> Result<bool, Error> {
        Engine::fail_task_attempt(self, id, message, retryable).await
    }
}
