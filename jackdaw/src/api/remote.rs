//! Tasks that run outside the worker's own process.
//!
//! The branches of a fan-out (`ctx.for_each`) are the work worth moving out of the worker: each can be heavy, each can
//! fail alone, and together they are what makes a run take long. Where a branch runs is not the workflow's business, so
//! it is chosen by the context the program runs in ([`RemoteMode`]):
//!
//! | Mode | A remote task runs in |
//! |---|---|
//! | [`InProcess`](RemoteMode::InProcess) | the worker, as an ordinary task |
//! | [`Subprocess`](RemoteMode::Subprocess) | a child process of the same program |
//! | [`Kubernetes`](RemoteMode::Kubernetes) | a Pod of its own, made by the operator from a `WorkTask` |
//!
//! The worker does everything that decides the outcome (retries, timeouts, the cache, the limits, the journal). Only the
//! call of the task's own code moves.
//!
//! # The protocol
//!
//! The child is the same program, started with [`TASK_ENV`] set (to `stdio`), and it finds the task by name in its own registry.
//! The parent writes one JSON [`Request`] to its stdin and reads one line `JACKDAW-TASK-RESULT <json>` from its stdout,
//! so that a program that logs to stdout does not corrupt the reply. A child that ends without a result is a retryable
//! failure of the attempt: the machine, not the task, failed.
//!
//! For [`Kubernetes`](RemoteMode::Kubernetes) the store is the channel: the worker records a
//! [`TaskAttempt`](crate::persistence::TaskAttempt) and waits for its `reply`. The operator makes a `WorkTask` and a Pod
//! of it, which runs the same program with [`TASK_ENV`] set to the attempt's id; that process reads the input from the
//! store, runs the task and writes the reply (see [`Engine::run_task_attempt`](crate::api::Engine::run_task_attempt)).
//! The first reply for an attempt wins. The worker removes the attempt when it has the reply, or when its step is
//! stopped, and the operator removes what ran it.
use super::error::{Error, Fault, TaskError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

/// Set in the environment of a process that is to run one task attempt (see [`Engine::run_task_if_requested`]): to
/// `stdio` when the attempt arrives on stdin, otherwise to the id of an attempt in the store.
///
/// [`Engine::run_task_if_requested`]: crate::api::Engine::run_task_if_requested
pub const TASK_ENV: &str = "JACKDAW_TASK_ATTEMPT";

/// Picks the [`RemoteMode`] when the program does not (`in-process`, `subprocess` or `kubernetes`).
pub const REMOTE_ENV: &str = "JACKDAW_REMOTE";

#[cfg(not(target_family = "wasm"))]
const RESULT_PREFIX: &str = "JACKDAW-TASK-RESULT ";

/// Where the branches of a fan-out run.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RemoteMode {
    /// In the worker, as ordinary tasks.
    InProcess,
    /// In a child process of this program, one for each attempt. `program` is the executable to start, this one when
    /// it is `None`; it is started with this program's arguments and must call [`Engine::serve`] or
    /// [`Engine::run_task_if_requested`], or it would run the whole program again.
    ///
    /// [`Engine::serve`]: crate::api::Engine::serve
    /// [`Engine::run_task_if_requested`]: crate::api::Engine::run_task_if_requested
    Subprocess {
        /// The program to start; the running one if `None`.
        program: Option<PathBuf>,
    },
    /// In a Pod of its own: the worker records the attempt in the store and waits for the answer, and the operator runs
    /// it. Needs a store that keeps task attempts (all the built-in ones but redb do) that the Pod can reach.
    Kubernetes,
}

impl RemoteMode {
    /// A child process of the running program.
    #[must_use]
    pub const fn subprocess() -> Self {
        Self::Subprocess { program: None }
    }

    /// Reads a mode from its name: `in-process` (or `local`), `subprocess` or `kubernetes`.
    ///
    /// # Errors
    /// `Error::Invalid` for any other name.
    pub fn parse(name: &str) -> Result<Self, Error> {
        match name.trim().to_ascii_lowercase().as_str() {
            "in-process" | "inprocess" | "local" => Ok(Self::InProcess),
            "subprocess" => Ok(Self::subprocess()),
            "kubernetes" => Ok(Self::Kubernetes),
            other => Err(Error::invalid(format!(
                "`{other}` is not a remote mode: use `in-process`, `subprocess` or `kubernetes` (in {REMOTE_ENV})"
            ))),
        }
    }

    /// The mode that [`REMOTE_ENV`] names, if it is set.
    ///
    /// # Errors
    /// `Error::Invalid` if it names no mode.
    pub fn from_env() -> Result<Option<Self>, Error> {
        match std::env::var(REMOTE_ENV) {
            Ok(name) if !name.trim().is_empty() => Self::parse(&name).map(Some),
            _ => Ok(None),
        }
    }
}

/// One attempt of a task, as the child receives it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Request {
    pub task: String,
    pub instance_id: String,
    pub attempt: u32,
    pub idempotency_key: String,
    pub input: Value,
}

/// What the child answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reply {
    Ok {
        value: Value,
    },
    Failed {
        fault: Fault,
        retryable: bool,
        next_retry_delay_ms: Option<u64>,
    },
}

impl Reply {
    pub(crate) fn of(result: Result<Value, TaskError>) -> Self {
        match result {
            Ok(value) => Self::Ok { value },
            Err(error) => Self::Failed {
                fault: *error.fault,
                retryable: error.retryable,
                next_retry_delay_ms: error
                    .next_retry_delay
                    .map(|delay| u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)),
            },
        }
    }

    fn into_result(self) -> Result<Value, TaskError> {
        match self {
            Self::Ok { value } => Ok(value),
            Self::Failed {
                fault,
                retryable,
                next_retry_delay_ms,
            } => Err(TaskError {
                fault: Box::new(fault),
                retryable,
                next_retry_delay: next_retry_delay_ms.map(Duration::from_millis),
            }),
        }
    }

    /// The line the child prints.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn line(&self) -> Result<String, Error> {
        let json = serde_json::to_string(self)
            .map_err(|e| Error::invalid(format!("the task's reply could not be written: {e}")))?;
        Ok(format!("{RESULT_PREFIX}{json}"))
    }
}

/// Runs the attempt in a child process and returns what it answers. Dropping the future kills the child.
#[cfg(not(target_family = "wasm"))]
pub(crate) async fn run_in_subprocess(
    program: Option<PathBuf>,
    request: Request,
) -> Result<Value, TaskError> {
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    let program = match program {
        Some(program) => program,
        None => std::env::current_exe().map_err(|e| {
            TaskError::non_retryable(format!("cannot find the program to run a task in: {e}"))
        })?,
    };
    let body = serde_json::to_vec(&request)
        .map_err(|e| TaskError::non_retryable(format!("the attempt could not be written: {e}")))?;
    let mut child = Command::new(&program)
        .args(std::env::args_os().skip(1))
        .env(TASK_ENV, "stdio")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            TaskError::retryable(format!(
                "cannot start {} for task `{}`: {e}",
                program.display(),
                request.task
            ))
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&body).await.map_err(|e| {
            TaskError::retryable(format!(
                "cannot send task `{}` its input: {e}",
                request.task
            ))
        })?;
        // Closing stdin tells the child that the input is complete.
        drop(stdin);
    }
    let output = child.wait_with_output().await.map_err(|e| {
        TaskError::retryable(format!("lost the process of task `{}`: {e}", request.task))
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let reply = stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(RESULT_PREFIX));
    match reply {
        Some(json) => serde_json::from_str::<Reply>(json)
            .map_err(|e| {
                TaskError::retryable(format!(
                    "the process of task `{}` sent a reply that cannot be read: {e}",
                    request.task
                ))
            })?
            .into_result(),
        None => Err(TaskError::retryable(format!(
            "the process of task `{}` ended with {} and no result",
            request.task, output.status
        ))),
    }
}

#[cfg(target_family = "wasm")]
pub(crate) async fn run_in_subprocess(
    _program: Option<PathBuf>,
    request: Request,
) -> Result<Value, TaskError> {
    Err(TaskError::non_retryable(format!(
        "task `{}` cannot run in a subprocess on this platform",
        request.task
    )))
}

/// The id of the attempt `attempt` of the step `seq` of an instance: a valid Kubernetes name, the same every time the
/// step is run again after a crash.
pub(crate) fn attempt_id(instance_id: &str, seq: usize, attempt: u32) -> String {
    let key = format!("{instance_id}/{seq}/{attempt}");
    let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, key.as_bytes());
    format!("wt-{}", id.simple())
}

/// Removes the attempt when the wait for it ends, however it ends: the step finished, or it was stopped (cancelled, or
/// timed out) and nobody wants the result any more. What runs it is removed when the operator sees it gone.
struct Forget {
    store: std::sync::Arc<dyn crate::persistence::PersistenceProvider>,
    id: String,
}

impl Drop for Forget {
    fn drop(&mut self) {
        let store = std::sync::Arc::clone(&self.store);
        let id = std::mem::take(&mut self.id);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = store.remove_task_attempt(&id).await {
                    tracing::warn!(%error, attempt = %id, "a task attempt could not be removed");
                }
            });
        }
    }
}

/// How often the worker looks for the answer of an attempt.
const ANSWER_POLL: Duration = Duration::from_millis(250);

/// Records the attempt, waits for its answer and returns it. Dropping the future removes the attempt.
pub(crate) async fn run_in_kubernetes(
    store: std::sync::Arc<dyn crate::persistence::PersistenceProvider>,
    attempt: crate::persistence::TaskAttempt,
) -> Result<Value, TaskError> {
    let lost = |error: crate::persistence::Error| {
        TaskError::retryable(format!("the store failed while a task ran: {error}"))
    };
    store.enqueue_task_attempt(&attempt).await.map_err(lost)?;
    let _forget = Forget {
        store: std::sync::Arc::clone(&store),
        id: attempt.id.clone(),
    };
    loop {
        match store.get_task_attempt(&attempt.id).await.map_err(lost)? {
            Some(found) => {
                if let Some(reply) = found.reply {
                    let reply: Reply = serde_json::from_value(reply).map_err(|e| {
                        TaskError::retryable(format!(
                            "the answer of task `{}` cannot be read: {e}",
                            attempt.task
                        ))
                    })?;
                    return reply.into_result();
                }
            }
            // Removed by someone else: it was given up on.
            None => {
                return Err(TaskError::retryable(format!(
                    "the attempt of task `{}` was removed before it was answered",
                    attempt.task
                )));
            }
        }
        tokio::time::sleep(ANSWER_POLL).await;
    }
}

impl Reply {
    /// The reply as stored.
    pub(crate) fn to_value(&self) -> Result<Value, Error> {
        serde_json::to_value(self)
            .map_err(|e| Error::invalid(format!("the task's reply could not be written: {e}")))
    }
}
