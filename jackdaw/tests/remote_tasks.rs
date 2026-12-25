//! Tasks that leave the worker's process: the branches of a fan-out run in a child process of the same program.
//!
//! The test is its own child: it has no libtest harness, and its `main` first asks the engine whether this process was
//! started to run one task attempt (`Engine::run_task_if_requested`), as a worker's `serve` does.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use jackdaw::PersistenceProvider;
use jackdaw::api::{RemoteMode, WorkflowId};
use jackdaw::prelude::*;
use jackdaw::providers::persistence::InMemoryPersistence;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// The number of the process that ran this call, with the item.
#[task]
async fn where_am_i(n: u32) -> Result<(u32, u32), TaskError> {
    Ok((n, std::process::id()))
}

/// Fails twice, then works: the attempt number reaches the task in its process.
#[task]
async fn works_on_the_third_try(ctx: TaskContext, _: ()) -> Result<u32, TaskError> {
    if ctx.attempt() < 3 {
        return Err(TaskError::retryable(format!("attempt {}", ctx.attempt())));
    }
    Ok(ctx.attempt())
}

/// Kills its process on the first attempt: the machine fails, not the task.
#[task]
async fn dies_once(ctx: TaskContext, _: ()) -> Result<u32, TaskError> {
    if ctx.attempt() == 1 {
        std::process::exit(7);
    }
    Ok(ctx.attempt())
}

#[task]
async fn refuses(_: ()) -> Result<u32, TaskError> {
    Err(TaskError::non_retryable("not today"))
}

/// Writes a file after a second, if nobody stops it.
#[task]
async fn slow_marker(path: String) -> Result<(), TaskError> {
    tokio::time::sleep(Duration::from_secs(1)).await;
    std::fs::write(path, "finished").map_err(TaskError::non_retryable)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct Fan {
    items: u32,
    local: bool,
}

#[workflow(namespace = "remote", name = "fan", version = "1")]
struct FanOut;

#[workflow_methods]
impl FanOut {
    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>, fan: Fan) -> WorkflowResult<Vec<(u32, u32)>> {
        let items: Vec<u32> = (0..fan.items).collect();
        let each = ctx.for_each(&items, WhereAmI).concurrency(3);
        Ok(if fan.local {
            each.local().await?
        } else {
            each.await?
        })
    }
}

#[workflow(namespace = "remote", name = "single", version = "1")]
struct Single;

#[workflow_methods]
impl Single {
    /// One call of each task. `mode` names the one to run.
    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>, mode: String) -> WorkflowResult<String> {
        let retry = Retry::constant(Duration::from_millis(10)).max_attempts(4);
        Ok(match mode.as_str() {
            "third" => format!(
                "{}",
                ctx.call(WorksOnTheThirdTry, ())
                    .remote()
                    .retry(retry)
                    .await?
            ),
            "dies" => format!("{}", ctx.call(DiesOnce, ()).remote().retry(retry).await?),
            "refuses" => format!("{}", ctx.call(Refuses, ()).remote().retry(retry).await?),
            "plain" => {
                // Not a fan-out and not marked: it stays in the worker even though the engine runs remote tasks.
                let (_, pid) = ctx.call(WhereAmI, 0_u32).await?;
                pid.to_string()
            }
            path => {
                ctx.call(SlowMarker, path.to_string())
                    .remote()
                    .timeout(Duration::from_millis(200))
                    .await?;
                "finished".to_string()
            }
        })
    }
}

fn engine(mode: Option<RemoteMode>) -> Engine {
    let builder = Engine::builder()
        .task(WhereAmI)
        .task(WorksOnTheThirdTry)
        .task(DiesOnce)
        .task(Refuses)
        .task(SlowMarker)
        .workflow::<FanOut>()
        .workflow::<Single>();
    match mode {
        Some(mode) => builder.remote_mode(mode),
        None => builder,
    }
    .build()
    .unwrap()
}

async fn fan(mode: Option<RemoteMode>, items: u32, local: bool) -> Vec<(u32, u32)> {
    let engine = engine(mode);
    engine
        .execute(FanOut::run, Fan { items, local })
        .await
        .unwrap()
        .await
        .unwrap()
}

async fn single(mode: String) -> Result<String, Error> {
    engine(Some(RemoteMode::subprocess()))
        .execute(Single::run, mode)
        .await?
        .await
}

/// An engine whose remote tasks go through the store, and a stand-in for the Pods: it answers every attempt that it
/// finds, as `Engine::run_task_attempt` does in a Pod, and notes the ids it saw.
struct Cluster {
    engine: Engine,
    store: Arc<dyn PersistenceProvider>,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
    runner: Option<tokio::task::JoinHandle<()>>,
}

impl Cluster {
    fn new(with_runner: bool) -> Self {
        let store: Arc<dyn PersistenceProvider> = Arc::new(InMemoryPersistence::new());
        let engine = Engine::builder()
            .persistence(Arc::clone(&store))
            .task(WhereAmI)
            .task(WorksOnTheThirdTry)
            .task(DiesOnce)
            .task(Refuses)
            .task(SlowMarker)
            .workflow::<FanOut>()
            .workflow::<Single>()
            .remote_mode(RemoteMode::Kubernetes)
            .build()
            .unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let runner = with_runner.then(|| {
            let (engine, store, seen) = (engine.clone(), Arc::clone(&store), Arc::clone(&seen));
            tokio::spawn(async move {
                loop {
                    for attempt in store.list_task_attempts().await.unwrap() {
                        if attempt.reply.is_none() {
                            let first = {
                                let mut seen = seen.lock().unwrap();
                                let first = !seen.contains(&attempt.id);
                                if first {
                                    seen.push(attempt.id.clone());
                                }
                                first
                            };
                            if first {
                                let engine = engine.clone();
                                tokio::spawn(async move {
                                    engine.run_task_attempt(&attempt.id).await.ok();
                                });
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
        });
        Self {
            engine,
            store,
            seen,
            runner,
        }
    }

    fn seen(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        if let Some(runner) = &self.runner {
            runner.abort();
        }
    }
}

type Case = (&'static str, Pin<Box<dyn Future<Output = ()>>>);

fn cases() -> Vec<Case> {
    let here = std::process::id();
    vec![
        (
            "the branches of a fan-out run in processes of their own",
            Box::pin(async move {
                let ran = fan(Some(RemoteMode::subprocess()), 4, false).await;
                assert_eq!(
                    ran.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
                    [0, 1, 2, 3]
                );
                assert!(ran.iter().all(|(_, pid)| *pid != here), "{ran:?}");
                let mut pids: Vec<u32> = ran.iter().map(|(_, pid)| *pid).collect();
                pids.sort_unstable();
                pids.dedup();
                assert_eq!(pids.len(), 4, "one process for each attempt: {ran:?}");
            }),
        ),
        (
            "an engine that is not told otherwise keeps them in its process",
            Box::pin(async move {
                let ran = fan(None, 3, false).await;
                assert!(ran.iter().all(|(_, pid)| *pid == here), "{ran:?}");
            }),
        ),
        (
            "the fan-out can be kept in the worker with `local`",
            Box::pin(async move {
                let ran = fan(Some(RemoteMode::subprocess()), 3, true).await;
                assert!(ran.iter().all(|(_, pid)| *pid == here), "{ran:?}");
            }),
        ),
        (
            "a single call stays in the worker unless it is marked remote",
            Box::pin(async move {
                let pid = single("plain".to_string()).await.unwrap();
                assert_eq!(pid, here.to_string());
            }),
        ),
        (
            "the retry policy, and the attempt number, work across the process boundary",
            Box::pin(async move {
                assert_eq!(single("third".to_string()).await.unwrap(), "3");
            }),
        ),
        (
            "a process that dies is a failed attempt that is retried",
            Box::pin(async move {
                assert_eq!(single("dies".to_string()).await.unwrap(), "2");
            }),
        ),
        (
            "a task that refuses fails the step with its own message, and is not retried",
            Box::pin(async move {
                let error = single("refuses".to_string()).await.unwrap_err();
                assert!(error.to_string().contains("not today"), "{error}");
            }),
        ),
        (
            "a step that times out stops its process",
            Box::pin(async move {
                let path = std::env::temp_dir().join(format!("jackdaw-remote-{here}"));
                std::fs::remove_file(&path).ok();
                let error = single(path.display().to_string()).await.unwrap_err();
                assert!(
                    error.to_string().to_lowercase().contains("timed out")
                        || error.to_string().to_lowercase().contains("timeout"),
                    "{error}"
                );
                tokio::time::sleep(Duration::from_millis(1500)).await;
                assert!(!path.exists(), "the process went on after the step ended");
            }),
        ),
        (
            "in Kubernetes the branches of a fan-out are attempts in the store, answered by whatever runs them",
            Box::pin(async move {
                let cluster = Cluster::new(true);
                let ran: Vec<(u32, u32)> = cluster
                    .engine
                    .execute(
                        FanOut::run,
                        Fan {
                            items: 4,
                            local: false,
                        },
                    )
                    .await
                    .unwrap()
                    .await
                    .unwrap();
                assert_eq!(
                    ran.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
                    [0, 1, 2, 3]
                );
                assert_eq!(cluster.seen(), 4, "one attempt for each branch");
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert!(
                    cluster.store.list_task_attempts().await.unwrap().is_empty(),
                    "the attempts are removed once they are answered"
                );
            }),
        ),
        (
            "in Kubernetes every retry is an attempt of its own, and the task's failure comes back",
            Box::pin(async move {
                let cluster = Cluster::new(true);
                let third = cluster
                    .engine
                    .execute(Single::run, "third".to_string())
                    .await
                    .unwrap()
                    .await
                    .unwrap();
                assert_eq!(third, "3");
                assert_eq!(cluster.seen(), 3, "three attempts");
                let refused = cluster
                    .engine
                    .execute(Single::run, "refuses".to_string())
                    .await
                    .unwrap()
                    .await
                    .unwrap_err();
                assert!(refused.to_string().contains("not today"), "{refused}");
            }),
        ),
        (
            "in Kubernetes a step that times out takes its attempt out of the store",
            Box::pin(async move {
                // Nothing answers.
                let cluster = Cluster::new(false);
                let error = cluster
                    .engine
                    .execute(Single::run, "unused".to_string())
                    .await
                    .unwrap()
                    .await
                    .unwrap_err();
                let message = error.to_string().to_lowercase();
                assert!(
                    message.contains("timed out") || message.contains("timeout"),
                    "{error}"
                );
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(
                    cluster.store.list_task_attempts().await.unwrap().is_empty(),
                    "the attempt stays after the step gave up"
                );
            }),
        ),
        (
            "a worker that serves runs runs its fan-outs in processes of their own",
            Box::pin(async move {
                let store: Arc<dyn PersistenceProvider> = Arc::new(InMemoryPersistence::new());
                let build = |id: &str| {
                    Engine::builder()
                        .persistence(Arc::clone(&store))
                        .engine_id(id)
                        .lease(Duration::from_secs(30))
                        .poll_interval(Duration::from_millis(50))
                        .task(WhereAmI)
                        .workflow::<FanOut>()
                        .build()
                        .unwrap()
                };
                let worker = build("worker");
                let control = Engine::builder()
                    .persistence(Arc::clone(&store))
                    .engine_id("control")
                    .lease(Duration::from_secs(30))
                    .poll_interval(Duration::from_millis(50))
                    .task(WhereAmI)
                    .workflow::<FanOut>()
                    .build()
                    .unwrap();
                let serving = tokio::spawn({
                    let worker = worker.clone();
                    async move { worker.serve().await }
                });
                let id = control
                    .submit(
                        &WorkflowId::of::<FanOut>(),
                        Some("fan-1"),
                        Fan {
                            items: 2,
                            local: false,
                        },
                    )
                    .await
                    .unwrap()
                    .id;
                let ran: Vec<(u32, u32)> = loop {
                    if control.status(&id).await.ok() == Some(Status::Completed) {
                        let handle: ExecutionHandle<Vec<(u32, u32)>> =
                            worker.handle::<FanOut>(&id).await.unwrap();
                        break handle.await.unwrap();
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                };
                assert!(ran.iter().all(|(_, pid)| *pid != here), "{ran:?}");
                worker.shutdown(Duration::from_secs(5)).await;
                serving.abort();
            }),
        ),
    ]
}

#[tokio::main]
async fn main() {
    // Started for one attempt of a task? Then that is all this process does.
    if engine(None).run_task_if_requested().await.unwrap() {
        return;
    }
    let mut failed = 0;
    for (name, case) in cases() {
        let outcome = tokio::time::timeout(Duration::from_secs(60), case).await;
        match outcome {
            Ok(()) => println!("test {name} ... ok"),
            Err(_) => {
                println!("test {name} ... FAILED (timed out)");
                failed += 1;
            }
        }
    }
    std::process::exit(i32::from(failed > 0));
}
