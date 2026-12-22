//! `Engine`, its builder, and the handle to a running workflow.
//!
//! ```
//! use jackdaw::prelude::*;
//!
//! #[task]
//! async fn shout(text: String) -> Result<String, TaskError> {
//!     Ok(text.to_uppercase())
//! }
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), Error> {
//! let engine = Engine::builder().task(Shout).build()?;
//! let out = engine.run_task(Shout, "hi".to_string(), TaskOptions::new()).await?;
//! assert_eq!(out, "HI");
//! # Ok(())
//! # }
//! ```
#[cfg(feature = "yaml")]
use super::catalog::CatalogDef;
use super::clock::{Clock, SharedClock, SystemClock};
use super::codec::PayloadCodec;
use super::deletion::{Deletion, RunMetadata};
use super::error::{Divergence, Error};
use super::event::{Event, EventStream};
#[cfg(feature = "yaml")]
use super::runtime::CatalogSet;
use super::runtime::{
    InstanceCore, Journal, JournalStatus, Launched, Registry, Shared, StepExec, YamlRuntime,
    replay_instance,
};
use super::store::Store;
#[cfg(feature = "yaml")]
use super::task::NativeTask;
use super::task::{BoxFuture, RegisterTask, TaskContext, TaskDef, TaskOptions, TaskSet};
use super::workflow::{
    QueryRef, RunTarget, Runnable, SignalRef, UpdateRef, WorkflowDef, WorkflowId,
};
use crate::cache::CacheProvider;
#[cfg(feature = "yaml")]
use crate::durableengine::DurableEngine;
#[cfg(feature = "yaml")]
use crate::executor::Executor;
use crate::persistence::Change;
use crate::persistence::{PersistenceProvider, RunKey, RunOrder, RunQuery};
use crate::providers::cache::mem::InMemoryCache;
use crate::providers::persistence::InMemoryPersistence;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
#[cfg(feature = "yaml")]
use std::collections::HashMap;
use std::fmt;
use std::future::IntoFuture;
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;
use tracing::Instrument;

fn no_change_feed() -> Error {
    Error::invalid("this store keeps no change feed, so runs cannot be watched")
}

/// How often `serve` reads every stored instance, whatever the store can query.
const FULL_SCAN_EVERY: std::time::Duration = std::time::Duration::from_secs(300);
/// The most instances `serve` claims from one query.
const CLAIM_BATCH: usize = 100;

/// Where an instance is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// Requested with [`Engine::submit`] and not started: no engine has claimed it yet.
    Pending,
    /// Still executing, or waiting on a timer, signal or event.
    Running,
    /// Finished with a result.
    Completed,
    /// Ended with an error.
    Faulted,
    /// Stopped by [`ExecutionHandle::cancel`].
    Cancelled,
}

impl Status {
    /// `pending`, `running`, `completed`, `faulted` or `cancelled`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Faulted => "faulted",
            Self::Cancelled => "cancelled",
        }
    }

    fn named(name: &str) -> Option<Self> {
        [
            Self::Pending,
            Self::Running,
            Self::Completed,
            Self::Faulted,
            Self::Cancelled,
        ]
        .into_iter()
        .find(|status| status.name() == name)
    }
}

impl From<JournalStatus> for Status {
    fn from(status: JournalStatus) -> Self {
        match status {
            JournalStatus::Pending => Self::Pending,
            JournalStatus::Running => Self::Running,
            JournalStatus::Completed => Self::Completed,
            JournalStatus::Faulted => Self::Faulted,
            JournalStatus::Cancelled => Self::Cancelled,
        }
    }
}

/// Makes `EngineBuilder::tasks` accept either a value or an `Arc` of it.
pub trait IntoTaskSet {
    /// The task set type.
    type Set: TaskSet;

    /// The shared set.
    fn into_task_set(self) -> Arc<Self::Set>;
}

impl<T: TaskSet> IntoTaskSet for Arc<T> {
    type Set = T;

    fn into_task_set(self) -> Arc<T> {
        self
    }
}

impl<T: TaskSet> IntoTaskSet for T {
    type Set = T;

    fn into_task_set(self) -> Arc<T> {
        Arc::new(self)
    }
}

/// Lets YAML workflows `call:` a native task by name.
#[cfg(feature = "yaml")]
struct NativeExecutor {
    task: NativeTask,
    limits: Arc<super::limits::Limits>,
}

#[cfg(feature = "yaml")]
#[async_trait::async_trait]
impl Executor for NativeExecutor {
    async fn exec(
        &self,
        task_name: &str,
        params: &Value,
        ctx: &crate::context::Context,
        _streamer: Option<crate::task_output::TaskOutputStreamer>,
    ) -> crate::executor::Result<Value> {
        let instance_id = ctx.metadata.instance_id.clone();
        let key = format!("{instance_id}/{task_name}");
        let context = TaskContext::new(&instance_id, self.task.name, 1, key);
        let permit = self.limits.acquire(&self.task).await;
        self.task
            .invoke(context, params.clone(), permit)
            .await
            .map_err(|error| crate::executor::Error::Task {
                message: error.as_fault().to_string(),
            })
    }

    fn cacheable(&self) -> bool {
        self.task.cached
    }
}

/// Lets YAML workflows `call:` a custom call type.
#[cfg(feature = "yaml")]
struct CustomExecutor {
    name: String,
    executor: Arc<dyn super::executor::Executor>,
}

#[cfg(feature = "yaml")]
#[async_trait::async_trait]
impl Executor for CustomExecutor {
    async fn exec(
        &self,
        task_name: &str,
        params: &Value,
        ctx: &crate::context::Context,
        _streamer: Option<crate::task_output::TaskOutputStreamer>,
    ) -> crate::executor::Result<Value> {
        let call = super::executor::Call {
            call_type: self.name.clone(),
            task_name: task_name.to_string(),
            arguments: params.clone(),
            instance_id: ctx.metadata.instance_id.clone(),
        };
        self.executor
            .exec(call)
            .await
            .map_err(|error| crate::executor::Error::Task {
                message: error.as_fault().to_string(),
            })
    }

    fn cacheable(&self) -> bool {
        self.executor.cacheable()
    }
}

/// Builds an [`Engine`]. Without [`store`](Self::store) everything lives in memory and is lost when the process ends.
///
/// `build` checks the registrations: every task and child workflow a `#[run]` body refers to must be registered, and
/// catalog entries must exist.
///
/// ```no_run
/// use jackdaw::prelude::*;
///
/// # fn main() -> Result<(), Error> {
/// let engine = Engine::builder()
///     .store(Redb::open("jackdaw.redb")?)
///     .build()?;
/// # let _ = engine;
/// # Ok(())
/// # }
/// ```
pub struct EngineBuilder {
    persistence: Option<Arc<dyn PersistenceProvider>>,
    cache: Option<Arc<dyn CacheProvider>>,
    registry: Registry,
    #[cfg(feature = "yaml")]
    catalogs: CatalogSet,
    // Sizes the YAML interpreter's event buffer.
    #[cfg_attr(not(feature = "yaml"), allow(dead_code))]
    event_buffer: usize,
    self_replay: bool,
    clock: Option<SharedClock>,
    codec: Option<Arc<dyn PayloadCodec>>,
    retention: Option<std::time::Duration>,
    schedules: Vec<super::schedule::Schedule>,
    lease: Option<std::time::Duration>,
    engine_id: Option<String>,
    #[cfg(feature = "yaml")]
    yaml_workflows: Vec<crate::dsl::workflow::WorkflowDefinition>,
    poll: std::time::Duration,
    park_after: Option<std::time::Duration>,
    remote: Option<super::remote::RemoteMode>,
    #[cfg(any(feature = "http-listener", feature = "grpc-listener"))]
    listeners: Vec<super::listener::Listener>,
    limits: Vec<(String, usize)>,
    blocking_limit: Option<usize>,
    trace_payloads: Option<usize>,
}

impl Default for EngineBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineBuilder {
    /// An empty builder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            persistence: None,
            cache: None,
            registry: Registry::default(),
            #[cfg(feature = "yaml")]
            catalogs: CatalogSet::default(),
            event_buffer: 1000,
            self_replay: false,
            clock: None,
            codec: None,
            retention: None,
            schedules: Vec::new(),
            lease: None,
            engine_id: None,
            #[cfg(feature = "yaml")]
            yaml_workflows: Vec::new(),
            poll: std::time::Duration::from_secs(1),
            park_after: None,
            remote: None,
            #[cfg(any(feature = "http-listener", feature = "grpc-listener"))]
            listeners: Vec::new(),
            limits: Vec::new(),
            blocking_limit: None,
            trace_payloads: None,
        }
    }

    /// Persists workflow state and caches results in one durable store: [`Redb`](super::Redb),
    /// [`Sqlite`](super::Sqlite), [`Postgres`](super::Postgres), or your own [`Store`].
    // The stores are behind features; docs.rs builds with all of them.
    #[cfg_attr(
        not(all(feature = "redb", feature = "sqlite", feature = "postgres")),
        allow(rustdoc::broken_intra_doc_links)
    )]
    #[must_use]
    pub fn store(mut self, store: impl Store) -> Self {
        self.persistence = Some(store.persistence());
        self.cache = Some(store.cache());
        self
    }

    /// Uses a custom persistence provider for workflow state.
    #[must_use]
    pub fn persistence(mut self, persistence: Arc<dyn PersistenceProvider>) -> Self {
        self.persistence = Some(persistence);
        self
    }

    /// Uses a custom cache provider for cached task results.
    #[must_use]
    pub fn cache(mut self, cache: Arc<dyn CacheProvider>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Registers a YAML workflow that other YAML workflows run by name (`run: workflow: { namespace, name, version }`).
    /// Workflows you execute directly need no registration.
    #[must_use]
    #[cfg(feature = "yaml")]
    #[cfg_attr(docsrs, doc(cfg(feature = "yaml")))]
    pub fn yaml_workflow<I, O>(mut self, workflow: &super::workflow::Workflow<I, O>) -> Self {
        self.yaml_workflows.push(workflow.definition().clone());
        self
    }

    /// Shares the store with other engines (other processes, usually): each instance is run by the engine that holds
    /// its lease, which lasts `ttl` and is renewed while the engine runs the instance. An engine that stops (or stalls
    /// longer than `ttl`) loses its leases, and another engine's [`Engine::recover`] takes the instances over;
    /// the stalled engine's writes are then rejected. Signals sent through an engine that does not run the instance
    /// reach it through the store.
    ///
    /// YAML instances are leased too, but the YAML interpreter writes to the store directly: an engine that lost a
    /// YAML instance's lease stops it at its next renewal (see [`poll_interval`](Self::poll_interval)) rather than
    /// having its writes rejected.
    ///
    /// The store must support leases (all built-in stores do). Without this setting an engine assumes it is the only
    /// one on its store.
    ///
    /// The build fails with `Error::Invalid` if `ttl` is zero or not longer than the [`poll_interval`](Self::poll_interval):
    /// a lease has to outlast the wait between renewals.
    #[must_use]
    pub fn lease(mut self, ttl: std::time::Duration) -> Self {
        self.lease = Some(ttl);
        self
    }

    /// This engine's id among the engines sharing a store (a random one by default). Leases are held under it.
    #[must_use]
    pub fn engine_id(mut self, id: impl Into<String>) -> Self {
        self.engine_id = Some(id.into());
        self
    }

    /// How often an engine with [`lease`](Self::lease) on looks for signals sent through other engines and renews
    /// its leases (default 1 second).
    #[must_use]
    pub fn poll_interval(mut self, interval: std::time::Duration) -> Self {
        self.poll = interval;
        self
    }

    /// Lets a worker ([`Engine::serve`]) **park** the instances it claimed once they have been idle for `idle`: an
    /// instance that has no step running, and waits only for a durable timer or a signal, gives up its lease and leaves
    /// this engine's memory. Nothing holds it until a timer comes due or a message for it arrives; then the next worker
    /// that looks claims it and resumes it from its journal, as after a crash. A worker with no instance to hold can
    /// then be stopped, which is what lets a pool of workers scale to zero while runs sleep.
    ///
    /// An instance is not parked while a task or a child workflow is running, or when its timer is due within `idle`.
    /// Only instances that `serve` claimed are parked, not those you start with `execute`, whose handle would end.
    /// The default is not to park.
    ///
    /// Needs [`lease`](Self::lease) and a store that supports parking (the in-memory, SQLite and PostgreSQL ones do);
    /// the build fails with `Error::Invalid` otherwise, or when `idle` is zero.
    #[must_use]
    pub fn park_idle_after(mut self, idle: std::time::Duration) -> Self {
        self.park_after = Some(idle);
        self
    }

    /// Where the branches of a fan-out (`ctx.for_each`) and the steps marked `.remote()` run.
    ///
    /// Without this, the mode named by `JACKDAW_REMOTE` is used, and without that, an engine that serves runs
    /// (`Engine::serve`) runs them in a child process and any other engine in its own process. The program must
    /// call `serve` or [`Engine::run_task_if_requested`], which is what the child does.
    #[must_use]
    pub fn remote_mode(mut self, mode: super::remote::RemoteMode) -> Self {
        self.remote = Some(mode);
        self
    }

    /// Registers a call type of your own: YAML workflows `call: <name>` it like a built-in protocol.
    ///
    /// The build fails with `Error::Invalid` if `name` is registered twice or is a built-in call type.
    #[must_use]
    pub fn executor(
        mut self,
        name: impl Into<String>,
        executor: impl super::executor::Executor,
    ) -> Self {
        self.registry.add_executor(name.into(), Arc::new(executor));
        self
    }

    /// A test fake that takes the place of the task with the same name.
    pub(crate) fn fake_task(mut self, task: super::task::NativeTask) -> Self {
        self.registry.fakes.push(task);
        self
    }

    /// Registers a task defined with `#[task]` on a free function.
    #[must_use]
    pub fn task(mut self, task: impl RegisterTask) -> Self {
        self.registry.add_task(task.native());
        self
    }

    /// Registers the `#[task]` methods of a `#[tasks]` impl, bound to the state in `set`.
    #[must_use]
    pub fn tasks(mut self, set: impl IntoTaskSet) -> Self {
        for task in set.into_task_set().native_tasks() {
            self.registry.add_task(task);
        }
        self
    }

    /// Defines a named limit: at most `permits` calls of the tasks that name it run at once, across every instance
    /// this engine runs.
    ///
    /// A task names a limit with `#[task(limit = "name")]`, async or blocking, and any number of tasks can share one.
    /// A call that finds no permit free waits for one without holding a thread, in the order the calls arrived. Use it
    /// to keep CPU-heavy work to the machine's cores, or calls to a rate-limited service or a small connection pool
    /// to what they allow. Defining a name again replaces it.
    ///
    /// The wait is part of the step, so a step timeout counts it; a heartbeat timeout starts once the call has its
    /// permit. Limits belong to one engine: engines sharing a store each have their own.
    ///
    /// ```
    /// use jackdaw::prelude::*;
    ///
    /// #[task(blocking, limit = "cpu")]
    /// fn resize(width: u32) -> Result<u32, TaskError> {
    ///     Ok(width / 2)
    /// }
    ///
    /// # fn main() -> Result<(), Error> {
    /// let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    /// let engine = Engine::builder().task(Resize).limit("cpu", cores).build()?;
    /// # let _ = engine;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn limit(mut self, name: impl Into<String>, permits: usize) -> Self {
        self.limits.push((name.into(), permits));
        self
    }

    /// Limits the calls of `#[task(blocking)]` tasks that name no limit of their own: at most `permits` run at once.
    /// Without it they are not limited by the engine, only by tokio's blocking pool.
    #[must_use]
    pub fn blocking_limit(mut self, permits: usize) -> Self {
        self.blocking_limit = Some(permits);
        self
    }

    /// Registers a workflow (and, automatically, the child workflows it runs).
    #[must_use]
    pub fn workflow<W: WorkflowDef>(mut self) -> Self {
        self.registry.add_workflow::<W>(true);
        self
    }

    /// Declares a catalog bound with `#[catalog]`.
    #[must_use]
    #[cfg(feature = "yaml")]
    #[cfg_attr(docsrs, doc(cfg(feature = "yaml")))]
    pub fn catalog<C: CatalogDef>(mut self) -> Self {
        self.catalogs.add::<C>();
        self
    }

    /// Accepted for compatibility: events are kept per instance and never block a run.
    #[must_use]
    pub fn event_buffer_size(mut self, size: usize) -> Self {
        self.event_buffer = size.max(1);
        self
    }

    pub(crate) fn self_replay(mut self, enabled: bool) -> Self {
        self.self_replay = enabled;
        self
    }

    /// Serves a [`Listener`](super::Listener): HTTP routes or a gRPC service whose requests start workflows. The
    /// listener binds its port in [`build`](Self::build), which then has to run inside a tokio runtime.
    #[must_use]
    #[cfg(any(feature = "http-listener", feature = "grpc-listener"))]
    #[cfg_attr(
        docsrs,
        doc(cfg(any(feature = "http-listener", feature = "grpc-listener")))
    )]
    pub fn listener(mut self, listener: super::listener::Listener) -> Self {
        self.listeners.push(listener);
        self
    }

    /// Starts a workflow on a schedule while the engine runs (see [`Schedule`](super::Schedule)). Schedules start when
    /// the engine is built inside a tokio runtime.
    #[must_use]
    pub fn schedule(mut self, schedule: super::schedule::Schedule) -> Self {
        self.schedules.push(schedule);
        self
    }

    /// Puts step inputs and outputs on their tracing spans, as JSON cut to at most `max_bytes` (`step.input` and
    /// `step.output`). Off by default: payloads can hold personal or secret data, and whatever subscriber is installed
    /// (an OpenTelemetry exporter, say) receives them. Their sizes (`step.input.bytes`, `step.output.bytes`) are always
    /// recorded.
    #[must_use]
    pub fn trace_payloads(mut self, max_bytes: usize) -> Self {
        self.trace_payloads = Some(max_bytes);
        self
    }

    /// Keeps finished instances for `period` after their last change; [`Engine::sweep`] purges older ones.
    #[must_use]
    pub fn retention(mut self, period: std::time::Duration) -> Self {
        self.retention = Some(period);
        self
    }

    /// Passes everything the engine stores (journals and history payloads) through `codec`, for example to encrypt
    /// it. An engine reading those records needs the same codec.
    #[must_use]
    pub fn codec(mut self, codec: impl PayloadCodec) -> Self {
        self.codec = Some(Arc::new(codec));
        self
    }

    /// The time source for `ctx.now()`, durable sleeps, step timeouts and retry delays. Defaults to [`SystemClock`].
    ///
    /// Tests pass a clock from [`crate::testing`]; sharing one clock between engines keeps time moving across a
    /// simulated crash.
    #[must_use]
    pub fn clock(mut self, clock: impl Clock) -> Self {
        self.clock = Some(Arc::new(clock));
        self
    }

    /// Checks the registrations and creates the engine.
    ///
    /// # Errors
    /// `Error::Invalid` if registrations conflict or refer to something that does not exist.
    pub fn build(self) -> Result<Engine, Error> {
        let mut registry = self.registry;
        registry.add_builtins();
        registry.apply_fakes();
        #[cfg(feature = "yaml")]
        {
            registry.validate(&self.catalogs)?;
            self.catalogs.validate()?;
        }
        #[cfg(not(feature = "yaml"))]
        registry.validate()?;
        let limits = Arc::new(super::limits::Limits::new(
            self.limits,
            self.blocking_limit,
        )?);
        for task in registry.tasks.values() {
            limits.check(task)?;
        }

        let persistence = self
            .persistence
            .unwrap_or_else(|| -> Arc<dyn PersistenceProvider> {
                Arc::new(InMemoryPersistence::new())
            });
        let cache = self
            .cache
            .unwrap_or_else(|| -> Arc<dyn CacheProvider> { Arc::new(InMemoryCache::new()) });

        let clock = self.clock.unwrap_or_else(|| Arc::new(SystemClock));
        // Chosen here, as the YAML interpreter's store checks its writes against the leases it names.
        let owner = self
            .engine_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        // YAML workflows run on the YAML interpreter, which calls native tasks and custom executors by name.
        #[cfg(feature = "yaml")]
        let yaml = {
            // With a codec, the interpreter's payloads are encoded like the engine's own records.
            let encoded: Arc<dyn PersistenceProvider> = match &self.codec {
                Some(codec) => Arc::new(super::fence::CodecStore {
                    inner: Arc::clone(&persistence),
                    codec: Arc::clone(codec),
                }),
                None => Arc::clone(&persistence),
            };
            // With leases, the interpreter writes for an instance only while this engine holds its lease.
            let interpreter_store: Arc<dyn PersistenceProvider> = match self.lease {
                Some(ttl) if persistence.supports_leases() => Arc::new(super::fence::LeaseFence {
                    inner: Arc::clone(&encoded),
                    owner: owner.clone(),
                    ttl,
                    clock: Arc::clone(&clock),
                    held: std::sync::Mutex::new(HashMap::new()),
                }),
                Some(_) | None => encoded,
            };
            let mut legacy = DurableEngine::new_with_config(
                interpreter_store,
                Arc::clone(&cache),
                self.event_buffer,
            )
            .map_err(|e| Error::Engine(e.to_string()))?;
            let mut natives: HashMap<String, Box<dyn Executor>> = registry
                .tasks
                .iter()
                .map(|(name, task)| {
                    ((*name).to_string(), {
                        let executor: Box<dyn Executor> = Box::new(NativeExecutor {
                            task: task.clone(),
                            limits: Arc::clone(&limits),
                        });
                        executor
                    })
                })
                .collect();
            for (name, executor) in &registry.executors {
                natives.insert(
                    name.clone(),
                    Box::new(CustomExecutor {
                        name: name.clone(),
                        executor: Arc::clone(executor),
                    }),
                );
            }
            legacy.add_executors(natives);
            legacy.add_workflows(self.yaml_workflows);
            legacy.set_clock(Arc::clone(&clock));
            YamlRuntime {
                catalogs: self.catalogs,
                legacy,
            }
        };
        #[cfg(not(feature = "yaml"))]
        let yaml = YamlRuntime {};

        let mut shared = Shared::new(
            persistence,
            cache,
            registry,
            yaml,
            self.self_replay,
            clock,
            self.codec,
        );
        shared.retention = self.retention;
        shared.limits = limits;
        shared.payloads = super::observe::Payloads {
            max_bytes: self.trace_payloads,
        };
        if let Some(mode) = self
            .remote
            .clone()
            .map_or_else(super::remote::RemoteMode::from_env, |mode| Ok(Some(mode)))?
        {
            if mode == super::remote::RemoteMode::Kubernetes
                && !shared.persistence.supports_task_attempts()
            {
                return Err(Error::invalid(
                    "the `kubernetes` remote mode needs a store that keeps task attempts (the in-memory, SQLite and PostgreSQL stores do); the worker and the Pods must share it",
                ));
            }
            // A fresh engine's cell is empty.
            shared.remote_tasks.get_or_init(|| mode);
        }
        if self.park_after.is_some() && self.lease.is_none() {
            return Err(Error::invalid(
                "`park_idle_after` needs a `lease`: a parked instance is one that no engine holds",
            ));
        }
        if let Some(ttl) = self.lease {
            if ttl.is_zero() {
                return Err(Error::invalid(
                    "the lease needs a duration longer than zero",
                ));
            }
            if self.poll.is_zero() {
                return Err(Error::invalid(
                    "the poll interval needs a duration longer than zero",
                ));
            }
            if self.poll >= ttl {
                return Err(Error::invalid(format!(
                    "the lease has to outlast the poll interval: {ttl:?} is not longer than {:?}, so the lease would lapse between renewals",
                    self.poll
                )));
            }
            if !shared.persistence.supports_leases() {
                return Err(Error::invalid(
                    "`lease` needs a store that supports leases (all built-in stores do)",
                ));
            }
            shared.leasing = Some(super::runtime::Leasing {
                owner,
                ttl,
                poll: self.poll,
                park_after: self.park_after,
            });
            if let Some(after) = self.park_after {
                if !shared.persistence.supports_parking() {
                    return Err(Error::invalid(
                        "`park_idle_after` needs a store that supports parking (the in-memory, SQLite and PostgreSQL stores do)",
                    ));
                }
                if after.is_zero() {
                    return Err(Error::invalid("`park_idle_after` must be longer than zero"));
                }
            }
        }
        let shared = Arc::new(shared);
        super::runtime::register_on_store(&shared)?;
        #[cfg(any(feature = "http-listener", feature = "grpc-listener"))]
        for listener in self.listeners {
            let serving = listener.start(Arc::downgrade(&shared))?;
            super::runtime::lock(&shared.listeners).push(Arc::new(serving));
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            for schedule in self.schedules {
                shared.spawn_background(super::schedule::drive(schedule, Arc::downgrade(&shared)));
            }
            if shared.leasing.is_some() {
                shared.spawn_background(super::runtime::tend_leases(Arc::downgrade(&shared)));
            }
        }
        Ok(Engine { shared })
    }
}

/// Runs workflows: Rust workflows written with `#[workflow]`, and YAML workflows bound to Rust types.
///
/// Dropping the last handle to an engine stops its running instances without ending them, so a new engine over the
/// same store can resume them.
#[derive(Clone)]
pub struct Engine {
    shared: Arc<Shared>,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine").finish_non_exhaustive()
    }
}

impl Engine {
    /// Starts configuring an engine.
    #[must_use]
    pub fn builder() -> EngineBuilder {
        EngineBuilder::new()
    }

    /// Starts a workflow and returns as soon as the instance exists.
    ///
    /// # Errors
    /// `Error::Invalid` if the workflow is not registered or calls something that does not exist.
    pub async fn execute<R: Runnable>(
        &self,
        runnable: R,
        input: R::In,
    ) -> Result<ExecutionHandle<R::Out>, Error> {
        self.shared.check_accepting()?;
        let value = serde_json::to_value(&input)
            .map_err(|e| Error::invalid(format!("the input could not be serialized: {e}")))?;
        let launched = match runnable.target() {
            RunTarget::Native(info) => {
                let entry = self.shared.find_workflow(&info.id)?;
                let id = uuid::Uuid::new_v4().to_string();
                let journal = Journal::new(info.id.clone(), value.clone());
                self.shared.launch(id, entry, value, journal).await?
            }
            #[cfg(feature = "yaml")]
            RunTarget::Definition(definition) => {
                self.shared.launch_definition(&definition, value).await?
            }
            #[cfg(feature = "yaml")]
            RunTarget::Catalog { name, version } => {
                let definition = self.shared.yaml.catalogs.load(name, version).await?;
                self.shared.launch_definition(&definition, value).await?
            }
        };
        Ok(self.wrap(launched))
    }

    /// Continues an instance that was stopped (for example because its process died) from its journal.
    ///
    /// # Errors
    /// `Error::Invalid` if the instance belongs to a different workflow or version than `W`.
    pub async fn resume<W: WorkflowDef>(&self, id: &str) -> Result<ExecutionHandle<W::Out>, Error> {
        let journal = self.shared.load_journal(id).await?.ok_or_else(|| {
            Error::NotFound(format!(
                "workflow instance `{id}` was not found in the store"
            ))
        })?;
        let wanted = WorkflowId::of::<W>();
        if journal.workflow != wanted {
            return Err(Error::invalid(format!(
                "instance {id} belongs to workflow {}, not {wanted}; resume it with the workflow version that started it",
                journal.workflow
            )));
        }
        self.attach(id, journal).await
    }

    /// A handle to an instance that has a journal: the running instance if it runs here, the stored result if it has
    /// ended, and otherwise the instance resumed from its journal.
    async fn attach<Out>(&self, id: &str, journal: Journal) -> Result<ExecutionHandle<Out>, Error> {
        if let Some(core) = self.shared.instance(id) {
            return Ok(self.wrap(Launched { core }));
        }
        if let Some(ended) = journal.ended() {
            let core = InstanceCore::new(
                id.to_string(),
                journal.workflow.clone(),
                super::workflow::ReplayMode::Strict,
                Arc::downgrade(&self.shared),
                journal,
                None,
                true,
            );
            core.log.close();
            core.publish(ended);
            return Ok(self.wrap(Launched { core }));
        }
        if let Some((holder, _)) = self.shared.take_lease(id).await? {
            return Ok(self.wrap(Launched {
                core: self.remote(id, journal, holder),
            }));
        }
        let entry = self.shared.find_workflow(&journal.workflow)?;
        let input = journal.input.clone();
        let launched = self
            .shared
            .launch(id.to_string(), entry, input, journal)
            .await?;
        Ok(self.wrap(launched))
    }

    /// A handle's view of an instance another engine runs: signals and cancellation go through the store, and the
    /// result is read from the store once the instance ends.
    fn remote(&self, id: &str, journal: Journal, holder: String) -> Arc<InstanceCore> {
        let core = InstanceCore::new(
            id.to_string(),
            journal.workflow.clone(),
            super::workflow::ReplayMode::Strict,
            Arc::downgrade(&self.shared),
            journal,
            None,
            true,
        );
        core.remote.get_or_init(|| holder);
        let watched = Arc::clone(&core);
        let shared = Arc::downgrade(&self.shared);
        self.shared.spawn_background(async move {
            loop {
                let poll = {
                    let Some(shared) = shared.upgrade() else {
                        return;
                    };
                    shared
                        .leasing
                        .as_ref()
                        .map_or(std::time::Duration::from_secs(1), |l| l.poll)
                };
                tokio::time::sleep(poll).await;
                if watched.has_ended() {
                    return;
                }
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                if let Ok(Some(journal)) = shared.load_journal(&watched.id).await
                    && let Some(ended) = journal.ended()
                {
                    watched.log.close();
                    watched.publish(ended);
                    return;
                }
            }
        });
        core
    }

    /// Starts a workflow with [`ExecuteOptions`]: an id of your choosing (see [`execute_with_id`](Self::execute_with_id))
    /// and a deadline for the whole run.
    ///
    /// # Errors
    /// As for [`execute`](Self::execute) and [`execute_with_id`](Self::execute_with_id).
    pub async fn execute_with<R: Runnable>(
        &self,
        runnable: R,
        input: R::In,
        options: ExecuteOptions,
    ) -> Result<ExecutionHandle<R::Out>, Error> {
        #[cfg_attr(not(feature = "yaml"), allow(clippy::infallible_destructuring_match))]
        let info = match runnable.target() {
            RunTarget::Native(info) => info,
            #[cfg(feature = "yaml")]
            RunTarget::Definition(definition) => {
                // Serialized before awaiting, so the future does not hold the input (which need not be `Sync`).
                let value = serde_json::to_value(&input).map_err(|e| {
                    Error::invalid(format!("the input could not be serialized: {e}"))
                })?;
                return self
                    .execute_definition_with(&definition, value, options)
                    .await;
            }
            #[cfg(feature = "yaml")]
            RunTarget::Catalog { .. } => {
                return Err(Error::invalid(
                    "execute_with starts Rust and YAML workflows; run catalog workflows with `execute`",
                ));
            }
        };
        let value = serde_json::to_value(&input)
            .map_err(|e| Error::invalid(format!("the input could not be serialized: {e}")))?;
        self.shared.check_accepting()?;
        let _starting = self.shared.starts.lock().await;
        let id = options
            .id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if let Some(journal) = self.shared.load_journal(&id).await? {
            if options.create_only {
                return Err(Error::invalid(format!("instance `{id}` already exists")));
            }
            if journal.workflow != info.id {
                return Err(Error::invalid(format!(
                    "instance `{id}` already exists and belongs to workflow {}, not {}",
                    journal.workflow, info.id
                )));
            }
            return self.attach(&id, journal).await;
        }
        let entry = self.shared.find_workflow(&info.id)?;
        let mut journal = Journal::new(info.id.clone(), value.clone());
        if let Some(timeout) = options.timeout {
            // A new journal is written out in full by its first persist, deadline included.
            journal.deadlines.insert(
                super::runtime::WORKFLOW_DEADLINE.to_string(),
                super::clock::after(self.shared.clock.now(), timeout),
            );
        }
        let launched = self.shared.launch(id, entry, value, journal).await?;
        Ok(self.wrap(launched))
    }

    /// Starts a workflow under an id you choose. Starting the same id again returns the existing instance instead of a
    /// second one, so a retried request cannot start the work twice.
    ///
    /// # Errors
    /// `Error::Invalid` if an instance with this id exists and belongs to a different workflow, or if `runnable` is not
    /// a Rust workflow.
    pub async fn execute_with_id<R: Runnable>(
        &self,
        id: impl Into<String>,
        runnable: R,
        input: R::In,
    ) -> Result<ExecutionHandle<R::Out>, Error> {
        self.execute_with(runnable, input, ExecuteOptions::new().id(id))
            .await
    }

    /// A handle to an existing instance of `W`, for signalling, querying, cancelling or awaiting it. An instance that
    /// is not running in this engine but has not ended is resumed from its journal.
    ///
    /// # Errors
    /// If there is no such instance, or it belongs to a different workflow than `W`.
    pub async fn handle<W: WorkflowDef>(&self, id: &str) -> Result<ExecutionHandle<W::Out>, Error> {
        let journal =
            self.shared.load_journal(id).await?.ok_or_else(|| {
                Error::NotFound(format!("workflow instance `{id}` was not found"))
            })?;
        let wanted = WorkflowId::of::<W>();
        if journal.workflow != wanted {
            return Err(Error::invalid(format!(
                "instance {id} belongs to workflow {}, not {wanted}",
                journal.workflow
            )));
        }
        self.attach(id, journal).await
    }

    /// Resumes every instance in the store that was running when its engine stopped. Call it once after building an
    /// engine over a durable store.
    ///
    /// Child workflows are resumed by their parents. Instances of workflows this engine does not register are left as
    /// they are and reported in [`Recovery::unrecoverable`].
    ///
    /// # Errors
    /// If the store cannot be read.
    pub async fn recover(&self) -> Result<Recovery, Error> {
        let span = super::observe::engine_span("recover", "instances");
        let result = self.recover_in_span().instrument(span.clone()).await;
        match &result {
            Ok(recovery) => {
                span.record("engine.count", recovery.resumed.len());
            }
            Err(error) => super::observe::record_error(
                &span,
                super::observe::error_type(error),
                &error.to_string(),
            ),
        }
        result
    }

    /// Starts the instance `id` if it is pending or running, this engine runs its workflow, and it wins the lease. An
    /// instance whose workflow is not registered here is left for an engine that registers it, and a failure to start
    /// one is logged, so that it does not hold up the others.
    async fn claim(&self, id: String, recovery: &mut Recovery) {
        let started = async {
            if self.shared.instance(&id).is_some() {
                return Ok(None);
            }
            let journal = self.shared.load_journal(&id).await?;
            let Some(workflow) = journal.as_ref().map(|journal| journal.workflow.clone()) else {
                return Ok(None);
            };
            let Ok(entry) = self.shared.find_workflow(&workflow) else {
                return Ok(None);
            };
            if self.shared.take_lease(&id).await?.is_some() {
                // Another engine claimed it first.
                return Ok(None);
            }
            // Read again under the lease: another engine may have run it to its end since it was listed.
            let Some(journal) = self.shared.load_journal(&id).await? else {
                self.shared.release_lease(&id).await;
                return Ok(None);
            };
            if !journal.status.is_active() || journal.parent.is_some() {
                // Ended: nothing is left to offer. The engine that ran it may have stopped before it recorded the end.
                let done = journal.parent.is_some()
                    || (self
                        .shared
                        .record_change(&id, &self.shared.indexed_run(&journal))
                        .await
                        && self.shared.finish_deletion(&id, journal.created_at).await);
                if done {
                    self.shared.release_lease(&id).await;
                }
                return Ok(None);
            }
            let resumed = journal.status == JournalStatus::Running;
            let input = journal.input.clone();
            let launched = self
                .shared
                .launch_in(
                    id.clone(),
                    entry,
                    input,
                    journal,
                    super::observe::Parent::Detached,
                )
                .await;
            if launched.is_err() {
                self.shared.yield_lease(&id).await;
            }
            // An instance a worker claimed may be parked when it is idle (see `EngineBuilder::park_idle_after`).
            launched.map(|launched| {
                launched
                    .core
                    .parking
                    .parkable
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Some(resumed)
            })
        }
        .await;
        match started {
            Ok(Some(true)) => recovery.resumed.push(id),
            Ok(Some(false)) => recovery.started.push(id),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(instance.id = %id, %error, "an instance could not be started");
            }
        }
    }

    /// Records a request to run `workflow`, and returns without running it. Whichever engine on the same store
    /// registers the workflow claims the instance and runs it (see [`serve`](Self::serve) and
    /// [`recover`](Self::recover)). This engine need not register the workflow: a control plane submits work for the
    /// workers.
    ///
    /// `id` names the instance. Submitting an id that exists for the same workflow records nothing and reports
    /// `created: false`, so a request can be repeated safely; an id that belongs to another workflow is an error. Without
    /// an id, one is generated. The input is stored as given: nothing checks it against the workflow's schema here.
    ///
    /// # Errors
    /// If the engine is shutting down, the input cannot be serialized, the id belongs to another workflow, or the store
    /// cannot be written.
    pub async fn submit(
        &self,
        workflow: &WorkflowId,
        id: Option<&str>,
        input: impl Serialize,
    ) -> Result<Submitted, Error> {
        self.submit_with_metadata(workflow, id, input, RunMetadata::default())
            .await
    }

    /// [`submit`](Self::submit) with labels and annotations on the run. A repeated request leaves the first ones.
    ///
    /// # Errors
    /// As [`submit`](Self::submit).
    pub async fn submit_with_metadata(
        &self,
        workflow: &WorkflowId,
        id: Option<&str>,
        input: impl Serialize,
        metadata: RunMetadata,
    ) -> Result<Submitted, Error> {
        self.shared.check_accepting()?;
        let input = serde_json::to_value(input)
            .map_err(|e| Error::invalid(format!("the input could not be serialized: {e}")))?;
        let id = id.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
        let created = self
            .shared
            .submit(workflow.clone(), &id, input, metadata)
            .await?;
        Ok(Submitted { id, created })
    }

    /// The newest revision of the store's change feed: pass it to [`changes`](Self::changes) to hear of what happens
    /// next. Read it **before** listing instances, so that nothing falls between the two.
    ///
    /// # Errors
    /// If the store keeps no change feed (redb, or your own without one) or cannot be read.
    pub async fn revision(&self) -> Result<u64, Error> {
        self.shared
            .persistence
            .current_revision()
            .await?
            .ok_or_else(no_change_feed)
    }

    /// Up to `limit` instances that appeared, changed status or were purged after revision `since`, in revision order.
    /// Each appears once, with its latest change: a watcher learns where every instance ended up, not every step on the
    /// way. Child workflows are not in the feed.
    ///
    /// # Errors
    /// As [`revision`](Self::revision).
    pub async fn changes(&self, since: u64, limit: usize) -> Result<Vec<Change>, Error> {
        self.shared
            .persistence
            .list_changes(since, limit)
            .await?
            .ok_or_else(no_change_feed)
    }

    /// Runs this engine as a worker: until [`shutdown`](Self::shutdown), it keeps claiming the instances other engines
    /// [`submit`](Self::submit)ted for the workflows it registers, and takes over instances whose engine stopped or
    /// lost its lease. It looks every [`poll_interval`](EngineBuilder::poll_interval).
    ///
    /// Start it once, after the engine is built, in its own task (`tokio::spawn(engine.clone().serve())`). It is
    /// [`recover`](Self::recover) in a loop, with a cheaper look between full ones. It needs a
    /// [`lease`](EngineBuilder::lease) on the engine.
    ///
    /// The first look, and one every five minutes after it, reads the header of every stored instance (it also finds
    /// instances nobody offered, such as YAML workflows). The looks in between ask the store only for instances that
    /// are on offer for this engine's workflows and have no live lease, so their cost does not grow with the store.
    /// A store that cannot answer that query (redb, or your own that does not implement
    /// [`list_claimable`](crate::persistence::PersistenceProvider::list_claimable)) gets the full read every time.
    ///
    /// # Errors
    /// If the engine has no [`lease`](EngineBuilder::lease). A look that fails is logged and repeated at the next
    /// interval.
    pub async fn serve(&self) -> Result<(), Error> {
        // A child process that was started for one attempt does that and ends.
        if self.run_task_if_requested().await? {
            return Ok(());
        }
        // A worker that serves runs can be started again as a task runner, so its fan-outs may leave its process.
        self.shared
            .remote_tasks
            .get_or_init(super::remote::RemoteMode::subprocess);
        let Some(leasing) = self.shared.leasing.as_ref() else {
            return Err(Error::invalid(
                "serve needs a lease: set `EngineBuilder::lease` so that workers do not start the same instance",
            ));
        };
        let poll = leasing.poll;
        let workflows: Vec<String> = self.shared.registry.workflows.keys().cloned().collect();
        let mut next_scan = self.shared.clock.now();
        let mut next_heartbeat = next_scan;
        loop {
            if self
                .shared
                .shutting_down
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Ok(());
            }
            let now = self.shared.clock.now();
            if now >= next_heartbeat {
                next_heartbeat = super::clock::after(now, super::registry::HEARTBEAT);
                if let Err(error) = self.shared.register_worker(&leasing.owner).await {
                    tracing::warn!(%error, "the worker could not be registered; trying again");
                }
            }
            let result = if now >= next_scan {
                next_scan = super::clock::after(now, FULL_SCAN_EVERY);
                self.recover_in_span().await.map(|_| ())
            } else {
                self.claim_offered(&workflows).await
            };
            if let Err(error) = result {
                tracing::warn!(%error, "looking for instances to run failed; trying again");
            }
            if let Some(after) = leasing.park_after {
                self.shared.park_idle(after).await;
            }
            tokio::time::sleep(poll).await;
        }
    }

    /// Claims what the store offers for `workflows`: a query for the instances whose lease is free, not a read of every
    /// instance. A store that cannot answer it gets the full scan.
    async fn claim_offered(&self, workflows: &[String]) -> Result<(), Error> {
        let now = self.shared.clock.now();
        let Some(ids) = self
            .shared
            .persistence
            .list_claimable(now, workflows, CLAIM_BATCH)
            .await?
        else {
            return self.recover_in_span().await.map(|_| ());
        };
        let mut recovery = Recovery::default();
        for id in ids {
            self.claim(id, &mut recovery).await;
        }
        Ok(())
    }

    async fn recover_in_span(&self) -> Result<Recovery, Error> {
        let mut recovery = Recovery::default();
        for summary in self.shared.summaries().await? {
            let journal = summary.journal;
            if journal.parent.is_some() || self.shared.instance(&summary.id).is_some() {
                continue;
            }
            match journal.status {
                JournalStatus::Pending => {
                    self.claim(summary.id, &mut recovery).await;
                    continue;
                }
                JournalStatus::Running => {}
                JournalStatus::Completed | JournalStatus::Faulted | JournalStatus::Cancelled => {
                    continue;
                }
            }
            if self.shared.take_lease(&summary.id).await?.is_some() {
                // Another engine holds the instance's lease: it is running there.
                continue;
            }
            match self.shared.find_workflow(&journal.workflow) {
                Ok(entry) => {
                    // The summary is only the journal's header; resuming needs its whole history.
                    let journal = self
                        .shared
                        .load_journal(&summary.id)
                        .await?
                        .unwrap_or(journal);
                    let input = journal.input.clone();
                    // Each recovered instance is a trace of its own, linked to the recovery.
                    self.shared
                        .launch_in(
                            summary.id.clone(),
                            entry,
                            input,
                            journal,
                            super::observe::Parent::Detached,
                        )
                        .await?;
                    recovery.resumed.push(summary.id);
                }
                Err(_) => recovery.unrecoverable.push(Unrecoverable {
                    workflow: journal.workflow.to_string(),
                    reason: format!(
                        "workflow {} is not registered on this engine",
                        journal.workflow
                    ),
                    id: summary.id,
                }),
            }
        }
        #[cfg(feature = "yaml")]
        self.recover_yaml(&mut recovery).await?;
        Ok(recovery)
    }

    /// `execute_with` for a YAML workflow: an id of the caller's choosing. A YAML workflow sets its own deadline (its
    /// `timeout`), so a `timeout` option is rejected.
    #[cfg(feature = "yaml")]
    async fn execute_definition_with<O: DeserializeOwned + Send + 'static>(
        &self,
        definition: &crate::dsl::workflow::WorkflowDefinition,
        value: Value,
        options: ExecuteOptions,
    ) -> Result<ExecutionHandle<O>, Error> {
        if options.timeout.is_some() {
            return Err(Error::invalid(
                "a YAML workflow's deadline is its `timeout`; `ExecuteOptions::timeout` applies to Rust workflows",
            ));
        }
        self.shared.check_accepting()?;
        let _starting = self.shared.starts.lock().await;
        if let Some(id) = &options.id {
            if let Some(core) = self.shared.instance(id)
                && !options.create_only
            {
                return Ok(self.wrap(Launched { core }));
            }
            if let Some(record) = self.yaml_record(id).await? {
                if options.create_only {
                    return Err(Error::invalid(format!("instance `{id}` already exists")));
                }
                return self.attach_yaml(definition, id, record).await;
            }
            if self.shared.persistence.get_checkpoint(id).await?.is_some() {
                return Err(Error::invalid(format!("instance `{id}` already exists")));
            }
        }
        let launched = self
            .shared
            .launch_definition_as(definition, value, options.id)
            .await?;
        Ok(self.wrap(launched))
    }

    /// A handle to a YAML instance the store already has: it carries on if it was running, and gives its stored outcome
    /// if it had ended.
    #[cfg(feature = "yaml")]
    async fn attach_yaml<O>(
        &self,
        definition: &crate::dsl::workflow::WorkflowDefinition,
        id: &str,
        record: YamlRecord,
    ) -> Result<ExecutionHandle<O>, Error> {
        let Some(outcome) = record.outcome else {
            let launched = self
                .shared
                .resume_definition(definition, id.to_string(), record.input)
                .await?;
            return Ok(self.wrap(launched));
        };
        let core = InstanceCore::new(
            id.to_string(),
            record.info.workflow.clone(),
            super::workflow::ReplayMode::Strict,
            Arc::downgrade(&self.shared),
            Journal::new(record.info.workflow, record.input),
            None,
            true,
        );
        core.log.close();
        core.publish(outcome);
        Ok(self.wrap(Launched { core }))
    }

    /// Resumes the YAML instances that were running. The YAML engine keeps its own record (events and a checkpoint),
    /// which names the workflow; its definition has to be registered with [`EngineBuilder::yaml_workflow`].
    #[cfg(feature = "yaml")]
    async fn recover_yaml(&self, recovery: &mut Recovery) -> Result<(), Error> {
        for id in self.yaml_ids().await? {
            if self.shared.instance(&id).is_some() {
                continue;
            }
            let Some(record) = self.yaml_record(&id).await? else {
                continue;
            };
            if record.info.status != Status::Running {
                continue;
            }
            if self.shared.take_lease(&id).await?.is_some() {
                // Another engine holds the instance's lease: it is running there.
                continue;
            }
            match self.shared.yaml.legacy.registered(&record.key).await {
                Some(definition) => {
                    self.shared
                        .resume_definition(&definition, id.clone(), record.input)
                        .await?;
                    recovery.resumed.push(id);
                }
                None => recovery.unrecoverable.push(Unrecoverable {
                    reason: format!(
                        "YAML workflow {} is not registered on this engine (EngineBuilder::yaml_workflow)",
                        record.key
                    ),
                    workflow: record.key,
                    id,
                }),
            }
        }
        Ok(())
    }

    /// The ids in the store that are not native journals: the YAML engine's instances.
    #[cfg(feature = "yaml")]
    async fn yaml_ids(&self) -> Result<Vec<String>, Error> {
        let native: std::collections::HashSet<String> = self
            .shared
            .summaries()
            .await?
            .into_iter()
            .map(|summary| summary.id)
            .collect();
        Ok(self
            .shared
            .indexed()
            .await?
            .into_iter()
            .filter(|id| !native.contains(id))
            .collect())
    }

    /// What the YAML engine's stored events say about instance `id`; `None` if it has no `WorkflowStarted`.
    #[cfg(feature = "yaml")]
    async fn yaml_record(&self, id: &str) -> Result<Option<YamlRecord>, Error> {
        use crate::workflow::WorkflowEvent;
        let codec = self.shared.codec.as_deref();
        let events = self
            .shared
            .persistence
            .get_events(id)
            .await?
            .into_iter()
            .map(|event| {
                super::runtime::map_payloads(event, |value| super::codec::decode(codec, value))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let Some((key, input, started_at)) = events.iter().find_map(|event| {
            if let WorkflowEvent::WorkflowStarted {
                workflow_id,
                initial_data,
                timestamp,
                ..
            } = event
            {
                Some((workflow_id.clone(), initial_data.clone(), *timestamp))
            } else {
                None
            }
        }) else {
            return Ok(None);
        };
        let status = events
            .iter()
            .find_map(|event| {
                if matches!(event, WorkflowEvent::WorkflowCompleted { .. }) {
                    Some(Status::Completed)
                } else if matches!(event, WorkflowEvent::WorkflowFailed { .. }) {
                    Some(Status::Faulted)
                } else if matches!(event, WorkflowEvent::WorkflowCancelled { .. }) {
                    Some(Status::Cancelled)
                } else {
                    None
                }
            })
            .unwrap_or(Status::Running);
        // The key is `namespace/name/version`, as `WorkflowStarted` records it.
        let mut parts = key.splitn(3, '/');
        let workflow = WorkflowId {
            namespace: parts.next().unwrap_or_default().to_string(),
            name: parts.next().unwrap_or_default().to_string(),
            version: parts.next().unwrap_or_default().to_string(),
        };
        // A YAML instance ends with the first of these; the other events are its tasks'.
        #[allow(clippy::wildcard_enum_match_arm)]
        let outcome = events.iter().find_map(|event| match event {
            WorkflowEvent::WorkflowCompleted { final_data, .. } => Some(Ok(final_data.clone())),
            WorkflowEvent::WorkflowFailed { error, .. } => {
                Some(Err(Error::Faulted(super::error::Fault::runtime(error))))
            }
            WorkflowEvent::WorkflowCancelled { .. } => Some(Err(Error::Cancelled)),
            _ => None,
        });
        Ok(Some(YamlRecord {
            outcome,
            info: InstanceInfo {
                id: id.to_string(),
                workflow,
                status,
                started_at: Some(started_at),
                updated_at: events.iter().map(WorkflowEvent::timestamp).max(),
                parent: None,
                input: None,
                metadata: RunMetadata::default(),
                deletion_requested_at: None,
            },
            key,
            input,
        }))
    }

    /// The instances in the store that match `filter`, oldest first. This reads every instance; to show them a part
    /// at a time, use [`page`](Self::page).
    ///
    /// # Errors
    /// If the store cannot be read.
    pub async fn list(&self, filter: &ListFilter) -> Result<Vec<InstanceInfo>, Error> {
        let mut found = self.scan(filter).await?;
        found.sort_by(|a, b| a.started_at.cmp(&b.started_at).then(a.id.cmp(&b.id)));
        Ok(found
            .into_iter()
            .skip(filter.offset)
            .take(filter.limit.unwrap_or(usize::MAX))
            .collect())
    }

    /// Up to [`limit`](ListFilter::limit) of the instances that match `filter`, in its [`order`](ListFilter::order),
    /// from after [`after`](ListFilter::after). [`offset`](ListFilter::offset) does not apply.
    ///
    /// A store with a run index (all built-in stores but Redb) reads only the page. The other stores, and a filter
    /// that includes child instances, read every instance. A page can be shorter than the limit and still have a
    /// [`next`](Page::next).
    ///
    /// # Errors
    /// [`Error::Invalid`] for a cursor this engine did not make; otherwise if the store cannot be read.
    pub async fn page(&self, filter: &ListFilter) -> Result<Page, Error> {
        let mut query = filter.query()?;
        // One more than asked for, to know whether there is a next page.
        query.limit = filter.limit.map(|limit| limit.saturating_add(1));
        let indexed = if filter.include_children {
            None
        } else {
            self.shared.persistence.query_runs(&query).await?
        };
        let Some(mut keys) = indexed else {
            return self.page_by_scan(filter, &query).await;
        };
        let next = next_cursor(&mut keys, filter.limit);
        let mut items = Vec::with_capacity(keys.len());
        for key in keys {
            // The index can lag behind the run by a moment, so the filter is applied to the run itself too.
            if let Some(info) = self.info(&key.instance_id).await?
                && filter.matches(&info)
            {
                items.push(info);
            }
        }
        Ok(Page { items, next })
    }

    /// How many instances match `filter`, by workflow version and status. `order`, `after`, `offset` and `limit` do not
    /// apply.
    ///
    /// # Errors
    /// If the store cannot be read.
    pub async fn count(&self, filter: &ListFilter) -> Result<Vec<RunCount>, Error> {
        let mut query = filter.query()?;
        query.after = None;
        let indexed = if filter.include_children {
            None
        } else {
            self.shared.persistence.count_runs(&query).await?
        };
        if let Some(counts) = indexed {
            return Ok(counts
                .into_iter()
                .filter_map(|count| {
                    Some(RunCount {
                        status: Status::named(&count.status)?,
                        workflow: WorkflowId::new(count.namespace, count.name, count.version),
                        count: count.count,
                    })
                })
                .collect());
        }
        let mut counts: std::collections::BTreeMap<(String, &str), RunCount> =
            std::collections::BTreeMap::new();
        for info in self.scan(filter).await? {
            let run_count = counts
                .entry((info.workflow.key(), info.status.name()))
                .or_insert_with(|| RunCount {
                    workflow: info.workflow.clone(),
                    status: info.status,
                    count: 0,
                });
            run_count.count = run_count.count.saturating_add(1);
        }
        Ok(counts.into_values().collect())
    }

    async fn page_by_scan(&self, filter: &ListFilter, query: &RunQuery) -> Result<Page, Error> {
        let mut found: Vec<(RunKey, InstanceInfo)> = self
            .scan(filter)
            .await?
            .into_iter()
            .map(|info| {
                let key = RunKey {
                    instance_id: info.id.clone(),
                    started_at: info.started_at.unwrap_or_default(),
                };
                (key, info)
            })
            .filter(|(key, _)| {
                query
                    .after
                    .as_ref()
                    .is_none_or(|after| query.compare(key, after).is_gt())
            })
            .collect();
        found.sort_by(|a, b| query.compare(&a.0, &b.0));
        found.truncate(query.limit.unwrap_or(usize::MAX));
        let mut keys: Vec<RunKey> = found.iter().map(|(key, _)| key.clone()).collect();
        let next = next_cursor(&mut keys, filter.limit);
        let items = found
            .into_iter()
            .take(keys.len())
            .map(|(_, info)| info)
            .collect();
        Ok(Page { items, next })
    }

    /// Every instance that matches `filter`, in no particular order.
    async fn scan(&self, filter: &ListFilter) -> Result<Vec<InstanceInfo>, Error> {
        let deletions = self.shared.deletion_requests().await?;
        // Only the YAML runs are added after the fact.
        #[cfg_attr(not(feature = "yaml"), allow(unused_mut))]
        let mut found: Vec<InstanceInfo> = self
            .shared
            .summaries()
            .await?
            .into_iter()
            .map(|summary| {
                let deletion = deletions
                    .get(&summary.id)
                    .and_then(|request| request.applies_to(summary.journal.created_at));
                native_info(summary.id, summary.journal, deletion)
            })
            .filter(|info| filter.matches(info))
            .collect();
        #[cfg(feature = "yaml")]
        for id in self.yaml_ids().await? {
            if let Some(record) = self.yaml_record(&id).await?
                && filter.matches(&record.info)
            {
                found.push(record.info);
            }
        }
        Ok(found)
    }

    /// One instance as it is listed; `None` if there is none with this id.
    async fn info(&self, id: &str) -> Result<Option<InstanceInfo>, Error> {
        if let Some(journal) = self.shared.load_header(id).await? {
            let deletion = self
                .shared
                .deletion_requested(id, journal.created_at)
                .await?;
            return Ok(Some(native_info(id.to_string(), journal, deletion)));
        }
        #[cfg(feature = "yaml")]
        if let Some(record) = self.yaml_record(id).await? {
            return Ok(Some(record.info));
        }
        Ok(None)
    }

    /// What the engine knows about one instance: its status, its run, how far it got, and what it is waiting for.
    ///
    /// # Errors
    /// If there is no such instance or the store cannot be read.
    pub async fn describe(&self, id: &str) -> Result<InstanceDetails, Error> {
        let Some(journal) = self.shared.load_journal(id).await? else {
            #[cfg(feature = "yaml")]
            if let Some(record) = self.yaml_record(id).await? {
                // The YAML engine keeps no journal: its steps are its completed tasks, and its timers are not listed.
                let steps = self
                    .shared
                    .persistence
                    .get_events(id)
                    .await?
                    .iter()
                    .filter(|event| {
                        matches!(event, crate::workflow::WorkflowEvent::TaskCompleted { .. })
                    })
                    .count();
                let status = match self.shared.instance(id) {
                    Some(core) => core.status().into(),
                    None => record.info.status,
                };
                return Ok(InstanceDetails {
                    id: record.info.id,
                    workflow: record.info.workflow,
                    status,
                    run: 1,
                    steps,
                    timers: Vec::new(),
                    pending_events: 0,
                    started_at: record.info.started_at,
                    updated_at: record.info.updated_at,
                    parent: None,
                    input: None,
                    submitted_input: None,
                    metadata: RunMetadata::default(),
                    deletion_requested_at: None,
                });
            }
            return Err(Error::NotFound(format!(
                "workflow instance `{id}` was not found"
            )));
        };
        let deletion_requested_at = self
            .shared
            .deletion_requested(id, journal.created_at)
            .await?;
        Ok(InstanceDetails {
            id: id.to_string(),
            deletion_requested_at,
            metadata: journal.meta,
            submitted_input: Some(journal.first_input.unwrap_or_else(|| journal.input.clone())),
            status: journal.status.into(),
            run: journal.run.max(1),
            steps: journal.steps.len(),
            timers: journal
                .deadlines
                .iter()
                .map(|(key, at)| PendingTimer {
                    key: key.clone(),
                    fires_at: *at,
                })
                .collect(),
            pending_events: journal
                .inbox
                .values()
                .map(std::collections::VecDeque::len)
                .sum(),
            started_at: journal.created_at,
            updated_at: journal.updated_at,
            parent: journal.parent.clone(),
            workflow: journal.workflow,
            input: Some(journal.input),
        })
    }

    pub(crate) fn from_shared(shared: Arc<Shared>) -> Self {
        Self { shared }
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Stops a schedule from firing until [`resume_schedule`](Self::resume_schedule). Stored, so it holds across
    /// restarts and for every engine on the store.
    ///
    /// # Errors
    /// If the store cannot be written.
    pub async fn pause_schedule(&self, name: &str) -> Result<(), Error> {
        super::schedule::update_state(self, name, |state| state.paused = true).await
    }

    /// Lets a paused schedule fire again. Fire times that passed while it was paused follow its catch-up policy.
    ///
    /// # Errors
    /// If the store cannot be written.
    pub async fn resume_schedule(&self, name: &str) -> Result<(), Error> {
        super::schedule::update_state(self, name, |state| state.paused = false).await
    }

    /// Removes a schedule for good: it does not fire again, here or after a restart.
    ///
    /// # Errors
    /// If the store cannot be written.
    pub async fn remove_schedule(&self, name: &str) -> Result<(), Error> {
        super::schedule::update_state(self, name, |state| state.removed = true).await
    }

    /// Deletes an instance whatever its state. One that has ended, or that no engine has started, is removed at once.
    /// One that is running is cancelled first, and removed when it has ended: until then
    /// [`describe`](Self::describe) says when deletion was asked for. Asking again is safe.
    ///
    /// Unlike [`purge`](Self::purge), which only removes what has ended.
    ///
    /// # Errors
    /// `Error::NotFound` if there is no such instance, `Error::Invalid` for a YAML instance that is still running, or a
    /// store failure.
    pub async fn delete(&self, id: &str) -> Result<Deletion, Error> {
        let Some(journal) = self.shared.load_journal(id).await? else {
            // A YAML instance, or nothing: `purge` knows which.
            self.purge(id).await?;
            return Ok(Deletion::Deleted);
        };
        if !journal.status.is_active() && self.shared.instance(id).is_none() {
            self.shared.remove_run(id).await?;
            return Ok(Deletion::Deleted);
        }
        if journal.status == JournalStatus::Pending && self.delete_unstarted(id).await? {
            return Ok(Deletion::Deleted);
        }
        self.shared
            .save_deletion_request(id, journal.created_at)
            .await?;
        self.shared
            .record_change(id, &self.shared.indexed_run(&journal))
            .await;
        let cancelled = self.cancel_instance(id).await;
        // Read again: it may have ended before the request was there for its engine to see.
        match self.shared.load_journal(id).await? {
            None => Ok(Deletion::Deleted),
            // Ended, and no longer in this engine, which would otherwise remove it itself.
            Some(journal) if !journal.status.is_active() && self.shared.instance(id).is_none() => {
                self.shared.remove_run(id).await?;
                Ok(Deletion::Deleted)
            }
            Some(journal) if journal.status.is_active() => cancelled.map(|()| Deletion::Pending),
            Some(_) => Ok(Deletion::Pending),
        }
    }

    /// Removes a pending instance if no engine is claiming it: it never ran, so there is nothing to cancel. Returns
    /// whether it did.
    async fn delete_unstarted(&self, id: &str) -> Result<bool, Error> {
        let persistence = &self.shared.persistence;
        let owner = format!("__jackdaw_delete__{}", uuid::Uuid::new_v4());
        if persistence.supports_leases() {
            let now = self.shared.clock.now();
            let until = super::clock::after(now, std::time::Duration::from_secs(30));
            if persistence
                .acquire_lease(id, &owner, now, until)
                .await?
                .owner
                != owner
            {
                return Ok(false);
            }
        }
        let still_pending = self
            .shared
            .load_journal(id)
            .await?
            .is_some_and(|journal| journal.status == JournalStatus::Pending);
        if still_pending {
            self.shared.remove_run(id).await?;
        } else if persistence.supports_leases() {
            // Not ours to remove: leave it on offer.
            persistence.yield_lease(id, &owner).await?;
        }
        Ok(still_pending)
    }

    /// Removes a finished instance (its journal, history and checkpoint) from the store.
    ///
    /// # Errors
    /// If the instance is still running, does not exist, or the store cannot delete it.
    pub async fn purge(&self, id: &str) -> Result<(), Error> {
        let Some(journal) = self.shared.load_journal(id).await? else {
            #[cfg(feature = "yaml")]
            if let Some(record) = self.yaml_record(id).await? {
                if record.outcome.is_none() || self.shared.instance(id).is_some() {
                    return Err(Error::invalid(format!(
                        "instance `{id}` is still running; cancel it or let it finish before purging it"
                    )));
                }
                self.shared.persistence.delete_instance(id).await?;
                return Ok(());
            }
            return Err(Error::NotFound(format!(
                "workflow instance `{id}` was not found"
            )));
        };
        if journal.status.is_active() || self.shared.instance(id).is_some() {
            return Err(Error::invalid(format!(
                "instance `{id}` is still running; cancel it or let it finish before purging it"
            )));
        }
        self.shared.remove_run(id).await
    }

    /// Purges every finished instance (Rust or YAML) whose last change is older than the engine's
    /// [`retention`](EngineBuilder::retention) period, and returns their ids. Running instances are never purged. The
    /// events published on the engine, which a YAML `listen` task that resumes after a restart reads, are kept for the
    /// same period, by day.
    /// Call it periodically (for example from a timer in your service).
    ///
    /// # Errors
    /// If the store cannot be read or written.
    pub async fn sweep(&self) -> Result<Vec<String>, Error> {
        let Some(retention) = self.shared.retention else {
            return Ok(Vec::new());
        };
        let now = self.shared.clock.now();
        let mut purged = Vec::new();
        for summary in self.shared.summaries().await? {
            let journal = &summary.journal;
            let old_enough = journal
                .updated_at
                .is_some_and(|at| super::clock::after(at, retention) <= now);
            if !journal.status.is_active() && old_enough {
                self.shared.persistence.delete_instance(&summary.id).await?;
                purged.push(summary.id);
            }
        }
        #[cfg(feature = "yaml")]
        {
            for id in self.yaml_ids().await? {
                if self.shared.instance(&id).is_some() {
                    continue;
                }
                let Some(record) = self.yaml_record(&id).await? else {
                    continue;
                };
                let old_enough = record
                    .info
                    .updated_at
                    .is_some_and(|at| super::clock::after(at, retention) <= now);
                if record.info.status != Status::Running && old_enough {
                    self.shared.persistence.delete_instance(&id).await?;
                    purged.push(id);
                }
            }
            // A resumed `listen` task reads the events published since it started, so they are kept as long as
            // finished instances are.
            if let Some(before) = chrono::Duration::from_std(retention)
                .ok()
                .and_then(|retention| now.checked_sub_signed(retention))
            {
                self.shared
                    .yaml
                    .legacy
                    .prune_emitted(before)
                    .await
                    .map_err(|e| Error::Engine(e.to_string()))?;
            }
        }
        Ok(purged)
    }

    /// Stops the engine: new work is refused, task steps that are running get up to `grace` (on the engine's clock) to
    /// finish and record their result, and then every instance is stopped *without* ending it, so the next process
    /// over the same store resumes it with [`recover`](Self::recover). Sleeps and waits are not waited for.
    pub async fn shutdown(&self, grace: std::time::Duration) {
        // Listeners first: they stop accepting, and the requests they are serving finish their workflows.
        #[cfg(any(feature = "http-listener", feature = "grpc-listener"))]
        {
            let listeners: Vec<_> = super::runtime::lock(&self.shared.listeners)
                .drain(..)
                .collect();
            for listener in listeners {
                listener.stop(grace).await;
            }
        }
        self.shared
            .shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let active = Arc::clone(&self.shared.active_tasks);
        let deadline = super::clock::after(self.shared.clock.now(), grace);
        let out_of_time = self.shared.clock.sleep_until(deadline);
        tokio::pin!(out_of_time);
        while active.count() > 0 {
            tokio::select! {
                () = active.changed() => {}
                () = &mut out_of_time => break,
            }
        }
        // Task steps count as in flight until their result is recorded, so nothing finished is lost here.
        let held = self.shared.abandon_all();
        if let Some(leasing) = &self.shared.leasing {
            self.shared.deregister_worker(&leasing.owner).await;
        }
        // Give the instances up, so that another engine takes them over now, not when their leases run out.
        for id in held {
            self.shared.yield_lease(&id).await;
        }
    }

    /// The address listener `name` is serving on: with port `0`, the port the OS assigned. `None` if there is no such
    /// listener, or it was stopped by [`shutdown`](Self::shutdown).
    #[cfg(any(feature = "http-listener", feature = "grpc-listener"))]
    #[cfg_attr(
        docsrs,
        doc(cfg(any(feature = "http-listener", feature = "grpc-listener")))
    )]
    #[must_use]
    pub fn listener_addr(&self, name: &str) -> Option<std::net::SocketAddr> {
        super::runtime::lock(&self.shared.listeners)
            .iter()
            .find(|listener| listener.name == name)
            .map(|listener| listener.addr)
    }

    /// Registers a YAML workflow that other YAML workflows run by name (`run: workflow:`), on a running engine. See
    /// [`EngineBuilder::yaml_workflow`].
    #[cfg(feature = "yaml")]
    #[cfg_attr(docsrs, doc(cfg(feature = "yaml")))]
    pub async fn register_yaml_workflow<I, O>(&self, workflow: &super::workflow::Workflow<I, O>) {
        let registered = self
            .shared
            .yaml
            .legacy
            .register_workflow(workflow.definition().clone())
            .await;
        if let Err(error) = registered {
            tracing::error!(%error, workflow = %workflow.definition().document.name, "the workflow was not registered");
        }
    }

    /// Cancels an instance running in this engine, and its child workflows.
    pub fn cancel(&self, id: &str) {
        self.shared.cancel(id);
    }

    /// What the offered runs of `workflow` need from workers: how many can be claimed now, how many a worker holds, and
    /// how many wait parked (see [`EngineBuilder::park_idle_after`]). `None` when the store cannot say.
    ///
    /// # Errors
    /// If the store cannot be read.
    pub async fn claim_summary(
        &self,
        workflow: &WorkflowId,
    ) -> Result<Option<crate::persistence::ClaimSummary>, Error> {
        let summary = self
            .shared
            .persistence
            .claim_summary(&[workflow.key()], self.shared.clock.now())
            .await?;
        Ok(summary.map(|found| {
            found
                .into_iter()
                .next()
                .unwrap_or_else(|| crate::persistence::ClaimSummary {
                    workflow: workflow.key(),
                    ready: 0,
                    held: 0,
                    parked: 0,
                    next_wake: None,
                })
        }))
    }

    /// The workers on this engine's store that renewed their record recently, and the workflows each registers. A
    /// worker is an engine running [`serve`](Self::serve).
    ///
    /// # Errors
    /// If the store cannot be read.
    pub async fn workers(&self) -> Result<Vec<super::WorkerInfo>, Error> {
        self.shared.live_workers().await
    }

    /// The task attempts that wait for a runner or are running (see `RemoteMode::Kubernetes`), oldest first.
    ///
    /// # Errors
    /// If the store cannot be read.
    pub async fn task_attempts(&self) -> Result<Vec<crate::persistence::TaskAttempt>, Error> {
        self.shared
            .persistence
            .list_task_attempts()
            .await
            .map_err(Error::Persistence)
    }

    /// Answers the attempt `id` with a failure: what a control plane does when whatever ran it is gone. The failure is
    /// retried by the step's retry policy if `retryable`. Returns whether this was the first answer.
    ///
    /// # Errors
    /// If the store cannot be written.
    pub async fn fail_task_attempt(
        &self,
        id: &str,
        message: &str,
        retryable: bool,
    ) -> Result<bool, Error> {
        let reply = super::remote::Reply::Failed {
            fault: super::error::Fault::runtime(message),
            retryable,
            next_retry_delay_ms: None,
        }
        .to_value()?;
        self.shared
            .persistence
            .finish_task_attempt(id, &reply)
            .await
            .map_err(Error::Persistence)
    }

    /// The workflows some live worker registers, with their input and signal schemas and how many workers register
    /// each, ordered by identity.
    ///
    /// # Errors
    /// If the store cannot be read.
    pub async fn workflow_catalog(&self) -> Result<Vec<super::WorkflowCatalogEntry>, Error> {
        Ok(super::registry::catalog(&self.shared.live_workers().await?))
    }

    /// Delivers a signal to instance `id` by name, with a JSON argument, without the workflow's Rust type: for a
    /// control plane or a client that only knows ids and names. A pending or running instance that another engine
    /// runs (or will run) gets the signal through the store, which must support leases.
    ///
    /// The argument is not checked here: the engine that runs the instance rejects one that does not match the signal.
    ///
    /// # Errors
    /// `Error::NotFound` if there is no such instance, `Error::Invalid` if it has ended, or a store failure.
    pub async fn signal_instance(
        &self,
        id: &str,
        name: &str,
        argument: Value,
    ) -> Result<(), Error> {
        if let Some(core) = self.shared.instance(id) {
            return core.deliver_signal(name, argument).await;
        }
        self.post_to_instance(
            id,
            super::runtime::Message::Signal {
                name: name.to_string(),
                argument,
            },
        )
        .await
    }

    /// Cancels instance `id` without the workflow's Rust type. Like [`signal_instance`](Self::signal_instance): an
    /// instance another engine runs (or will run) is cancelled through the store.
    ///
    /// # Errors
    /// `Error::NotFound` if there is no such instance, `Error::Invalid` if it has ended, or a store failure.
    pub async fn cancel_instance(&self, id: &str) -> Result<(), Error> {
        if self.shared.instance(id).is_some() {
            self.shared.cancel(id);
            return Ok(());
        }
        self.post_to_instance(id, super::runtime::Message::Cancel)
            .await
    }

    async fn post_to_instance(
        &self,
        id: &str,
        message: super::runtime::Message,
    ) -> Result<(), Error> {
        match self.status(id).await? {
            Status::Pending | Status::Running => {}
            ended @ (Status::Completed | Status::Faulted | Status::Cancelled) => {
                return Err(Error::invalid(format!(
                    "workflow instance `{id}` is not running (it is {ended:?})"
                )));
            }
        }
        let message = serde_json::to_value(message)
            .map_err(|e| Error::invalid(format!("the message could not be serialized: {e}")))?;
        Ok(self.shared.persistence.post_message(id, message).await?)
    }

    /// Runs one task through the same retry, timeout and fault handling a workflow step gets.
    ///
    /// # Errors
    /// The task's failure as an [`Error`].
    pub async fn run_task<T: TaskDef>(
        &self,
        task: T,
        input: T::In,
        options: TaskOptions,
    ) -> Result<T::Out, Error> {
        let value = serde_json::to_value(&input)
            .map_err(|e| Error::invalid(format!("the input could not be serialized: {e}")))?;
        let workflow = WorkflowId {
            namespace: "jackdaw".to_string(),
            name: "run-task".to_string(),
            version: "1".to_string(),
        };
        let core = InstanceCore::new(
            format!("task-{}", uuid::Uuid::new_v4()),
            workflow.clone(),
            super::workflow::ReplayMode::Strict,
            Arc::downgrade(&self.shared),
            Journal::new(workflow, Value::Null),
            None,
            true,
        );
        let timeout = options.timeout;
        let mut spec = core.spec(
            "call",
            task.task_name().to_string(),
            value,
            Location::caller(),
            StepExec::Task {
                target: task.target(),
                options,
            },
        );
        spec.timeout = timeout;
        let span = super::observe::engine_span("run task", task.task_name());
        let output = core.run_step(spec).instrument(span).await?;
        serde_json::from_value(output).map_err(|e| {
            Error::Faulted(super::error::Fault::validation(format!(
                "the task's output does not match its type: {e}"
            )))
        })
    }

    /// Runs the one task attempt that this process was started for, if it was, and says whether it did.
    ///
    /// A worker starts a child process for each branch of a fan-out (see [`RemoteMode`](super::RemoteMode)): the same
    /// program with `JACKDAW_TASK_ATTEMPT` set. [`serve`](Self::serve) does this first, so a program that serves needs
    /// nothing more. One that does not call `serve` has to call this before it does anything else, and end when it
    /// returns `true`.
    ///
    /// # Errors
    /// If the request on stdin cannot be read, or its task is not registered.
    #[cfg(target_family = "wasm")]
    #[allow(clippy::unused_async)]
    pub async fn run_task_if_requested(&self) -> Result<bool, Error> {
        Ok(false)
    }

    /// Runs the task attempt `id` from the store and records the answer: what a Pod made from a `WorkTask` does. The
    /// answer, a result or the task's failure, is written even when the task fails; the first answer for an attempt
    /// wins, so a duplicate runner changes nothing.
    ///
    /// # Errors
    /// If the attempt does not exist (it was given up on), its task is not registered, or the store fails.
    pub async fn run_task_attempt(&self, id: &str) -> Result<(), Error> {
        let attempt = self
            .shared
            .persistence
            .get_task_attempt(id)
            .await
            .map_err(Error::Persistence)?
            .ok_or_else(|| Error::invalid(format!("the task attempt `{id}` does not exist")))?;
        if attempt.reply.is_some() {
            return Ok(());
        }
        let task = self
            .shared
            .registry
            .tasks
            .get(attempt.task.as_str())
            .ok_or_else(|| {
                Error::invalid(format!("no task named `{}` is registered", attempt.task))
            })?
            .clone();
        let context = TaskContext::new(
            &attempt.instance_id,
            &attempt.task,
            attempt.attempt,
            attempt.idempotency_key,
        );
        let result = task.invoke(context, attempt.input, None).await;
        let reply = super::remote::Reply::of(result).to_value()?;
        self.shared
            .persistence
            .finish_task_attempt(id, &reply)
            .await
            .map_err(Error::Persistence)?;
        Ok(())
    }

    /// Runs the one task attempt that this process was started for, if it was, and says whether it did.
    ///
    /// See the other build of this method.
    ///
    /// # Errors
    /// If the request on stdin cannot be read, or its task is not registered.
    #[cfg(not(target_family = "wasm"))]
    pub async fn run_task_if_requested(&self) -> Result<bool, Error> {
        use tokio::io::AsyncReadExt;
        if std::env::var_os(super::remote::TASK_ENV).is_none() {
            return Ok(false);
        }
        // Not on stdin: the value names an attempt in the store.
        if let Ok(id) = std::env::var(super::remote::TASK_ENV)
            && id != "stdio"
        {
            self.run_task_attempt(&id).await?;
            return Ok(true);
        }
        let mut body = Vec::new();
        tokio::io::stdin()
            .read_to_end(&mut body)
            .await
            .map_err(|e| Error::invalid(format!("cannot read the task attempt from stdin: {e}")))?;
        let request: super::remote::Request = serde_json::from_slice(&body)
            .map_err(|e| Error::invalid(format!("the task attempt cannot be read: {e}")))?;
        let task = self
            .shared
            .registry
            .tasks
            .get(request.task.as_str())
            .ok_or_else(|| {
                Error::invalid(format!("no task named `{}` is registered", request.task))
            })?
            .clone();
        let context = TaskContext::new(
            &request.instance_id,
            &request.task,
            request.attempt,
            request.idempotency_key,
        );
        let result = task.invoke(context, request.input, None).await;
        println!("{}", super::remote::Reply::of(result).line()?);
        Ok(true)
    }

    /// Where the instance is in its life.
    ///
    /// # Errors
    /// If the instance is unknown to this engine and its store.
    pub async fn status(&self, id: &str) -> Result<Status, Error> {
        if let Some(core) = self.shared.instance(id) {
            return Ok(core.status().into());
        }
        if let Some(journal) = self.shared.load_journal(id).await? {
            return Ok(journal.status.into());
        }
        #[cfg(feature = "yaml")]
        if let Some(record) = self.yaml_record(id).await? {
            return Ok(record.info.status);
        }
        Err(Error::NotFound(format!(
            "workflow instance `{id}` was not found"
        )))
    }

    /// The events recorded for an instance.
    ///
    /// # Errors
    /// If the store cannot be read.
    pub async fn history(&self, id: &str) -> Result<Vec<Event>, Error> {
        let codec = self.shared.codec.as_deref();
        self.shared
            .persistence
            .get_events(id)
            .await?
            .into_iter()
            .map(|stored| {
                super::runtime::map_payloads(stored, |value| super::codec::decode(codec, value))
                    .map(Event::from_stored)
            })
            .collect()
    }

    /// Replays every stored instance this engine knows against its current code and reports the ones whose history
    /// no longer matches. Run it before deploying a change.
    ///
    /// # Errors
    /// If the store cannot be read.
    pub async fn replay_all(&self) -> Result<Vec<Divergence>, Error> {
        let mut divergences = Vec::new();
        for id in self.shared.indexed().await? {
            let span = super::observe::engine_span("replay", &id);
            let replayed = replay_instance(&self.shared, &id)
                .instrument(span.clone())
                .await?;
            if let Some(divergence) = replayed {
                super::observe::record_error(&span, "non_determinism", &divergence.to_string());
                super::observe::diverged(&divergence.workflow);
                divergences.push(divergence);
            }
        }
        Ok(divergences)
    }

    fn wrap<Out>(&self, launched: Launched) -> ExecutionHandle<Out> {
        ExecutionHandle {
            shared: Arc::clone(&self.shared),
            core: launched.core,
            _out: PhantomData,
        }
    }
}

/// A running (or finished) workflow instance. `.await` it for the result.
pub struct ExecutionHandle<Out> {
    shared: Arc<Shared>,
    core: Arc<InstanceCore>,
    _out: PhantomData<fn() -> Out>,
}

impl<Out> Clone for ExecutionHandle<Out> {
    /// Another handle to the same instance. Every clone can be awaited for the result.
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            core: Arc::clone(&self.core),
            _out: PhantomData,
        }
    }
}

impl<Out> fmt::Debug for ExecutionHandle<Out> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionHandle")
            .field("id", &self.core.id)
            .finish_non_exhaustive()
    }
}

impl<Out> ExecutionHandle<Out> {
    /// The instance id, for [`Engine::status`], [`Engine::history`] and [`Engine::resume`].
    #[must_use]
    pub fn id(&self) -> &str {
        &self.core.id
    }

    /// The same handle with the output as JSON, for keeping handles to different workflows in one collection.
    #[must_use]
    pub fn erase(self) -> ExecutionHandle<Value> {
        ExecutionHandle {
            shared: self.shared,
            core: self.core,
            _out: PhantomData,
        }
    }

    /// Fails for a handle to an instance another engine runs (see [`EngineBuilder::lease`]): `what` needs that engine.
    fn local(&self, what: &str) -> Result<(), Error> {
        match self.core.remote.get() {
            Some(owner) => Err(Error::invalid(format!(
                "instance `{}` runs on engine `{owner}`; {what} need the engine that runs it",
                self.core.id
            ))),
            None => Ok(()),
        }
    }

    /// A stream of this run's events from the beginning. Call it as often as you like.
    #[must_use]
    pub fn events(&self) -> EventStream {
        EventStream::new(Arc::clone(&self.core.log))
    }

    /// Stops the workflow. Awaiting it afterwards gives `Error::Cancelled`.
    ///
    /// # Errors
    /// Never, currently; reserved for engines that cancel remotely.
    pub async fn cancel(&self) -> Result<(), Error> {
        if self.core.remote.get().is_some() {
            let message = serde_json::to_value(super::runtime::Message::Cancel)
                .map_err(|e| Error::Engine(e.to_string()))?;
            return Ok(self
                .shared
                .persistence
                .post_message(&self.core.id, message)
                .await?);
        }
        self.core.request_cancel();
        self.shared.cancel(&self.core.id);
        Ok(())
    }

    /// Delivers a signal to the workflow.
    ///
    /// # Errors
    /// If the argument does not match the signal's type, or the workflow has no such signal.
    pub async fn signal<W, A: Serialize>(
        &self,
        signal: SignalRef<W, A>,
        argument: A,
    ) -> Result<(), Error> {
        let value = serde_json::to_value(argument).map_err(|e| {
            Error::invalid(format!("the signal argument could not be serialized: {e}"))
        })?;
        self.core.deliver_signal(signal.name, value).await
    }

    /// Sends an `#[update]` and returns the handler's answer. The update is recorded like a signal when the handler
    /// accepts it.
    ///
    /// # Errors
    /// `Error::Rejected` if the handler refuses the argument; otherwise as for [`signal`](Self::signal).
    pub async fn update<W, A: Serialize, R: DeserializeOwned>(
        &self,
        update: UpdateRef<W, A, R>,
        argument: A,
    ) -> Result<R, Error> {
        self.send_update(update, argument, None).await
    }

    /// Like [`update`](Self::update), but idempotent: sending the same `update_id` again returns the first result
    /// without running the handler again.
    ///
    /// # Errors
    /// As for [`update`](Self::update).
    pub async fn update_with_id<W, A: Serialize, R: DeserializeOwned>(
        &self,
        update: UpdateRef<W, A, R>,
        argument: A,
        update_id: impl Into<String>,
    ) -> Result<R, Error> {
        self.send_update(update, argument, Some(update_id.into()))
            .await
    }

    async fn send_update<W, A: Serialize, R: DeserializeOwned>(
        &self,
        update: UpdateRef<W, A, R>,
        argument: A,
        id: Option<String>,
    ) -> Result<R, Error> {
        self.local("updates")?;
        let value = serde_json::to_value(argument).map_err(|e| {
            Error::invalid(format!("the update argument could not be serialized: {e}"))
        })?;
        let result = self.core.deliver_update(update.name, value, id).await?;
        serde_json::from_value(result)
            .map_err(|e| Error::Engine(format!("the update result does not match its type: {e}")))
    }

    /// Reads the workflow's state through a `#[query]` method.
    ///
    /// # Errors
    /// If the workflow has no such query.
    pub async fn query<W, R: DeserializeOwned>(&self, query: QueryRef<W, R>) -> Result<R, Error> {
        self.local("queries")?;
        let value = self.core.query(query.name).await?;
        serde_json::from_value(value)
            .map_err(|e| Error::Engine(format!("the query result does not match its type: {e}")))
    }

    /// Sends an event that a `ctx.wait_for_event(name)` is waiting for (or will wait for).
    ///
    /// The event is stored with the instance before this returns, so it is not lost if the process stops before the
    /// workflow consumes it.
    ///
    /// # Errors
    /// If the payload cannot be serialized, the instance is not running, or the store cannot be written.
    pub async fn send_event(&self, name: &str, payload: impl Serialize) -> Result<(), Error> {
        let value = serde_json::to_value(payload)
            .map_err(|e| Error::invalid(format!("the event could not be serialized: {e}")))?;
        if self.core.remote.get().is_some() {
            let message = serde_json::to_value(super::runtime::Message::Event {
                name: name.to_string(),
                payload: value,
            })
            .map_err(|e| Error::Engine(e.to_string()))?;
            return Ok(self
                .shared
                .persistence
                .post_message(&self.core.id, message)
                .await?);
        }
        self.core.deliver_event(name, value).await
    }
}

impl<Out: DeserializeOwned + Send + 'static> IntoFuture for ExecutionHandle<Out> {
    type Output = Result<Out, Error>;
    type IntoFuture = BoxFuture<'static, Result<Out, Error>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let _engine = self.shared; // keep the engine alive while someone waits
            let value = self.core.outcome().await?;
            serde_json::from_value(value).map_err(|e| {
                Error::Faulted(super::error::Fault::validation(format!(
                    "the workflow's output does not match its type: {e}"
                )))
            })
        })
    }
}

/// What [`Engine::submit`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Submitted {
    /// The instance id: the one given, or the one generated.
    pub id: String,
    /// Whether the request was recorded now. `false`: the instance already existed.
    pub created: bool,
}

/// What [`Engine::recover`] did.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Recovery {
    /// Instances that were resumed.
    pub resumed: Vec<String>,
    /// Instances that were requested with [`Engine::submit`] and that this engine claimed and started.
    pub started: Vec<String>,
    /// Running instances this engine cannot resume, left untouched in the store.
    pub unrecoverable: Vec<Unrecoverable>,
}

/// A running instance [`Engine::recover`] could not resume.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Unrecoverable {
    /// The instance id.
    pub id: String,
    /// The workflow identity recorded for the instance.
    pub workflow: String,
    /// Why it was not resumed.
    pub reason: String,
}

/// One stored instance, as [`Engine::list`] reports it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct InstanceInfo {
    /// The instance id.
    pub id: String,
    /// The workflow it runs.
    pub workflow: WorkflowId,
    /// Where it is in its life.
    pub status: Status,
    /// When it started.
    pub started_at: Option<DateTime<Utc>>,
    /// When its journal last changed.
    pub updated_at: Option<DateTime<Utc>>,
    /// The instance that runs it as a child workflow.
    pub parent: Option<String>,
    /// The input it was first started with, for a Rust workflow.
    pub input: Option<Value>,
    /// The labels and annotations it was submitted with.
    pub metadata: RunMetadata,
    /// When [`Engine::delete`] was asked to remove it, while it is still being cancelled.
    pub deletion_requested_at: Option<DateTime<Utc>>,
}

/// A YAML instance as the YAML engine's stored events describe it.
#[cfg(feature = "yaml")]
struct YamlRecord {
    info: InstanceInfo,
    /// `namespace/name/version`, the key its definition is registered under.
    key: String,
    input: Value,
    /// How it ended, if it has.
    outcome: Option<Result<Value, Error>>,
}

/// Which instances [`Engine::list`] returns. The default lists every top-level instance.
#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    status: Option<Status>,
    workflow: Option<String>,
    started_after: Option<DateTime<Utc>>,
    started_before: Option<DateTime<Utc>>,
    include_children: bool,
    offset: usize,
    limit: Option<usize>,
    search: Option<String>,
    id_prefix: Option<String>,
    order: RunOrder,
    after: Option<String>,
}

impl ListFilter {
    /// Every top-level instance.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Only instances with this status.
    #[must_use]
    pub fn status(mut self, status: Status) -> Self {
        self.status = Some(status);
        self
    }

    /// Only instances of this workflow: `"namespace/name"` matches every version, `"namespace/name/version"` one.
    #[must_use]
    pub fn workflow(mut self, workflow: impl Into<String>) -> Self {
        self.workflow = Some(workflow.into());
        self
    }

    /// Only instances started after this time.
    #[must_use]
    pub fn started_after(mut self, time: DateTime<Utc>) -> Self {
        self.started_after = Some(time);
        self
    }

    /// Only instances started before this time.
    #[must_use]
    pub fn started_before(mut self, time: DateTime<Utc>) -> Self {
        self.started_before = Some(time);
        self
    }

    /// Also list child workflow instances.
    #[must_use]
    pub fn include_children(mut self, include: bool) -> Self {
        self.include_children = include;
        self
    }

    /// Only instances whose id contains this text, in any case.
    #[must_use]
    pub fn search(mut self, text: impl Into<String>) -> Self {
        self.search = Some(text.into());
        self
    }

    /// Only instances whose id starts with this text.
    #[must_use]
    pub fn id_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.id_prefix = Some(prefix.into());
        self
    }

    /// The order of [`Engine::page`]; oldest first unless set.
    #[must_use]
    pub fn order(mut self, order: RunOrder) -> Self {
        self.order = order;
        self
    }

    /// Continues an [`Engine::page`] from the [`next`](Page::next) of the page before, which must have had the same
    /// order.
    #[must_use]
    pub fn after(mut self, cursor: impl Into<String>) -> Self {
        self.after = Some(cursor.into());
        self
    }

    /// Skips the first `offset` matches of [`Engine::list`].
    #[must_use]
    pub fn offset(mut self, offset: usize) -> Self {
        self.offset = offset;
        self
    }

    /// Returns at most `limit` matches (for paging).
    #[must_use]
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// The filter as the store's run index understands it.
    fn query(&self) -> Result<RunQuery, Error> {
        let after = self
            .after
            .as_ref()
            .map(|cursor| {
                parse_cursor(cursor)
                    .ok_or_else(|| Error::invalid(format!("`{cursor}` is not a cursor")))
            })
            .transpose()?;
        Ok(RunQuery {
            status: self.status.map(|status| status.name().to_string()),
            workflow: self.workflow.clone(),
            search: self.search.clone(),
            id_prefix: self.id_prefix.clone(),
            started_after: self.started_after,
            started_before: self.started_before,
            order: self.order,
            after,
            limit: self.limit,
        })
    }

    fn matches(&self, info: &InstanceInfo) -> bool {
        let workflow_matches = self.workflow.as_ref().is_none_or(|wanted| {
            let name = format!("{}/{}", info.workflow.namespace, info.workflow.name);
            *wanted == name || *wanted == format!("{name}/{}", info.workflow.version)
        });
        (self.include_children || info.parent.is_none())
            && self.status.is_none_or(|status| status == info.status)
            && workflow_matches
            && self
                .search
                .as_ref()
                .is_none_or(|text| info.id.to_lowercase().contains(&text.to_lowercase()))
            && self
                .id_prefix
                .as_ref()
                .is_none_or(|prefix| info.id.starts_with(prefix.as_str()))
            && self
                .started_after
                .is_none_or(|after| info.started_at.is_some_and(|at| at > after))
            && self
                .started_before
                .is_none_or(|before| info.started_at.is_some_and(|at| at < before))
    }
}

/// Part of a list of instances (see [`Engine::page`]).
#[derive(Debug, Clone)]
pub struct Page {
    /// The instances, in the filter's order.
    pub items: Vec<InstanceInfo>,
    /// Where the next page starts, for [`ListFilter::after`]; `None` after the last one.
    pub next: Option<String>,
}

/// How many instances of one workflow version have one status (see [`Engine::count`]).
#[derive(Debug, Clone)]
pub struct RunCount {
    /// The workflow version.
    pub workflow: WorkflowId,
    /// The status.
    pub status: Status,
    /// The number of instances.
    pub count: u64,
}

/// Cuts `keys` (read with one more than `limit`) to the page, and returns the cursor of the next one.
fn next_cursor(keys: &mut Vec<RunKey>, limit: Option<usize>) -> Option<String> {
    let limit = limit?;
    if keys.len() <= limit {
        return None;
    }
    keys.truncate(limit);
    keys.last()
        .map(|key| format!("{}:{}", key.started_at.timestamp_micros(), key.instance_id))
}

fn parse_cursor(cursor: &str) -> Option<RunKey> {
    let (time, id) = cursor.split_once(':')?;
    Some(RunKey {
        instance_id: id.to_string(),
        started_at: DateTime::from_timestamp_micros(time.parse().ok()?)?,
    })
}

fn native_info(
    id: String,
    journal: Journal,
    deletion_requested_at: Option<DateTime<Utc>>,
) -> InstanceInfo {
    InstanceInfo {
        id,
        status: journal.status.into(),
        started_at: journal.created_at,
        updated_at: journal.updated_at,
        parent: journal.parent,
        deletion_requested_at,
        metadata: journal.meta,
        input: Some(journal.first_input.unwrap_or(journal.input)),
        workflow: journal.workflow,
    }
}

/// How [`Engine::execute_with`] starts an instance.
#[derive(Debug, Clone, Default)]
pub struct ExecuteOptions {
    id: Option<String>,
    timeout: Option<std::time::Duration>,
    /// Fail with `Error::Invalid` instead of returning an existing instance (used by schedules).
    pub(crate) create_only: bool,
}

impl ExecuteOptions {
    /// No id (a random one is used) and no deadline.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts the instance under this id; starting it again returns the existing instance.
    #[must_use]
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Fails instead of returning an existing instance with the same id.
    #[must_use]
    pub(crate) fn create_only(mut self) -> Self {
        self.create_only = true;
        self
    }

    /// Ends the instance with `Error::Timeout` if it is still running this long after it started. The deadline is
    /// stored with the instance, so it holds across restarts.
    #[must_use]
    pub fn timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// One instance in detail, from [`Engine::describe`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct InstanceDetails {
    /// The instance id.
    pub id: String,
    /// The workflow it runs.
    pub workflow: WorkflowId,
    /// Where it is in its life.
    pub status: Status,
    /// Which run it is on (see `continue_as_new`); the first run is 1.
    pub run: u32,
    /// How many steps the current run has recorded.
    pub steps: usize,
    /// Durable timers and step timeouts that have not fired yet.
    pub timers: Vec<PendingTimer>,
    /// Events sent to the instance that no `wait_for_event` has consumed yet.
    pub pending_events: usize,
    /// When it started.
    pub started_at: Option<DateTime<Utc>>,
    /// When its journal last changed.
    pub updated_at: Option<DateTime<Utc>>,
    /// The instance that runs it as a child workflow.
    pub parent: Option<String>,
    /// The input it was started with, for a Rust workflow (a YAML workflow's input is not kept here).
    pub input: Option<Value>,
    /// The input of its first run (`input` is that of the current one).
    pub submitted_input: Option<Value>,
    /// The labels and annotations it was submitted with.
    pub metadata: RunMetadata,
    /// When [`Engine::delete`] was asked to remove it, while it is still being cancelled.
    pub deletion_requested_at: Option<DateTime<Utc>>,
}

/// A durable deadline of an instance: a sleep (`sleep:<step>`), a step timeout (`timeout:<step>`) or the workflow's
/// own deadline (`workflow`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PendingTimer {
    /// What the deadline belongs to.
    pub key: String,
    /// When it fires.
    pub fires_at: DateTime<Utc>,
}

/// Does nothing. The YAML interpreter's task-by-task trace is now [`tracing`](https://docs.rs/tracing) events on the
/// `jackdaw::yaml` target (see the [events chapter](crate::guide::events) of the guide), which a subscriber shows or
/// filters like any other.
#[cfg(feature = "yaml")]
#[cfg_attr(docsrs, doc(cfg(feature = "yaml")))]
#[deprecated(
    since = "0.2.1",
    note = "the YAML trace is `tracing` events on the `jackdaw::yaml` target; enable that target in your subscriber"
)]
pub fn set_yaml_trace(_enabled: bool) {}
