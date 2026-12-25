//! A control plane submits work, and workers on the same store claim and run it.
use super::support::*;
use jackdaw::api::{ListFilter, RunOrder, Status, WorkflowId};
use jackdaw::persistence::{IndexedRun, RunQuery};
use jackdaw::providers::persistence::InMemoryPersistence;
use jackdaw::{ExecutionHandle, PersistenceProvider};
use std::time::Duration;

const POLL: Duration = Duration::from_millis(20);

/// A task that counts how often it really ran.
struct Work(Counter);

#[tasks]
impl Work {
    #[task(name = "serve.echo")]
    pub async fn echo(self: Arc<Self>, n: u32) -> Result<u32, TaskError> {
        self.0.hit();
        Ok(n)
    }

    #[task(name = "serve.slow")]
    pub async fn slow(self: Arc<Self>, n: u32) -> Result<u32, TaskError> {
        tokio::time::sleep(Duration::from_millis(600)).await;
        Ok(n)
    }
}

#[workflow(namespace = "serve", name = "echo", version = "1")]
struct Echo;

#[workflow_methods]
impl Echo {
    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>, n: u32) -> WorkflowResult<u32> {
        Ok(ctx.call(Work::echo, n).await?)
    }
}

/// Sleeps on a durable timer.
#[workflow(namespace = "serve", name = "napper", version = "1")]
struct Napper;

#[workflow_methods]
impl Napper {
    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>, _: ()) -> WorkflowResult<String> {
        ctx.sleep(Duration::from_millis(1500)).await?;
        Ok("awake".to_string())
    }
}

/// Runs one task that takes a while.
#[workflow(namespace = "serve", name = "slow", version = "1")]
struct Slow;

#[workflow_methods]
impl Slow {
    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>, n: u32) -> WorkflowResult<u32> {
        Ok(ctx.call(Work::slow, n).await?)
    }
}

/// Waits for a signal, so that it is still running when its engine stops.
#[workflow(namespace = "serve", name = "waiter", version = "1")]
struct Waiter {
    done: bool,
}

#[workflow_methods]
impl Waiter {
    #[init]
    fn new(_ctx: &WorkflowContextView) -> Self {
        Self { done: false }
    }

    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>, _: ()) -> WorkflowResult<String> {
        ctx.wait_condition(|waiter| waiter.done).await?;
        Ok("done".to_string())
    }

    #[signal]
    fn finish(&mut self, _ctx: &mut SyncWorkflowContext<Self>, _: ()) {
        self.done = true;
    }
}

fn store() -> Arc<dyn PersistenceProvider> {
    Arc::new(InMemoryPersistence::new())
}

/// An engine on the shared `store` with leases, and the `Echo` and `Waiter` workflows when `runs` is set.
fn engine(store: &Arc<dyn PersistenceProvider>, id: &str, runs: bool, counter: &Counter) -> Engine {
    let builder = Engine::builder()
        .persistence(Arc::clone(store))
        .engine_id(id)
        .lease(Duration::from_secs(60))
        .poll_interval(POLL);
    let builder = if runs {
        builder
            .tasks(Work(counter.clone()))
            .workflow::<Echo>()
            .workflow::<Waiter>()
            .workflow::<Napper>()
            .workflow::<Slow>()
    } else {
        builder
    };
    builder.build().unwrap()
}

fn serve(engine: &Engine) {
    let engine = engine.clone();
    tokio::spawn(async move { engine.serve().await });
}

async fn until<F: std::future::Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    for _ in 0..250 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("gave up waiting until {what}");
}

async fn status_is(engine: &Engine, id: &str, wanted: Status) -> bool {
    engine.status(id).await.is_ok_and(|status| status == wanted)
}

#[tokio::test]
async fn submit_records_a_pending_instance_without_running_it() -> TestResult {
    let store = store();
    let control = engine(&store, "control", false, &Counter::default());
    let echo = WorkflowId::of::<Echo>();

    let submitted = control.submit(&echo, Some("order-1"), 7_u32).await?;

    assert_eq!(submitted.id, "order-1");
    assert!(submitted.created);
    assert_eq!(control.status("order-1").await?, Status::Pending);
    Ok(())
}

#[tokio::test]
async fn submitting_an_existing_id_changes_nothing_and_a_different_workflow_is_refused()
-> TestResult {
    let store = store();
    let control = engine(&store, "control", false, &Counter::default());
    let echo = WorkflowId::of::<Echo>();
    control.submit(&echo, Some("order-1"), 7_u32).await?;

    let again = control.submit(&echo, Some("order-1"), 8_u32).await?;
    assert!(!again.created);

    let other = control
        .submit(&WorkflowId::of::<Waiter>(), Some("order-1"), ())
        .await;
    assert!(other.is_err(), "an id belongs to one workflow");
    Ok(())
}

#[tokio::test]
async fn a_worker_serving_the_store_claims_and_completes_a_submitted_instance() -> TestResult {
    let store = store();
    let counter = Counter::default();
    let control = engine(&store, "control", false, &counter);
    let worker = engine(&store, "worker-1", true, &counter);
    serve(&worker);

    control
        .submit(&WorkflowId::of::<Echo>(), Some("order-1"), 7_u32)
        .await?;

    until("the instance completes", || {
        status_is(&control, "order-1", Status::Completed)
    })
    .await;
    assert_eq!(counter.get(), 1, "the task ran once");
    let handle: ExecutionHandle<u32> = worker.handle::<Echo>("order-1").await?;
    assert_eq!(handle.await?, 7);
    Ok(())
}

#[tokio::test]
async fn of_two_workers_exactly_one_runs_each_instance() -> TestResult {
    let store = store();
    let counter = Counter::default();
    let control = engine(&store, "control", false, &counter);
    let workers = [
        engine(&store, "worker-1", true, &counter),
        engine(&store, "worker-2", true, &counter),
    ];
    for worker in &workers {
        serve(worker);
    }

    for n in 0..8_u32 {
        control
            .submit(&WorkflowId::of::<Echo>(), Some(&format!("order-{n}")), n)
            .await?;
    }

    for n in 0..8 {
        let id = format!("order-{n}");
        until("every instance completes", || {
            status_is(&control, &id, Status::Completed)
        })
        .await;
    }
    assert_eq!(counter.get(), 8, "every task ran once, not once per worker");
    Ok(())
}

#[tokio::test]
async fn a_worker_without_the_workflow_leaves_the_instance_pending() -> TestResult {
    let store = store();
    let control = engine(&store, "control", false, &Counter::default());
    let bystander = engine(&store, "bystander", false, &Counter::default());
    serve(&bystander);

    control
        .submit(&WorkflowId::of::<Echo>(), Some("order-1"), 7_u32)
        .await?;
    tokio::time::sleep(POLL * 8).await;

    assert_eq!(control.status("order-1").await?, Status::Pending);

    // A worker that does register it picks it up afterwards.
    let worker = engine(&store, "worker-1", true, &Counter::default());
    serve(&worker);
    until("it completes", || {
        status_is(&control, "order-1", Status::Completed)
    })
    .await;
    Ok(())
}

#[tokio::test]
async fn shutting_down_hands_a_running_instance_over_without_waiting_for_its_lease() -> TestResult {
    let store = store();
    let counter = Counter::default();
    let control = engine(&store, "control", false, &counter);
    let first = engine(&store, "worker-1", true, &counter);
    serve(&first);

    control
        .submit(&WorkflowId::of::<Waiter>(), Some("wait-1"), ())
        .await?;
    until("the instance runs", || {
        status_is(&control, "wait-1", Status::Running)
    })
    .await;

    first.shutdown(Duration::from_millis(100)).await;

    // The lease lasts a minute; the second engine takes the instance over now because the first released it.
    let second = engine(&store, "worker-2", true, &counter);
    let recovery = second.recover().await?;
    assert_eq!(recovery.resumed, vec!["wait-1".to_string()]);

    let handle: ExecutionHandle<String> = second.handle::<Waiter>("wait-1").await?;
    handle.signal(Waiter::finish, ()).await?;
    assert_eq!(handle.await?, "done");
    Ok(())
}

#[tokio::test]
async fn serve_needs_a_lease() -> TestResult {
    let engine = Engine::builder().build()?;
    let error = engine.serve().await.unwrap_err();
    assert!(error.to_string().contains("lease"), "{error}");
    Ok(())
}

/// A worker that parks an instance after it has done nothing for a tenth of a second.
fn parking_worker(store: &Arc<dyn PersistenceProvider>, id: &str) -> Engine {
    Engine::builder()
        .persistence(Arc::clone(store))
        .engine_id(id)
        .lease(Duration::from_secs(60))
        .poll_interval(POLL)
        .park_idle_after(Duration::from_millis(100))
        .tasks(Work(Counter::default()))
        .workflow::<Echo>()
        .workflow::<Waiter>()
        .workflow::<Napper>()
        .workflow::<Slow>()
        .build()
        .unwrap()
}

async fn needs_of(
    store: &Arc<dyn PersistenceProvider>,
    workflow: WorkflowId,
) -> Option<jackdaw::persistence::ClaimSummary> {
    store
        .claim_summary(&[workflow.key()], chrono::Utc::now())
        .await
        .unwrap()
        .and_then(|found| found.into_iter().next())
}

async fn is_parked(store: &Arc<dyn PersistenceProvider>, workflow: WorkflowId) -> bool {
    needs_of(store, workflow)
        .await
        .is_some_and(|needs| needs.parked == 1 && needs.held == 0)
}

#[tokio::test]
async fn an_instance_waiting_for_a_signal_is_parked_and_the_signal_wakes_it() -> TestResult {
    let store = store();
    let control = engine(&store, "control", false, &Counter::default());
    let worker = parking_worker(&store, "worker-1");
    serve(&worker);
    control
        .submit(&WorkflowId::of::<Waiter>(), Some("wait-1"), ())
        .await?;

    until("the instance is parked", || {
        is_parked(&store, WorkflowId::of::<Waiter>())
    })
    .await;
    let needs = needs_of(&store, WorkflowId::of::<Waiter>()).await.unwrap();
    assert_eq!(needs.next_wake, None, "a signal has no time");
    assert_eq!(control.status("wait-1").await?, Status::Running);

    control
        .signal_instance("wait-1", "finish", serde_json::json!(null))
        .await?;
    until("the signal wakes it and it completes", || {
        status_is(&control, "wait-1", Status::Completed)
    })
    .await;
    Ok(())
}

#[tokio::test]
async fn an_instance_waiting_for_a_timer_is_parked_until_the_timer_is_due() -> TestResult {
    let store = store();
    let control = engine(&store, "control", false, &Counter::default());
    let worker = parking_worker(&store, "worker-1");
    serve(&worker);
    let started = chrono::Utc::now();
    control
        .submit(&WorkflowId::of::<Napper>(), Some("nap-1"), ())
        .await?;

    until("the instance is parked", || {
        is_parked(&store, WorkflowId::of::<Napper>())
    })
    .await;
    let wake = needs_of(&store, WorkflowId::of::<Napper>())
        .await
        .unwrap()
        .next_wake
        .unwrap();
    assert!(wake > started, "the wake time is the timer's");
    assert_eq!(control.status("nap-1").await?, Status::Running);

    until("the timer wakes it and it completes", || {
        status_is(&control, "nap-1", Status::Completed)
    })
    .await;
    assert!(
        chrono::Utc::now() >= wake,
        "it did not finish before the timer was due"
    );
    Ok(())
}

#[tokio::test]
async fn a_parked_instance_is_woken_by_a_worker_that_starts_later() -> TestResult {
    let store = store();
    let control = engine(&store, "control", false, &Counter::default());
    let first = parking_worker(&store, "worker-1");
    serve(&first);
    control
        .submit(&WorkflowId::of::<Waiter>(), Some("wait-1"), ())
        .await?;
    until("the instance is parked", || {
        is_parked(&store, WorkflowId::of::<Waiter>())
    })
    .await;

    // The only worker goes away. Nothing holds the instance, and the signal waits in the store.
    first.shutdown(Duration::from_millis(100)).await;
    control
        .signal_instance("wait-1", "finish", serde_json::json!(null))
        .await?;
    assert_eq!(control.status("wait-1").await?, Status::Running);

    let second = parking_worker(&store, "worker-2");
    serve(&second);
    until("the new worker finishes it", || {
        status_is(&control, "wait-1", Status::Completed)
    })
    .await;
    Ok(())
}

#[tokio::test]
async fn an_instance_with_a_task_in_flight_is_not_parked() -> TestResult {
    let store = store();
    let control = engine(&store, "control", false, &Counter::default());
    let worker = parking_worker(&store, "worker-1");
    serve(&worker);
    control
        .submit(&WorkflowId::of::<Slow>(), Some("slow-1"), 5_u32)
        .await?;

    // The task takes six times as long as the idle time: the instance is never parked while it runs.
    for _ in 0..25 {
        assert!(
            !is_parked(&store, WorkflowId::of::<Slow>()).await,
            "parked with a task in flight"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    until("it completes", || {
        status_is(&control, "slow-1", Status::Completed)
    })
    .await;
    Ok(())
}

#[tokio::test]
async fn a_worker_that_was_not_asked_to_park_holds_its_waiting_instances() -> TestResult {
    let store = store();
    let counter = Counter::default();
    let control = engine(&store, "control", false, &counter);
    let worker = engine(&store, "worker-1", true, &counter);
    serve(&worker);
    control
        .submit(&WorkflowId::of::<Waiter>(), Some("wait-1"), ())
        .await?;

    tokio::time::sleep(POLL * 20).await;
    let needs = needs_of(&store, WorkflowId::of::<Waiter>()).await.unwrap();
    assert_eq!((needs.parked, needs.held), (0, 1));
    Ok(())
}

/// The claim query on one store: offered instances with a free or expired lease, for the asked workflows only.
async fn claim_query_contract(store: &dyn PersistenceProvider) -> TestResult {
    use chrono::{Duration as Span, Utc};
    let now = Utc::now();
    let later = now + Span::seconds(60);
    let wanted = vec!["a/b/1".to_string()];

    store.offer("free", "a/b/1").await?;
    store.offer("other-workflow", "a/c/1").await?;
    store.offer("held", "a/b/1").await?;
    store.acquire_lease("held", "w1", now, later).await?;
    store.offer("done", "a/b/1").await?;
    store.acquire_lease("done", "w1", now, later).await?;
    store.release_lease("done", "w1").await?;

    let claimable = |at| store.list_claimable(at, &wanted, 10);
    assert_eq!(claimable(now).await?, Some(vec!["free".to_string()]));

    // Offering again changes neither the owner nor the expiry.
    store.offer("held", "a/b/1").await?;
    assert_eq!(claimable(now).await?, Some(vec!["free".to_string()]));

    // A lease that has run out can be claimed; a yielded one at once.
    assert_eq!(
        claimable(later).await?,
        Some(vec!["free".to_string(), "held".to_string()])
    );
    store.yield_lease("held", "w1").await?;
    assert_eq!(
        claimable(now).await?,
        Some(vec!["free".to_string(), "held".to_string()])
    );

    // Whoever yields must own the lease; the limit applies.
    store.acquire_lease("free", "w2", now, later).await?;
    store.yield_lease("free", "w1").await?;
    assert_eq!(claimable(now).await?, Some(vec!["held".to_string()]));
    assert_eq!(
        store
            .list_claimable(later, &wanted, 1)
            .await?
            .unwrap()
            .len(),
        1
    );
    assert_eq!(store.list_claimable(now, &[], 10).await?, Some(vec![]));
    Ok(())
}

#[tokio::test]
async fn the_in_memory_store_answers_the_claim_query() -> TestResult {
    claim_query_contract(&InMemoryPersistence::new()).await
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_sqlite_store_answers_the_claim_query() -> TestResult {
    let dir = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("claim.db").display()
    );
    let store = jackdaw::providers::persistence::SqlitePersistence::new(&url).await?;
    claim_query_contract(&store).await
}

/// Parking on one store: a parked instance is not claimable until its wake time, a message wakes it at once, and the
/// summary of the offers counts what each needs.
async fn parking_contract(store: &dyn PersistenceProvider) -> TestResult {
    use chrono::{Duration as Span, Utc};
    let now = Utc::now();
    let later = now + Span::seconds(60);
    let wake = now + Span::seconds(30);
    let wanted = vec!["a/b/1".to_string()];
    assert!(store.supports_parking());

    store.offer("ready", "a/b/1").await?;
    store.offer("held", "a/b/1").await?;
    store.acquire_lease("held", "w1", now, later).await?;
    store.offer("timer", "a/b/1").await?;
    store.acquire_lease("timer", "w1", now, later).await?;
    store.park("timer", "w1", Some(wake)).await?;
    store.offer("signal", "a/b/1").await?;
    store.acquire_lease("signal", "w1", now, later).await?;
    store.park("signal", "w1", None).await?;
    store.offer("elsewhere", "a/c/1").await?;

    // Only the ready one can be claimed now; the timer's instance can once it is due; the signal's never by time.
    let claimable = |at| store.list_claimable(at, &wanted, 10);
    assert_eq!(claimable(now).await?, Some(vec!["ready".to_string()]));
    assert_eq!(
        claimable(wake).await?,
        Some(vec!["ready".to_string(), "timer".to_string()])
    );
    // Years on, the parked-for-a-message one is still asleep; the others (a held lease runs out) can be claimed.
    let mut years_on = claimable(later + Span::days(3650)).await?.unwrap();
    years_on.sort();
    assert_eq!(years_on, ["held", "ready", "timer"]);

    // Nobody else can take a parked instance's lease before then.
    let taken = store.acquire_lease("timer", "w2", now, later).await?;
    assert_ne!(taken.owner, "w2");

    let summary = store.claim_summary(&wanted, now).await?.unwrap();
    assert_eq!(summary.len(), 1);
    let tally = &summary[0];
    assert_eq!(tally.workflow, "a/b/1");
    assert_eq!((tally.ready, tally.held, tally.parked), (1, 1, 2));
    assert_eq!(
        tally.next_wake.map(|at| at.timestamp()),
        Some(wake.timestamp())
    );

    // A message wakes the parked instance now. A held instance's lease is not touched.
    store
        .post_message("signal", serde_json::json!({"hello": 1}))
        .await?;
    store.post_message("held", serde_json::json!({})).await?;
    assert_eq!(
        claimable(now).await?,
        Some(vec!["ready".to_string(), "signal".to_string()])
    );
    let summary = store.claim_summary(&wanted, now).await?.unwrap();
    assert_eq!(
        (summary[0].ready, summary[0].held, summary[0].parked),
        (2, 1, 1)
    );
    // (The message for "held" is still in the store, waiting for the owner.)
    assert_eq!(store.claim_summary(&[], now).await?, Some(vec![]));

    // A message that arrived while the owner still held the lease is not stranded by the park that follows.
    store.offer("late", "a/b/1").await?;
    store.acquire_lease("late", "w1", now, later).await?;
    store.post_message("late", serde_json::json!({})).await?;
    store.park("late", "w1", Some(wake)).await?;
    assert!(claimable(now).await?.unwrap().contains(&"late".to_string()));

    // Parking is the owner's to do.
    store.acquire_lease("held", "w1", now, later).await?;
    store.park("held", "w2", Some(wake)).await?;
    let summary = store.claim_summary(&wanted, now).await?.unwrap();
    assert_eq!(summary[0].held, 1);
    Ok(())
}

/// Task attempts on one store: an attempt is recorded once, the first answer wins, and a removed attempt cannot be
/// answered.
async fn task_attempt_contract(store: &dyn PersistenceProvider) -> TestResult {
    use jackdaw::persistence::TaskAttempt;
    assert!(store.supports_task_attempts());
    let attempt = |id: &str, seconds: i64| TaskAttempt {
        id: id.to_string(),
        task: "process_shard".to_string(),
        workflow: "analytics/pipeline".to_string(),
        version: "1".to_string(),
        instance_id: "run-1".to_string(),
        attempt: 2,
        idempotency_key: "run-1/7".to_string(),
        input: serde_json::json!({"first": 10, "count": 5}),
        reply: None,
        created_at: chrono::DateTime::UNIX_EPOCH + chrono::Duration::seconds(seconds),
    };

    assert_eq!(store.get_task_attempt("a").await?, None);
    store.enqueue_task_attempt(&attempt("b", 20)).await?;
    store.enqueue_task_attempt(&attempt("a", 10)).await?;
    // Recording it again changes nothing, even with other contents.
    let mut again = attempt("a", 99);
    again.input = serde_json::json!("other");
    store.enqueue_task_attempt(&again).await?;

    let stored = store.get_task_attempt("a").await?.expect("recorded");
    assert_eq!(stored, attempt("a", 10));
    let ids: Vec<String> = store
        .list_task_attempts()
        .await?
        .into_iter()
        .map(|a| a.id)
        .collect();
    assert_eq!(ids, ["a", "b"], "oldest first");

    let first = serde_json::json!({"ok": {"value": 1}});
    let second = serde_json::json!({"ok": {"value": 2}});
    assert!(store.finish_task_attempt("a", &first).await?);
    assert!(
        !store.finish_task_attempt("a", &second).await?,
        "the first answer wins"
    );
    assert_eq!(
        store.get_task_attempt("a").await?.expect("kept").reply,
        Some(first)
    );

    store.remove_task_attempt("a").await?;
    store.remove_task_attempt("a").await?;
    assert_eq!(store.get_task_attempt("a").await?, None);
    assert!(
        !store.finish_task_attempt("a", &second).await?,
        "a removed attempt is not answered"
    );
    Ok(())
}

#[tokio::test]
async fn the_in_memory_store_keeps_task_attempts() -> TestResult {
    task_attempt_contract(&InMemoryPersistence::new()).await
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_sqlite_store_keeps_task_attempts() -> TestResult {
    let dir = tempfile::tempdir()?;
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("a.db").display());
    let store = jackdaw::providers::persistence::SqlitePersistence::new(&url).await?;
    task_attempt_contract(&store).await
}

#[tokio::test]
async fn the_in_memory_store_parks_instances() -> TestResult {
    parking_contract(&InMemoryPersistence::new()).await
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_sqlite_store_parks_instances() -> TestResult {
    let dir = tempfile::tempdir()?;
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("park.db").display());
    let store = jackdaw::providers::persistence::SqlitePersistence::new(&url).await?;
    parking_contract(&store).await
}

fn indexed() -> IndexedRun {
    IndexedRun {
        namespace: "serve".to_string(),
        name: "echo".to_string(),
        version: "1".to_string(),
        status: "pending".to_string(),
        started_at: chrono::Utc::now(),
    }
}

/// The run index on one store: filters, orders, places to continue from, and counts.
async fn run_index_contract(store: &dyn PersistenceProvider) -> TestResult {
    let at = |seconds: i64| chrono::DateTime::from_timestamp(1_700_000_000 + seconds, 0).unwrap();
    let run = |name: &str, version: &str, status: &str, seconds| IndexedRun {
        namespace: "shop".to_string(),
        name: name.to_string(),
        version: version.to_string(),
        status: status.to_string(),
        started_at: at(seconds),
    };
    store
        .record_change("c-Order", &run("order", "1", "running", 1))
        .await?;
    store
        .record_change("a-order", &run("order", "2", "completed", 2))
        .await?;
    // The same instant as the one before: the id decides.
    store
        .record_change("b_refund", &run("refund", "1", "completed", 2))
        .await?;
    // A later change updates the status and keeps the start.
    store
        .record_change("c-Order", &run("order", "1", "faulted", 99))
        .await?;

    let ids = |query: RunQuery| async move {
        let keys = store.query_runs(&query).await?.unwrap();
        Ok::<_, jackdaw::persistence::Error>(
            keys.into_iter().map(|k| k.instance_id).collect::<Vec<_>>(),
        )
    };
    let all = RunQuery::default;
    assert_eq!(ids(all()).await?, ["c-Order", "a-order", "b_refund"]);
    let newest = || RunQuery {
        order: RunOrder::NewestFirst,
        ..all()
    };
    assert_eq!(ids(newest()).await?, ["b_refund", "a-order", "c-Order"]);
    let by_id = || RunQuery {
        order: RunOrder::Id,
        ..all()
    };
    assert_eq!(ids(by_id()).await?, ["a-order", "b_refund", "c-Order"]);

    // Page after page, in each order.
    for query in [all(), newest(), by_id()] {
        let whole = ids(query.clone()).await?;
        let mut paged = Vec::new();
        let mut after = None;
        loop {
            let page = store
                .query_runs(&RunQuery {
                    after,
                    limit: Some(1),
                    ..query.clone()
                })
                .await?
                .unwrap();
            let Some(last) = page.last() else { break };
            after = Some(last.clone());
            paged.extend(page.into_iter().map(|k| k.instance_id));
        }
        assert_eq!(paged, whole, "{:?}", query.order);
    }

    let found = |query: RunQuery| ids(query);
    let text = |value: &str| Some(value.to_string());
    assert_eq!(
        found(RunQuery {
            status: text("completed"),
            ..all()
        })
        .await?,
        ["a-order", "b_refund"]
    );
    assert_eq!(
        found(RunQuery {
            workflow: text("shop/order"),
            ..all()
        })
        .await?,
        ["c-Order", "a-order"]
    );
    assert_eq!(
        found(RunQuery {
            workflow: text("shop/order/2"),
            ..all()
        })
        .await?,
        ["a-order"]
    );
    assert_eq!(
        found(RunQuery {
            search: text("ORDER"),
            ..all()
        })
        .await?,
        ["c-Order", "a-order"]
    );
    // Text, not a pattern.
    assert_eq!(
        found(RunQuery {
            search: text("_"),
            ..all()
        })
        .await?,
        ["b_refund"]
    );
    assert!(
        found(RunQuery {
            search: text("%"),
            ..all()
        })
        .await?
        .is_empty()
    );
    assert_eq!(
        found(RunQuery {
            id_prefix: text("c-"),
            ..all()
        })
        .await?,
        ["c-Order"]
    );
    assert_eq!(
        found(RunQuery {
            started_after: Some(at(1)),
            started_before: Some(at(3)),
            ..all()
        })
        .await?,
        ["a-order", "b_refund"]
    );

    let counts: Vec<(String, String, String, u64)> = store
        .count_runs(&all())
        .await?
        .unwrap()
        .into_iter()
        .map(|c| (c.name, c.version, c.status, c.count))
        .collect();
    let group = |name: &str, version: &str, status: &str| {
        (name.to_string(), version.to_string(), status.to_string(), 1)
    };
    assert_eq!(
        counts,
        [
            group("order", "1", "faulted"),
            group("order", "2", "completed"),
            group("refund", "1", "completed")
        ]
    );

    // A deleted run is in neither.
    store.delete_instance("a-order").await?;
    assert_eq!(ids(all()).await?, ["c-Order", "b_refund"]);
    assert_eq!(store.count_runs(&all()).await?.unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn the_in_memory_store_keeps_a_run_index() -> TestResult {
    run_index_contract(&InMemoryPersistence::new()).await
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_sqlite_store_keeps_a_run_index() -> TestResult {
    let dir = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("index.db").display()
    );
    let store = jackdaw::providers::persistence::SqlitePersistence::new(&url).await?;
    run_index_contract(&store).await
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_store_keeps_a_run_index() -> TestResult {
    match postgres().await {
        Some(store) => run_index_contract(&store).await,
        None => Ok(()),
    }
}

/// Pages and counts of an engine's runs, whether or not its store has a run index.
async fn pages_contract(store: Arc<dyn PersistenceProvider>) -> TestResult {
    let counter = Counter::default();
    let control = engine(&store, "control", false, &counter);
    for n in 0..5_u32 {
        let id = format!("run-{n}");
        control
            .submit(&WorkflowId::of::<Echo>(), Some(&id), n)
            .await?;
    }

    let newest = ListFilter::new().order(RunOrder::NewestFirst).limit(2);
    let mut filter = newest.clone();
    let mut pages = Vec::new();
    loop {
        let page = control.page(&filter).await?;
        pages.push(page.items.into_iter().map(|run| run.id).collect::<Vec<_>>());
        let Some(next) = page.next else { break };
        filter = newest.clone().after(next);
    }
    assert_eq!(
        pages,
        [
            vec!["run-4", "run-3"],
            vec!["run-2", "run-1"],
            vec!["run-0"]
        ]
    );

    // A run that appears between two pages does not shift the second one.
    let first = control.page(&newest).await?;
    control
        .submit(&WorkflowId::of::<Echo>(), Some("run-5"), 5_u32)
        .await?;
    let second = control
        .page(&newest.clone().after(first.next.unwrap()))
        .await?;
    assert_eq!(second.items[0].id, "run-2");

    // A page as long as what is left says there is no more.
    assert!(
        control
            .page(&ListFilter::new().limit(6))
            .await?
            .next
            .is_none()
    );
    let counts = control.count(&ListFilter::new()).await?;
    assert_eq!(counts.len(), 1);
    assert_eq!((counts[0].status, counts[0].count), (Status::Pending, 6));
    assert!(
        control
            .page(&ListFilter::new().after("nonsense"))
            .await
            .is_err()
    );

    // The index follows the run.
    let worker = engine(&store, "worker-1", true, &counter);
    serve(&worker);
    until("all complete", || async {
        let counts = control.count(&ListFilter::new()).await.unwrap();
        counts.len() == 1 && counts[0].status == Status::Completed && counts[0].count == 6
    })
    .await;
    let done = control
        .page(&ListFilter::new().status(Status::Completed).limit(10))
        .await?;
    assert_eq!(done.items.len(), 6);
    Ok(())
}

#[tokio::test]
async fn runs_are_paged_from_the_index() -> TestResult {
    pages_contract(store()).await
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn runs_are_paged_from_sqlite() -> TestResult {
    let dir = tempfile::tempdir()?;
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("pages.db").display()
    );
    let store = jackdaw::providers::persistence::SqlitePersistence::new(&url).await?;
    pages_contract(Arc::new(store)).await
}

#[cfg(feature = "redb")]
#[tokio::test]
async fn runs_are_paged_from_a_store_without_an_index() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("pages.redb");
    let store = jackdaw::providers::persistence::RedbPersistence::new(path.to_str().unwrap())?;
    pages_contract(Arc::new(store)).await
}

/// The change feed on one store: one entry per instance with its latest change, in revision order.
async fn change_feed_contract(store: &dyn PersistenceProvider) -> TestResult {
    let seen = |since, limit| async move {
        let changes = store.list_changes(since, limit).await?.unwrap();
        Ok::<_, jackdaw::persistence::Error>(
            changes
                .into_iter()
                .map(|c| (c.instance_id, c.revision, c.created, c.deleted))
                .collect::<Vec<_>>(),
        )
    };
    let row = |id: &str, revision, created, deleted| (id.to_string(), revision, created, deleted);

    assert_eq!(store.current_revision().await?, Some(0));
    store.record_change("a", &indexed()).await?;
    store.record_change("b", &indexed()).await?;
    store.record_change("a", &indexed()).await?;
    assert_eq!(
        seen(0, 10).await?,
        vec![row("b", 2, 2, false), row("a", 3, 1, false)]
    );
    assert_eq!(seen(2, 10).await?, vec![row("a", 3, 1, false)]);
    assert_eq!(seen(0, 1).await?, vec![row("b", 2, 2, false)]);

    // A deletion is a change; deleting what is not in the feed, or twice, is not.
    store.delete_instance("b").await?;
    store.delete_instance("b").await?;
    store.delete_instance("never").await?;
    assert_eq!(seen(3, 10).await?, vec![row("b", 4, 2, true)]);
    assert_eq!(store.current_revision().await?, Some(4));

    // An id used again appears anew.
    store.record_change("b", &indexed()).await?;
    assert_eq!(seen(4, 10).await?, vec![row("b", 5, 5, false)]);
    Ok(())
}

#[tokio::test]
async fn the_in_memory_store_keeps_a_change_feed() -> TestResult {
    change_feed_contract(&InMemoryPersistence::new()).await
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_sqlite_store_keeps_a_change_feed() -> TestResult {
    let dir = tempfile::tempdir()?;
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("feed.db").display());
    let store = jackdaw::providers::persistence::SqlitePersistence::new(&url).await?;
    change_feed_contract(&store).await
}

#[tokio::test]
async fn the_feed_follows_a_run_from_submission_to_purge() -> TestResult {
    let store = store();
    let counter = Counter::default();
    let control = engine(&store, "control", false, &counter);
    let start = control.revision().await?;

    control
        .submit(&WorkflowId::of::<Echo>(), Some("order-1"), 7_u32)
        .await?;
    let submitted = control.changes(start, 10).await?;
    assert_eq!(submitted.len(), 1);
    let after_submit = submitted[0].revision;

    let worker = engine(&store, "worker-1", true, &counter);
    serve(&worker);
    until("it completes", || {
        status_is(&control, "order-1", Status::Completed)
    })
    .await;
    until("the end is in the feed", || async {
        control.revision().await.unwrap() >= after_submit + 2
    })
    .await;

    let after_run = control.revision().await?;
    control.purge("order-1").await?;
    let purged = control.changes(after_run, 10).await?;
    assert!(purged[0].deleted, "{purged:?}");
    Ok(())
}

#[tokio::test]
async fn a_worker_records_the_end_that_another_stopped_before_recording() -> TestResult {
    let store = store();
    let counter = Counter::default();
    let control = engine(&store, "control", false, &counter);
    let first = engine(&store, "worker-1", true, &counter);
    serve(&first);
    let echo = WorkflowId::of::<Echo>();
    control.submit(&echo, Some("order-1"), 7_u32).await?;
    until("it completes", || {
        status_is(&control, "order-1", Status::Completed)
    })
    .await;
    first.shutdown(Duration::from_secs(1)).await;
    let revision = control.revision().await?;

    // What a crash between the last journal write and the release leaves: still on offer, under a lease that ran out.
    let past = chrono::Utc::now() - chrono::Duration::seconds(60);
    store.offer("order-1", "serve/echo/1").await?;
    store
        .acquire_lease("order-1", "crashed", past, past)
        .await?;

    let second = engine(&store, "worker-2", true, &counter);
    serve(&second);
    until("the end is recorded", || async {
        control.revision().await.unwrap() > revision
    })
    .await;
    Ok(())
}

/// A new, empty database on the server `DATABASE_URL` points at. `None` (and the test does nothing) without it.
#[cfg(feature = "postgres")]
async fn postgres() -> Option<jackdaw::providers::persistence::PostgresPersistence> {
    use sqlx::Connection as _;
    let admin = std::env::var("DATABASE_URL").ok()?;
    let name = format!("jackdaw_{}", uuid::Uuid::new_v4().simple());
    let mut connection = sqlx::PgConnection::connect(&admin).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut connection)
        .await
        .unwrap();
    let url = format!("{}/{name}", admin.rsplit_once('/').unwrap().0);
    Some(
        jackdaw::providers::persistence::PostgresPersistence::new(&url)
            .await
            .unwrap(),
    )
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_store_answers_the_claim_query() -> TestResult {
    match postgres().await {
        Some(store) => claim_query_contract(&store).await,
        None => Ok(()),
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_store_keeps_task_attempts() -> TestResult {
    match postgres().await {
        Some(store) => {
            // The table is shared by every test of the database: clear what an earlier run left.
            for attempt in store.list_task_attempts().await? {
                store.remove_task_attempt(&attempt.id).await?;
            }
            task_attempt_contract(&store).await
        }
        None => Ok(()),
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_store_parks_instances() -> TestResult {
    match postgres().await {
        Some(store) => parking_contract(&store).await,
        None => Ok(()),
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn the_postgres_store_keeps_a_change_feed() -> TestResult {
    match postgres().await {
        Some(store) => change_feed_contract(&store).await,
        None => Ok(()),
    }
}

/// The promise a watcher relies on: while many writers record at once, a reader that moves its revision forward never
/// misses one that commits late.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_of_the_postgres_feed_misses_nothing_while_writers_race() -> TestResult {
    let Some(store) = postgres().await else {
        return Ok(());
    };
    let store = Arc::new(store);
    let writers: Vec<_> = (0..8)
        .map(|writer| {
            let store = Arc::clone(&store);
            tokio::spawn(async move {
                for n in 0..50 {
                    store
                        .record_change(&format!("{writer}-{n}"), &indexed())
                        .await
                        .unwrap();
                }
            })
        })
        .collect();

    let mut revision = 0;
    let mut seen = std::collections::HashSet::new();
    while seen.len() < 400 {
        let finished = writers.iter().all(tokio::task::JoinHandle::is_finished);
        let changes = store.list_changes(revision, 1000).await?.unwrap();
        assert!(
            !(finished && changes.is_empty()),
            "the reader passed over {} changes",
            400 - seen.len()
        );
        for change in changes {
            revision = change.revision;
            seen.insert(change.instance_id);
        }
    }
    Ok(())
}

#[tokio::test]
async fn deleting_an_ended_or_unstarted_run_removes_it_at_once() -> TestResult {
    use jackdaw::api::Deletion;
    let store = store();
    let counter = Counter::default();
    let control = engine(&store, "control", false, &counter);
    let echo = WorkflowId::of::<Echo>();

    // Never started: no worker has to cancel anything.
    control.submit(&echo, Some("unstarted"), 1_u32).await?;
    assert_eq!(control.delete("unstarted").await?, Deletion::Deleted);

    let worker = engine(&store, "worker-1", true, &counter);
    serve(&worker);
    control.submit(&echo, Some("ended"), 1_u32).await?;
    until("it completes", || {
        status_is(&control, "ended", Status::Completed)
    })
    .await;
    assert_eq!(control.delete("ended").await?, Deletion::Deleted);

    for id in ["unstarted", "ended"] {
        assert!(control.describe(id).await.is_err(), "{id} is still there");
    }
    assert!(control.delete("ended").await.is_err(), "not found");
    Ok(())
}

#[tokio::test]
async fn a_running_run_is_cancelled_and_then_removed_even_if_its_worker_was_away() -> TestResult {
    use jackdaw::api::Deletion;
    let store = store();
    let counter = Counter::default();
    let control = engine(&store, "control", false, &counter);
    let first = engine(&store, "worker-1", true, &counter);
    serve(&first);
    control
        .submit(&WorkflowId::of::<Waiter>(), Some("wait-1"), ())
        .await?;
    until("it runs", || status_is(&control, "wait-1", Status::Running)).await;
    first.shutdown(Duration::from_millis(100)).await;

    assert_eq!(control.delete("wait-1").await?, Deletion::Pending);
    let asked = control.describe("wait-1").await?.deletion_requested_at;
    assert!(asked.is_some());
    // Asking again keeps the first time.
    assert_eq!(control.delete("wait-1").await?, Deletion::Pending);
    assert_eq!(
        control.describe("wait-1").await?.deletion_requested_at,
        asked
    );

    let second = engine(&store, "worker-2", true, &counter);
    serve(&second);
    until("it is gone", || async {
        control.describe("wait-1").await.is_err()
    })
    .await;

    // Nothing of the old run reaches a new one with its id: no cancellation, no deletion request.
    control
        .submit(&WorkflowId::of::<Waiter>(), Some("wait-1"), ())
        .await?;
    until("the new one runs", || {
        status_is(&control, "wait-1", Status::Running)
    })
    .await;
    tokio::time::sleep(POLL * 8).await;
    let new = control.describe("wait-1").await?;
    assert_eq!(
        (new.status, new.deletion_requested_at),
        (Status::Running, None)
    );
    Ok(())
}

/// Starts itself over once, with another input.
#[workflow(namespace = "serve", name = "twice", version = "1")]
struct Twice;

#[workflow_methods]
impl Twice {
    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>, n: u32) -> WorkflowResult<u32> {
        if n < 2 {
            return ctx.continue_as_new(n + 1);
        }
        Ok(n)
    }
}

#[tokio::test]
async fn a_run_keeps_the_labels_and_input_it_was_submitted_with() -> TestResult {
    use jackdaw::api::RunMetadata;
    let store = store();
    let worker = Engine::builder()
        .persistence(Arc::clone(&store))
        .lease(Duration::from_secs(60))
        .poll_interval(POLL)
        .workflow::<Twice>()
        .build()?;
    let mut metadata = RunMetadata::default();
    metadata.labels.insert("team".to_string(), "a".to_string());
    metadata
        .annotations
        .insert("note".to_string(), "b".to_string());
    worker
        .submit_with_metadata(
            &WorkflowId::of::<Twice>(),
            Some("t"),
            1_u32,
            metadata.clone(),
        )
        .await?;
    serve(&worker);
    until("it completes", || {
        status_is(&worker, "t", Status::Completed)
    })
    .await;

    let details = worker.describe("t").await?;
    assert_eq!(details.metadata, metadata);
    assert_eq!(details.submitted_input, Some(serde_json::json!(1)));
    assert_eq!(details.input, Some(serde_json::json!(2)));
    let listed = worker.list(&ListFilter::new()).await?;
    assert_eq!(listed[0].metadata, metadata);
    assert_eq!(listed[0].input, Some(serde_json::json!(1)));
    Ok(())
}

#[tokio::test]
async fn the_history_of_a_run_says_what_each_task_was_called_with() -> TestResult {
    let store = store();
    let control = engine(&store, "control", false, &Counter::default());
    let worker = engine(&store, "worker", true, &Counter::default());
    serve(&worker);
    control
        .submit(&WorkflowId::of::<Echo>(), Some("input-1"), 41)
        .await?;
    until("the run completes", || {
        status_is(&control, "input-1", Status::Completed)
    })
    .await;

    let history = jackdaw::server::Control::history(&control, "input-1").await?;
    let started = history
        .iter()
        .find(|event| event.kind == "TaskStarted")
        .expect("the task started");
    assert_eq!(started.task.as_deref(), Some("serve.echo"));
    assert_eq!(started.data, Some(serde_json::json!(41)));
    Ok(())
}
