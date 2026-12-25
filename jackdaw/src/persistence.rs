//! Where workflow state lives: the [`PersistenceProvider`] trait. The built-in stores are in
//! [`providers::persistence`](crate::providers::persistence); [`api::Store`](crate::api::Store) wraps them for
//! [`EngineBuilder::store`](crate::api::EngineBuilder::store).
use crate::workflow::WorkflowCheckpoint;
use crate::workflow::WorkflowEvent;
use async_trait::async_trait;
use snafu::prelude::*;

/// Why a store operation failed.
#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
#[non_exhaustive]
pub enum Error {
    /// The store refused the operation (or does not support it).
    #[snafu(display("Persistence error: {message}"))]
    Persistence {
        /// What went wrong.
        message: String,
    },

    /// The database behind the store failed.
    #[snafu(display("Database error: {message}"))]
    Database {
        /// What went wrong.
        message: String,
    },

    /// A record could not be (de)serialized.
    #[snafu(display("Serialization error: {source}"))]
    Serialization {
        /// The underlying error.
        source: serde_json::Error,
    },

    /// No events exist for the instance.
    #[snafu(display("Event not found: {instance_id}"))]
    EventNotFound {
        /// The instance.
        instance_id: String,
    },

    /// No checkpoint exists for the instance.
    #[snafu(display("Checkpoint not found: {instance_id}"))]
    CheckpointNotFound {
        /// The instance.
        instance_id: String,
    },
}

/// The result of a store operation.
pub type Result<T> = std::result::Result<T, Error>;

/// Which engine owns an instance, and until when (see [`PersistenceProvider::acquire_lease`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Lease {
    /// The owning engine's id.
    pub owner: String,
    /// When the lease runs out unless it is renewed.
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// One attempt of a task that runs outside the worker (see `RemoteMode::Kubernetes`): the worker writes it, a runner
/// (a Pod) reads the input, runs the task and writes `reply`, and the worker reads that.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TaskAttempt {
    /// Names the attempt, and the resource that runs it. Unique for an instance, step and attempt.
    pub id: String,
    /// The task, by its registered name.
    pub task: String,
    /// The workflow that called it, as `namespace/name`.
    pub workflow: String,
    /// The version of that workflow.
    pub version: String,
    /// The instance (the run).
    pub instance_id: String,
    /// The attempt number, from 1.
    pub attempt: u32,
    /// The same on every attempt and replay of the step, for a task that must refuse a duplicate.
    pub idempotency_key: String,
    /// What the task is called with.
    pub input: serde_json::Value,
    /// What the runner answered: `None` until it did.
    pub reply: Option<serde_json::Value>,
    /// When the worker recorded the attempt.
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// The instances on offer for one workflow, by what they need (see [`PersistenceProvider::claim_summary`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClaimSummary {
    /// The workflow's key.
    pub workflow: String,
    /// Instances nobody holds that an engine can claim now: not yet claimed, yielded, or whose lease ran out.
    pub ready: u64,
    /// Instances an engine holds a lease on.
    pub held: u64,
    /// Instances parked until a timer or a message (see [`PersistenceProvider::park`]).
    pub parked: u64,
    /// When the first parked instance with a timer is due, if any. Instances parked for a message alone have none.
    pub next_wake: Option<chrono::DateTime<chrono::Utc>>,
}

/// The wake time of an instance parked until a message arrives: a lease that, for any practical purpose, never runs out.
pub const PARKED_FOREVER_MILLIS: i64 = 253_402_300_799_000;

impl ClaimSummary {
    /// The summary of one workflow from the counts a store's grouped query gives, and the earliest wake time in
    /// milliseconds since the epoch.
    #[must_use]
    pub fn from_counts(
        workflow: String,
        ready: i64,
        held: i64,
        parked: i64,
        next_wake_millis: Option<i64>,
    ) -> Self {
        let count = |n: i64| u64::try_from(n).unwrap_or(0);
        Self {
            workflow,
            ready: count(ready),
            held: count(held),
            parked: count(parked),
            next_wake: next_wake_millis.and_then(chrono::DateTime::from_timestamp_millis),
        }
    }
}

/// [`PARKED_FOREVER_MILLIS`] as a time.
#[must_use]
pub fn parked_forever() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_millis(PARKED_FOREVER_MILLIS)
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC)
}

fn leases_unsupported() -> Error {
    Error::Persistence {
        message: "this store does not support leases".to_string(),
    }
}

/// What a store's run index keeps about a run, so that runs can be listed a page at a time (see
/// [`PersistenceProvider::query_runs`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedRun {
    /// The workflow's namespace.
    pub namespace: String,
    /// The workflow's name.
    pub name: String,
    /// The workflow's version.
    pub version: String,
    /// `pending`, `running`, `completed`, `faulted` or `cancelled`.
    pub status: String,
    /// When the run was requested. A store keeps the first value it is given.
    pub started_at: chrono::DateTime<chrono::Utc>,
}

/// The order of a list of runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RunOrder {
    /// By start time, then id.
    #[default]
    OldestFirst,
    /// The reverse of [`OldestFirst`](Self::OldestFirst).
    NewestFirst,
    /// By id.
    Id,
}

/// A run's place in a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunKey {
    /// The run's id.
    pub instance_id: String,
    /// When the run was requested, to the microsecond.
    pub started_at: chrono::DateTime<chrono::Utc>,
}

/// Which runs of the run index to return. Every condition that is set must hold.
#[derive(Debug, Clone, Default)]
pub struct RunQuery {
    /// The status, as in [`IndexedRun::status`].
    pub status: Option<String>,
    /// `namespace/name` (every version) or `namespace/name/version`.
    pub workflow: Option<String>,
    /// A part of the id, in any case.
    pub search: Option<String>,
    /// The start of the id.
    pub id_prefix: Option<String>,
    /// Started after this time.
    pub started_after: Option<chrono::DateTime<chrono::Utc>>,
    /// Started before this time.
    pub started_before: Option<chrono::DateTime<chrono::Utc>>,
    /// The order of the result.
    pub order: RunOrder,
    /// Only runs that come after this place in [`order`](Self::order).
    pub after: Option<RunKey>,
    /// At most this many.
    pub limit: Option<usize>,
}

impl RunQuery {
    /// Whether the conditions hold for a run. [`after`](Self::after) is one of them.
    #[must_use]
    pub fn matches(&self, instance_id: &str, run: &IndexedRun) -> bool {
        let name = format!("{}/{}", run.namespace, run.name);
        self.status
            .as_ref()
            .is_none_or(|status| *status == run.status)
            && self.workflow.as_ref().is_none_or(|wanted| {
                *wanted == name || *wanted == format!("{name}/{}", run.version)
            })
            && self
                .search
                .as_ref()
                .is_none_or(|part| instance_id.to_lowercase().contains(&part.to_lowercase()))
            && self
                .id_prefix
                .as_ref()
                .is_none_or(|prefix| instance_id.starts_with(prefix.as_str()))
            && self
                .started_after
                .is_none_or(|after| run.started_at > after)
            && self
                .started_before
                .is_none_or(|before| run.started_at < before)
            && self.after.as_ref().is_none_or(|after| {
                let key = RunKey {
                    instance_id: instance_id.to_string(),
                    started_at: run.started_at,
                };
                self.compare(&key, after).is_gt()
            })
    }

    /// How two runs compare in [`order`](Self::order).
    #[must_use]
    pub fn compare(&self, a: &RunKey, b: &RunKey) -> std::cmp::Ordering {
        let time = |key: &RunKey| key.started_at.timestamp_micros();
        let oldest = || {
            time(a)
                .cmp(&time(b))
                .then_with(|| a.instance_id.cmp(&b.instance_id))
        };
        match self.order {
            RunOrder::OldestFirst => oldest(),
            RunOrder::NewestFirst => oldest().reverse(),
            RunOrder::Id => a.instance_id.cmp(&b.instance_id),
        }
    }
}

/// How many runs of one workflow version have one status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedCount {
    /// The workflow's namespace.
    pub namespace: String,
    /// The workflow's name.
    pub name: String,
    /// The workflow's version.
    pub version: String,
    /// The status.
    pub status: String,
    /// The number of runs.
    pub count: u64,
}

/// The latest change to one instance in a store's change feed (see [`PersistenceProvider::list_changes`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Change {
    /// The instance that changed.
    pub instance_id: String,
    /// The revision of its latest change.
    pub revision: u64,
    /// The revision at which the instance first appeared (again, if it was deleted and recreated).
    pub created: u64,
    /// Whether the latest change removed it.
    pub deleted: bool,
}

/// One entry of an instance's append-only journal log: its position and its JSON body.
pub type JournalRecord = (u64, serde_json::Value);

/// The checkpoint id under which the default journal-log methods keep an instance's log.
fn journal_key(instance_id: &str) -> String {
    format!("{instance_id}#journal")
}

/// Where workflow state lives: events (history), checkpoints (the latest state of an instance) and, for Rust
/// workflows, an append-only journal log per instance.
///
/// Only the first four methods are required. The journal-log methods have default implementations on top of
/// checkpoints, which are correct but rewrite the whole log on every append; a store that can append and range-scan
/// should override them (all built-in stores do), and override [`list_instances`](Self::list_instances) and
/// [`delete_instance`](Self::delete_instance) to support listing and purging.
#[async_trait]
pub trait PersistenceProvider: Send + Sync + std::fmt::Debug {
    /// Appends an event to the instance's history.
    async fn save_event(&self, event: WorkflowEvent) -> Result<()>;
    /// The instance's history, oldest first.
    async fn get_events(&self, instance_id: &str) -> Result<Vec<WorkflowEvent>>;
    /// Stores the instance's latest checkpoint, replacing the previous one.
    async fn save_checkpoint(&self, checkpoint: WorkflowCheckpoint) -> Result<()>;
    /// The instance's latest checkpoint, if any.
    async fn get_checkpoint(&self, instance_id: &str) -> Result<Option<WorkflowCheckpoint>>;

    /// Appends `records` to the instance's journal log, in one write. Positions only grow.
    async fn append_journal(&self, instance_id: &str, records: Vec<JournalRecord>) -> Result<()> {
        let mut all = self.load_journal(instance_id).await?;
        all.extend(records);
        self.save_checkpoint(WorkflowCheckpoint {
            instance_id: journal_key(instance_id),
            current_task: String::new(),
            data: serde_json::to_value(&all).context(SerializationSnafu)?,
            timestamp: chrono::Utc::now(),
        })
        .await
    }

    /// The instance's journal log in position order.
    async fn load_journal(&self, instance_id: &str) -> Result<Vec<JournalRecord>> {
        match self.get_checkpoint(&journal_key(instance_id)).await? {
            Some(checkpoint) => serde_json::from_value(checkpoint.data).context(SerializationSnafu),
            None => Ok(Vec::new()),
        }
    }

    /// Removes the instance's journal records before position `before` (all of them for `u64::MAX`).
    async fn prune_journal(&self, instance_id: &str, before: u64) -> Result<()> {
        let kept: Vec<JournalRecord> = self
            .load_journal(instance_id)
            .await?
            .into_iter()
            .filter(|(position, _)| *position >= before)
            .collect();
        self.save_checkpoint(WorkflowCheckpoint {
            instance_id: journal_key(instance_id),
            current_task: String::new(),
            data: serde_json::to_value(&kept).context(SerializationSnafu)?,
            timestamp: chrono::Utc::now(),
        })
        .await
    }

    /// Saves `checkpoint` only if there is none for its instance yet, and says whether it did. Built-in stores do this
    /// atomically, which is what keeps two engines from starting the same instance; the default reads then writes, so
    /// a store shared by several engines (or one that wraps another) should override it.
    async fn create_checkpoint(&self, checkpoint: WorkflowCheckpoint) -> Result<bool> {
        if self
            .get_checkpoint(&checkpoint.instance_id)
            .await?
            .is_some()
        {
            return Ok(false);
        }
        self.save_checkpoint(checkpoint).await?;
        Ok(true)
    }

    /// The ids of every instance with a checkpoint, or `None` if this store cannot list them (the engine then keeps an
    /// index of its own).
    async fn list_instances(&self) -> Result<Option<Vec<String>>> {
        Ok(None)
    }

    /// Removes an instance's checkpoint, events and journal log.
    async fn delete_instance(&self, instance_id: &str) -> Result<()> {
        Err(Error::Persistence {
            message: format!(
                "this store cannot delete instances (asked to delete `{instance_id}`)"
            ),
        })
    }

    /// Whether this store keeps leases. With leases, several engines (in one process or many) can share the store:
    /// each instance is run by the engine that holds its lease. A store without them can have one engine at a time.
    fn supports_leases(&self) -> bool {
        false
    }

    /// Takes the lease on `instance_id` for `owner` until `until`, or renews it, unless another owner holds a lease
    /// that has not expired at `now`. Returns the lease as it stands afterwards: its owner is `owner` if the call took
    /// it. Must be atomic.
    async fn acquire_lease(
        &self,
        instance_id: &str,
        owner: &str,
        now: chrono::DateTime<chrono::Utc>,
        until: chrono::DateTime<chrono::Utc>,
    ) -> Result<Lease> {
        let _ = (instance_id, owner, now, until);
        Err(leases_unsupported())
    }

    /// Gives up `owner`'s lease on `instance_id`. Does nothing if another owner holds it.
    async fn release_lease(&self, instance_id: &str, owner: &str) -> Result<()> {
        let _ = (instance_id, owner);
        Ok(())
    }

    /// Records that `instance_id` is a root instance of `workflow` (the workflow's key), so that
    /// [`list_claimable`](Self::list_claimable) can find it. If the instance has no lease row yet, creates one that is
    /// unowned and already expired; an existing row keeps its owner and expiry. Idempotent.
    async fn offer(&self, instance_id: &str, workflow: &str) -> Result<()> {
        let _ = (instance_id, workflow);
        Ok(())
    }

    /// Whether the task attempt methods work ([`enqueue_task_attempt`](Self::enqueue_task_attempt) and the rest).
    /// Running tasks in Kubernetes needs a store that says so.
    fn supports_task_attempts(&self) -> bool {
        false
    }

    /// Records an attempt for a runner to pick up. Idempotent: an attempt that exists (by `id`) is left as it is.
    async fn enqueue_task_attempt(&self, attempt: &TaskAttempt) -> Result<()> {
        let _ = attempt;
        Err(Error::Persistence {
            message: "this store does not keep task attempts".to_string(),
        })
    }

    /// The attempt `id`, if it exists.
    async fn get_task_attempt(&self, id: &str) -> Result<Option<TaskAttempt>> {
        let _ = id;
        Ok(None)
    }

    /// Records what the runner answered. **The first answer for an attempt wins**: returns whether this one did.
    /// Does nothing, and returns `false`, for an attempt that does not exist (it was removed).
    async fn finish_task_attempt(&self, id: &str, reply: &serde_json::Value) -> Result<bool> {
        let _ = (id, reply);
        Ok(false)
    }

    /// Every attempt that exists, oldest first.
    async fn list_task_attempts(&self) -> Result<Vec<TaskAttempt>> {
        Ok(Vec::new())
    }

    /// Forgets the attempt `id`. Idempotent. Whoever waits for it stops, and whatever runs it is no longer wanted.
    async fn remove_task_attempt(&self, id: &str) -> Result<()> {
        let _ = id;
        Ok(())
    }

    /// Whether [`park`](Self::park) and [`claim_summary`](Self::claim_summary) work. An engine only parks instances on a
    /// store that says so.
    fn supports_parking(&self) -> bool {
        false
    }

    /// Gives up `owner`'s lease on `instance_id` and keeps the instance on offer, **not claimable until `wake_at`**
    /// (`None`: until a message for it arrives, see [`post_message`](Self::post_message)). Used for an instance that
    /// waits for a timer or a signal, so that no engine has to hold it meanwhile. Does nothing if another owner holds
    /// the lease.
    ///
    /// A store that supports this keeps a parked instance as a lease with no owner that runs out at `wake_at`; use
    /// [`PARKED_FOREVER_MILLIS`] for `None`.
    async fn park(
        &self,
        instance_id: &str,
        owner: &str,
        wake_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<()> {
        let _ = wake_at;
        self.yield_lease(instance_id, owner).await
    }

    /// What the offered instances of `workflows` (workflow keys) need at `now`, one entry for each workflow that has
    /// any. `Ok(None)` when this store cannot answer.
    async fn claim_summary(
        &self,
        workflows: &[String],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<Vec<ClaimSummary>>> {
        let _ = (workflows, now);
        Ok(None)
    }

    /// Gives up `owner`'s lease on `instance_id` but keeps the instance on offer: it is claimable at once. Used when
    /// an engine stops (or declines an instance) while the instance has not ended. Does nothing if another owner
    /// holds it. By default this is [`release_lease`](Self::release_lease).
    async fn yield_lease(&self, instance_id: &str, owner: &str) -> Result<()> {
        self.release_lease(instance_id, owner).await
    }

    /// The ids of up to `limit` offered instances of one of `workflows` (workflow keys) whose lease is free or has
    /// expired at `now`. `Ok(None)` when this store cannot answer; the engine then scans every instance instead.
    async fn list_claimable(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        workflows: &[String],
        limit: usize,
    ) -> Result<Option<Vec<String>>> {
        let _ = (now, workflows, limit);
        Ok(None)
    }

    /// Gives `instance_id` the next revision of the change feed, and puts `run` in the run index. The engine calls it
    /// after a run appears or its status changes, not for every step. [`delete_instance`](Self::delete_instance) records
    /// the removal of an instance that is in the feed, atomically with the deletion.
    ///
    /// Revisions are one sequence for the whole store and **become visible in order**: once a reader has seen revision
    /// `n`, no change with a revision below `n` may appear later. A database sequence does not give that (a lower number
    /// can commit after a higher one); a counter row updated in the same transaction does.
    async fn record_change(&self, instance_id: &str, run: &IndexedRun) -> Result<()> {
        let _ = (instance_id, run);
        Ok(())
    }

    /// The runs of the index that match `query`, in its order. `Ok(None)` when this store keeps no index: the engine
    /// then reads every run to answer.
    async fn query_runs(&self, query: &RunQuery) -> Result<Option<Vec<RunKey>>> {
        let _ = query;
        Ok(None)
    }

    /// How many of the runs that match `query` there are, by workflow version and status. `order`, `after` and
    /// `limit` do not apply. `Ok(None)` when this store keeps no index.
    async fn count_runs(&self, query: &RunQuery) -> Result<Option<Vec<IndexedCount>>> {
        let _ = query;
        Ok(None)
    }

    /// Up to `limit` instances whose latest change is after revision `since`, in revision order. An instance appears
    /// once, with its latest change, however often it changed. `Ok(None)` when this store keeps no change feed.
    async fn list_changes(&self, since: u64, limit: usize) -> Result<Option<Vec<Change>>> {
        let _ = (since, limit);
        Ok(None)
    }

    /// The newest revision of the change feed (0 before the first change). `Ok(None)` when this store keeps none.
    async fn current_revision(&self) -> Result<Option<u64>> {
        Ok(None)
    }

    /// Leaves a message (a signal, an update) for an instance that another engine runs. A store that supports
    /// [parking](Self::park) also makes a parked instance claimable at once.
    async fn post_message(&self, instance_id: &str, message: serde_json::Value) -> Result<()> {
        let _ = (instance_id, message);
        Err(leases_unsupported())
    }

    /// Removes and returns, oldest first, the messages for instances whose lease `owner` holds.
    async fn take_messages(&self, owner: &str) -> Result<Vec<(String, serde_json::Value)>> {
        let _ = owner;
        Ok(Vec::new())
    }

    /// Whether this store already reports its calls to `tracing` and `metrics` (the engine wraps a store that does not,
    /// once). Not for stores to override.
    #[doc(hidden)]
    fn traced(&self) -> bool {
        false
    }

    /// The store's type name, for metrics labels. Stores that wrap another report the one they wrap. Not for stores to
    /// override.
    #[doc(hidden)]
    fn backend_name(&self) -> &'static str {
        let full = std::any::type_name::<Self>();
        let base = full.split('<').next().unwrap_or(full);
        base.rsplit("::").next().unwrap_or(base)
    }
}
