//! interop/catalogs.feature, interop/yaml_workflows.feature and the provider scenarios of
//! interop/custom_extensions.feature.
use super::support::*;
use super::world::LibWorld;
use async_trait::async_trait;
use cucumber::{given, then, when};
use jackdaw::cache::{CacheEntry, CacheProvider};
use jackdaw::persistence::PersistenceProvider;
use jackdaw::prelude::*;
use jackdaw::testing::TestEngine;
use jackdaw::workflow::{WorkflowCheckpoint, WorkflowEvent};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------------------------------------------
// Catalogs
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Add {
    pub a: i64,
    pub b: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Sum {
    pub result: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Text {
    pub text: String,
}

#[catalog(source = "file://./tests/rust/fixtures/catalog")]
pub trait Shared {
    #[task(name = "add-numbers", version = "1.0.0")]
    async fn add(input: Add) -> Result<Sum, TaskError>;

    #[workflow(name = "normalize", version = "2.0.0")]
    async fn normalize(input: Text) -> WorkflowResult<Text>;
}

#[catalog(source = "file://./tests/rust/fixtures/catalog")]
pub trait Missing {
    #[task(name = "missing", version = "1.0.0")]
    async fn missing(input: Add) -> Result<Sum, TaskError>;
}

#[workflow(namespace = "interop", name = "adds", version = "1")]
pub struct Adds;

#[workflow_methods]
impl Adds {
    #[run]
    pub async fn run(ctx: &mut WorkflowContext<Self>, input: Add) -> WorkflowResult<Sum> {
        Ok(ctx.call(Shared::add, &input).await?)
    }
}

/// Runs `test` on a paused runtime of its own, the way `#[tokio::test(start_paused = true)]` would.
fn paused<T: Send + 'static>(test: impl std::future::Future<Output = T> + Send + 'static) -> T {
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("a runtime")
            .block_on(test)
    })
    .join()
    .expect("the test thread")
}

#[given(
    regex = r#"^a "\#\[catalog\]" that imports the function "add-numbers@1\.0\.0" with input "Add" and output "Sum"$"#
)]
fn catalog_function(_world: &mut LibWorld) {}

#[given("an engine with the catalog registered")]
fn catalog_engine(_world: &mut LibWorld) {}

#[when(regex = r"^a workflow calls it with (\d+) and (\d+)$")]
fn calls_catalog(world: &mut LibWorld, a: i64, b: i64) {
    let sum = paused(async move {
        let engine = TestEngine::builder()
            .catalog::<Shared>()
            .workflow::<Adds>()
            .build()
            .expect("builds");
        engine
            .execute(Adds::run, Add { a, b })
            .await
            .expect("starts")
            .await
            .expect("finishes")
    });
    world.notes.insert("sum".into(), json!(sum.result));
}

#[then(regex = r"^the step returns a sum of (\d+)$")]
fn sum_is(world: &mut LibWorld, n: i64) {
    assert_eq!(world.notes["sum"], json!(n));
}

#[given(regex = r#"^a "\#\[catalog\]" that imports a workflow$"#)]
fn catalog_workflow(_world: &mut LibWorld) {}

#[when(regex = r#"^I call "Engine::execute" with the catalog workflow marker$"#)]
fn execute_catalog_workflow(world: &mut LibWorld) {
    let text = paused(async {
        let engine = TestEngine::builder()
            .catalog::<Shared>()
            .build()
            .expect("builds");
        engine
            .execute(
                Shared::normalize,
                Text {
                    text: "  Hello WORLD ".into(),
                },
            )
            .await
            .expect("starts")
            .await
            .expect("finishes")
    });
    world.notes.insert("normalized".into(), json!(text.text));
}

#[then("the catalog's workflow definition runs")]
fn catalog_workflow_ran(world: &mut LibWorld) {
    assert_eq!(world.notes["normalized"], json!("hello world"));
}

#[given(regex = r#"^a "\#\[catalog\]" that imports "missing@1\.0\.0"$"#)]
fn catalog_missing(_world: &mut LibWorld) {}

#[when("I build an engine with it")]
fn build_with_missing(world: &mut LibWorld) {
    world.build_error = TestEngine::builder()
        .catalog::<Missing>()
        .build()
        .err()
        .map(|e| match e {
            Error::Invalid(message) => format!("Invalid: {message}"),
            other => format!("other: {other}"),
        });
}

// ---------------------------------------------------------------------------------------------------------------
// YAML workflows
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Charge {
    pub order: String,
    pub cents: u64,
}

/// YAML calls the `payments.charge` task of api.rs (`Api::charge`) by name: it answers "paid <input>".
pub fn defaults(_probe: &Probe) {}

const LABEL_YAML: &str = r#"
document: { dsl: '1.0.3', namespace: interop, name: label, version: '1.0.0' }
do:
  - label:
      set:
        text: '${ "SHIP TO: " + .order_id }'
"#;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LabelRequest {
    pub order_id: String,
}

#[workflow(namespace = "interop", name = "labelled", version = "1")]
pub struct Labelled;

#[workflow_methods]
impl Labelled {
    #[run]
    pub async fn run(ctx: &mut WorkflowContext<Self>, order_id: String) -> WorkflowResult<Text> {
        let label = Workflow::<LabelRequest, Text>::from_yaml(LABEL_YAML)?;
        Ok(ctx
            .run_definition(&label, &LabelRequest { order_id })
            .await?)
    }
}

pub fn fixtures() -> Vec<super::world::Fixture> {
    vec![super::world::Fixture::of::<Labelled>("interop.labelled").input(json!("o-9"))]
}

const CHARGE_YAML: &str = r#"
document: { dsl: '1.0.3', namespace: interop, name: charge, version: '1.0.0' }
do:
  - charge:
      call: payments.charge
      with:
        order: '${ .order }'
        cents: '${ .cents }'
"#;

const BROKEN_YAML: &str = r#"
document: { dsl: '1.0.3', namespace: interop, name: broken, version: '1.0.0' }
do:
  - first:
      call: payments.charge
      with: { order: o-1, cents: 5 }
      then: nowhere
"#;

#[given(regex = r#"^the YAML workflow "hello-world\.sw\.yaml" loaded with "Workflow::from_yaml"$"#)]
fn hello_world(world: &mut LibWorld) {
    let yaml = std::fs::read_to_string("../jackdaw-cli/examples/hello-world/hello-world.sw.yaml")
        .expect("the example");
    world.notes.insert("yaml".into(), json!(yaml));
}

#[given(regex = r#"^a YAML workflow that refers to an undefined task in a "then" directive$"#)]
fn broken_yaml(world: &mut LibWorld) {
    world.notes.insert("yaml".into(), json!(BROKEN_YAML));
}

#[when("I execute it from Rust")]
async fn execute_yaml(world: &mut LibWorld) {
    let yaml = world.notes["yaml"]
        .as_str()
        .expect("a workflow")
        .to_string();
    let workflow = Workflow::<Value, Value>::from_yaml(&yaml).expect("parses");
    let engine = world.engine();
    let result = match engine.execute(&workflow, json!({})).await {
        Ok(handle) => handle.await,
        Err(error) => Err(error),
    };
    match result {
        Ok(output) => world.notes.insert("yaml-output".into(), output),
        Err(error) => world
            .notes
            .insert("yaml-error".into(), json!(format!("{error:?}"))),
    };
}

#[then(regex = r#"^the output is "(.+)"$"#)]
fn yaml_output(world: &mut LibWorld, expected: String) {
    assert_eq!(
        world.notes.get("yaml-output"),
        Some(&json!(expected)),
        "{:?}",
        world.notes.get("yaml-error")
    );
}

#[then(regex = r#"^it fails with "Error::Invalid" naming the directive$"#)]
fn invalid_directive(world: &mut LibWorld) {
    let error = world
        .notes
        .get("yaml-error")
        .and_then(Value::as_str)
        .expect("the run failed");
    assert!(error.starts_with("Invalid"), "{error}");
    assert!(error.contains("nowhere"), "{error}");
}

#[then("no task of the workflow ran")]
fn nothing_ran(world: &mut LibWorld) {
    assert_eq!(world.probe.count("api_payments"), 0);
}

#[given(regex = r#"^a Rust workflow that calls "ctx\.run_definition\(&yaml_workflow, &input\)"$"#)]
fn runs_definition(world: &mut LibWorld) {
    world.set_fixture(super::fixture("interop.labelled"));
}

#[when("I execute the Rust workflow")]
async fn execute_rust(world: &mut LibWorld) {
    world.start("it", json!("o-9")).await;
}

#[then("the YAML workflow's output is returned to the Rust workflow as a typed value")]
async fn typed_yaml_output(world: &mut LibWorld) {
    let last = world.last();
    assert_eq!(
        world.outcome(last).await.value(),
        &json!({"text": "SHIP TO: o-9"})
    );
}

#[given(regex = r#"^the Rust task "payments\.charge" registered on the engine$"#)]
fn charge_registered(_world: &mut LibWorld) {}

#[given(regex = r#"^a YAML workflow with a "call: payments\.charge" task$"#)]
fn yaml_calls_charge(world: &mut LibWorld) {
    world.notes.insert("yaml".into(), json!(CHARGE_YAML));
}

#[when("I execute the YAML workflow")]
async fn execute_yaml_workflow(world: &mut LibWorld) {
    let workflow = Workflow::<Charge, String>::from_yaml(CHARGE_YAML).expect("parses");
    let receipt = world
        .engine()
        .execute(
            &workflow,
            Charge {
                order: "o-1".into(),
                cents: 250,
            },
        )
        .await
        .expect("starts")
        .await
        .expect("finishes");
    world.notes.insert("receipt".into(), json!(receipt));
}

/// A message in which the first `{` comes after the last `}`.
const REFUSAL: &str = "rejected } by {gateway";

#[task(name = "payments.refuse")]
async fn refuse(_input: Value) -> Result<Value, TaskError> {
    Err(TaskError::non_retryable(REFUSAL))
}

const REFUSE_YAML: &str = r#"
document: { dsl: '1.0.3', namespace: interop, name: refused, version: '1.0.0' }
do:
  - attempt:
      try:
        - pay:
            call: payments.refuse
      catch:
        do:
          - recover:
              set:
                recovered: true
"#;

#[given(regex = r#"^the Rust task "payments\.refuse" that fails with "rejected \} by \{gateway"$"#)]
fn refuse_registered(_world: &mut LibWorld) {}

#[given(regex = r#"^a YAML workflow that calls it inside "try" and recovers in "catch"$"#)]
fn yaml_recovers(world: &mut LibWorld) {
    world.notes.insert("yaml".into(), json!(REFUSE_YAML));
}

#[when("I execute the YAML workflow that recovers")]
async fn execute_recovering(world: &mut LibWorld) {
    let workflow = Workflow::<Value, Value>::from_yaml(REFUSE_YAML).expect("parses");
    let engine = world
        .builder()
        .task(Refuse)
        .build()
        .expect("the engine builds");
    let outcome = engine
        .execute(&workflow, json!({}))
        .await
        .expect("starts")
        .await;
    world.notes.insert(
        "recovery".into(),
        json!(outcome.map_err(|error| error.to_string())),
    );
}

#[then(regex = r#"^the output is the recovery made by "catch"$"#)]
fn recovered(world: &mut LibWorld) {
    assert_eq!(world.notes["recovery"], json!({"Ok": {"recovered": true}}));
}

const RAISE_YAML: &str = r#"
document: { dsl: '1.0.3', namespace: interop, name: raise, version: '1.0.0' }
do:
  - explode:
      raise:
        error:
          type: https://example.com/errors/boom
          status: 500
          title: Boom
"#;

#[given(regex = r#"^a YAML workflow that raises an error in its task "(\w+)"$"#)]
fn yaml_raises(world: &mut LibWorld, _task: String) {
    world.notes.insert("yaml".into(), json!(RAISE_YAML));
}

#[when("I execute the YAML workflow and watch its events")]
async fn execute_and_watch(world: &mut LibWorld) {
    let yaml = world.notes["yaml"]
        .as_str()
        .expect("a workflow")
        .to_string();
    let workflow = Workflow::<Value, Value>::from_yaml(&yaml).expect("parses");
    let input = json!({"order": "o-1", "cents": 250});
    let handle = world
        .engine()
        .execute(&workflow, input)
        .await
        .expect("starts");
    let mut events = handle.events();
    let mut seen = Vec::new();
    while let Some(event) = events.next().await {
        let task = match &event {
            Event::TaskStarted { task_name, .. }
            | Event::TaskCompleted { task_name, .. }
            | Event::TaskFaulted { task_name, .. } => task_name.clone(),
            _ => String::new(),
        };
        seen.push((event.name().to_string(), task));
    }
    let _ = handle.await;
    world.notes.insert("yaml-events".into(), json!(seen));
}

#[then(regex = r#"^the events are (.+)$"#)]
fn yaml_events_are(world: &mut LibWorld, list: String) {
    let expected: Vec<String> = list
        .split(", ")
        .map(|s| s.trim_matches('"').to_string())
        .collect();
    let got: Vec<String> = world.notes["yaml-events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|pair| pair[0].as_str().expect("a name").to_string())
        .collect();
    assert_eq!(got, expected);
}

#[then(regex = r#"^the "(\w+)" event names the task "(\w+)"$"#)]
fn yaml_event_names_task(world: &mut LibWorld, event: String, task: String) {
    let found = world.notes["yaml-events"]
        .as_array()
        .expect("events")
        .iter()
        .any(|pair| pair[0] == json!(event) && pair[1] == json!(task));
    assert!(found, "{:?}", world.notes["yaml-events"]);
}

async fn charge_under(world: &mut LibWorld, id: &str) -> Value {
    let workflow = Workflow::<Value, Value>::from_yaml(CHARGE_YAML).expect("parses");
    let input = json!({"order": "o-1", "cents": 250});
    world
        .engine()
        .execute_with(&workflow, input, jackdaw::api::ExecuteOptions::new().id(id))
        .await
        .expect("starts")
        .await
        .expect("finishes")
}

#[when(regex = r#"^I execute the YAML workflow twice under the id "(\w+)"$"#)]
async fn execute_twice(world: &mut LibWorld, id: String) {
    let first = charge_under(world, &id).await;
    let second = charge_under(world, &id).await;
    world.notes.insert("first".into(), first);
    world.notes.insert("second".into(), second);
}

#[when(
    regex = r#"^I execute the YAML workflow under the id "(\w+)", purge it, and execute it again$"#
)]
async fn execute_purge_execute(world: &mut LibWorld, id: String) {
    charge_under(world, &id).await;
    world.engine().purge(&id).await.expect("purged");
    charge_under(world, &id).await;
}

#[then("both runs return the same output")]
fn same_output(world: &mut LibWorld) {
    assert_eq!(world.notes["first"], world.notes["second"]);
}

#[then(regex = r"^the payment was made (once|twice)$")]
fn payment_made(world: &mut LibWorld, times: String) {
    let want = if times == "once" { 1 } else { 2 };
    assert_eq!(world.probe.count("api_payments"), want);
}

#[then("the Rust task runs with the YAML task's arguments as its typed input")]
fn typed_input(world: &mut LibWorld) {
    let calls = world.probe.calls_of("api_payments");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].input, json!({"order": "o-1", "cents": 250}));
}

#[then("its output becomes the YAML task's output")]
fn yaml_task_output(world: &mut LibWorld) {
    let input = json!({"order": "o-1", "cents": 250});
    assert_eq!(world.notes["receipt"], json!(format!("paid {input}")));
}

#[when("I execute one YAML and one Rust workflow")]
async fn one_of_each(world: &mut LibWorld) {
    let engine = world.engine();
    let workflow = Workflow::<Charge, String>::from_yaml(CHARGE_YAML).expect("parses");
    let yaml = engine
        .execute(
            &workflow,
            Charge {
                order: "o-2".into(),
                cents: 5,
            },
        )
        .await
        .expect("starts");
    let yaml_id = yaml.id().to_string();
    yaml.await.expect("finishes");
    world.notes.insert("yaml-id".into(), json!(yaml_id));
    world.set_fixture(super::fixture("interop.labelled"));
    let run = world.start("rust", json!("o-3")).await;
    world.outcome(run).await.value();
}

#[then(regex = r#"^"Engine::history" returns events for both instances$"#)]
async fn history_for_both(world: &mut LibWorld) {
    let engine = world.engine();
    let yaml_id = world.notes["yaml-id"].as_str().expect("an id").to_string();
    let rust_id = world.runs[world.last()].id.clone();
    for id in [yaml_id, rust_id] {
        let history = engine.history(&id).await.expect("history");
        assert!(history.len() >= 2, "{id}: {history:?}");
        assert!(
            history.last().expect("events").is_terminal(),
            "{id}: {history:?}"
        );
    }
}

#[then(regex = r#"^"Engine::list" returns both instances with their workflows$"#)]
async fn list_has_both(world: &mut LibWorld) {
    let engine = world.engine();
    let yaml_id = world.notes["yaml-id"].as_str().expect("an id").to_string();
    let rust_id = world.runs[world.last()].id.clone();
    let listed = engine
        .list(&jackdaw::api::ListFilter::default())
        .await
        .expect("the list");
    let yaml = listed
        .iter()
        .find(|info| info.id == yaml_id)
        .unwrap_or_else(|| panic!("the YAML instance is listed: {listed:?}"));
    assert_eq!(
        (
            yaml.workflow.namespace.as_str(),
            yaml.workflow.name.as_str()
        ),
        ("interop", "charge")
    );
    assert_eq!(yaml.status, Status::Completed);
    assert!(yaml.started_at.is_some() && yaml.updated_at >= yaml.started_at);
    assert!(listed.iter().any(|info| info.id == rust_id), "{listed:?}");
    let completed = engine
        .list(&jackdaw::api::ListFilter::default().status(Status::Completed))
        .await
        .expect("the list");
    assert!(
        completed.iter().any(|info| info.id == yaml_id),
        "{completed:?}"
    );
}

#[then(
    regex = r#"^"Engine::status" and "Engine::describe" report the YAML instance as completed$"#
)]
async fn yaml_status(world: &mut LibWorld) {
    let yaml_id = world.notes["yaml-id"].as_str().expect("an id").to_string();
    // From the engine that ran it, then from the store alone (a new engine on it).
    for restart in [false, true] {
        if restart {
            world.crash().await;
        }
        let engine = world.engine();
        assert_eq!(
            engine.status(&yaml_id).await.expect("a status"),
            Status::Completed
        );
        let details = engine.describe(&yaml_id).await.expect("details");
        assert_eq!(details.status, Status::Completed);
        assert_eq!(details.steps, 1, "{details:?}");
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Custom providers
// ---------------------------------------------------------------------------------------------------------------

/// A store kept in plain maps: only the four required methods.
#[derive(Debug, Default)]
pub struct MapStore {
    events: Mutex<HashMap<String, Vec<WorkflowEvent>>>,
    checkpoints: Mutex<HashMap<String, WorkflowCheckpoint>>,
}

#[async_trait]
impl PersistenceProvider for MapStore {
    async fn save_event(&self, event: WorkflowEvent) -> jackdaw::persistence::Result<()> {
        lock(&self.events)
            .entry(event.instance_id().to_string())
            .or_default()
            .push(event);
        Ok(())
    }

    async fn get_events(
        &self,
        instance_id: &str,
    ) -> jackdaw::persistence::Result<Vec<WorkflowEvent>> {
        Ok(lock(&self.events)
            .get(instance_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn save_checkpoint(
        &self,
        checkpoint: WorkflowCheckpoint,
    ) -> jackdaw::persistence::Result<()> {
        lock(&self.checkpoints).insert(checkpoint.instance_id.clone(), checkpoint);
        Ok(())
    }

    async fn get_checkpoint(
        &self,
        instance_id: &str,
    ) -> jackdaw::persistence::Result<Option<WorkflowCheckpoint>> {
        Ok(lock(&self.checkpoints).get(instance_id).cloned())
    }
}

/// A cache that counts lookups and hits.
#[derive(Debug, Default)]
pub struct CountingCache {
    entries: Mutex<HashMap<String, CacheEntry>>,
    lookups: AtomicUsize,
    hits: AtomicUsize,
}

#[async_trait]
impl CacheProvider for CountingCache {
    async fn get(&self, key: &str) -> jackdaw::cache::Result<Option<CacheEntry>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let hit = lock(&self.entries).get(key).cloned();
        if hit.is_some() {
            self.hits.fetch_add(1, Ordering::SeqCst);
        }
        Ok(hit)
    }

    async fn set(&self, entry: CacheEntry) -> jackdaw::cache::Result<()> {
        lock(&self.entries).insert(entry.key.clone(), entry);
        Ok(())
    }

    async fn invalidate(&self, key: &str) -> jackdaw::cache::Result<()> {
        lock(&self.entries).remove(key);
        Ok(())
    }
}

#[given(regex = r#"^a type that implements "PersistenceProvider" with in-memory maps$"#)]
fn map_store(world: &mut LibWorld) {
    world.persistence = Some(Arc::new(MapStore::default()));
}

#[when(regex = r#"^I build an engine with "EngineBuilder::persistence\(Arc::new\(provider\)\)"$"#)]
fn build_with_store(world: &mut LibWorld) {
    world.engine();
}

#[when("a workflow runs to completion")]
async fn runs_to_completion(world: &mut LibWorld) {
    world.set_fixture(super::fixture("interop.labelled"));
    let run = world.start("it", json!("o-4")).await;
    world.outcome(run).await.value();
}

#[then("the provider holds the instance's checkpoint and events")]
async fn provider_holds(world: &mut LibWorld) {
    let store = world.persistence.clone().expect("the provider");
    let id = world.runs[world.last()].id.clone();
    assert!(store.get_checkpoint(&id).await.expect("reads").is_some());
    assert!(!store.get_events(&id).await.expect("reads").is_empty());
}

#[given(regex = r#"^a type that implements "CacheProvider" that counts lookups$"#)]
fn counting_cache(world: &mut LibWorld) {
    let cache = Arc::new(CountingCache::default());
    let for_builder = Arc::clone(&cache);
    world.extras.push(Arc::new(move |builder: EngineBuilder| {
        builder.cache(Arc::clone(&for_builder) as Arc<dyn CacheProvider>)
    }));
    lock(&CACHES).push((scenario_key(world), cache));
}

/// The counting cache of each scenario, by the scenario's directory.
static CACHES: Mutex<Vec<(String, Arc<CountingCache>)>> = Mutex::new(Vec::new());

fn scenario_key(world: &LibWorld) -> String {
    world.dir.path().display().to_string()
}

fn scenario_cache(world: &LibWorld) -> Arc<CountingCache> {
    let key = scenario_key(world);
    lock(&CACHES)
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, cache)| Arc::clone(cache))
        .expect("the scenario's cache")
}

#[when(regex = r#"^I build an engine with "EngineBuilder::cache\(Arc::new\(provider\)\)"$"#)]
fn build_with_cache(world: &mut LibWorld) {
    world.engine();
}

#[when("a cached task runs twice with equal input")]
async fn cached_twice(world: &mut LibWorld) {
    let engine = world.engine();
    for _ in 0..2 {
        let output: String = engine
            .run_task(
                super::api::Api::charge,
                json!({"order": "o-5", "cents": 7}),
                TaskOptions::new().cached(),
            )
            .await
            .expect("runs");
        assert!(output.starts_with("paid"), "{output}");
    }
}

#[then("the provider served the second result")]
fn cache_served(world: &mut LibWorld) {
    assert_eq!(world.probe.count("api_payments"), 1, "the task ran once");
    let cache = scenario_cache(world);
    assert_eq!(cache.lookups.load(Ordering::SeqCst), 2);
    assert_eq!(cache.hits.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------------------------------------------
// Custom executors
// ---------------------------------------------------------------------------------------------------------------

/// A custom call type that records each call and answers with the topic it "published" to.
#[derive(Debug, Default)]
pub struct Kafka {
    calls: Mutex<Vec<jackdaw::api::Call>>,
    cacheable: bool,
}

#[async_trait]
impl jackdaw::Executor for Kafka {
    async fn exec(&self, call: jackdaw::api::Call) -> Result<Value, TaskError> {
        let topic = call.arguments["topic"].clone();
        lock(&self.calls).push(call);
        Ok(json!({ "published": topic }))
    }

    fn cacheable(&self) -> bool {
        self.cacheable
    }
}

/// An executor that implements only what it must: it compiles, so the trait asks for nothing else.
struct Minimal;

#[async_trait]
impl jackdaw::Executor for Minimal {
    async fn exec(&self, _call: jackdaw::api::Call) -> Result<Value, TaskError> {
        Ok(Value::Null)
    }
}

/// The executor of each scenario, by the scenario's directory.
static KAFKAS: Mutex<Vec<(String, Arc<Kafka>)>> = Mutex::new(Vec::new());

/// Registers `kafka` on the scenario's engines (the same instance on each).
fn with_kafka(world: &mut LibWorld, kafka: Kafka) {
    let kafka = Arc::new(kafka);
    lock(&KAFKAS).push((scenario_key(world), Arc::clone(&kafka)));
    world.extras.push(Arc::new(move |builder: EngineBuilder| {
        builder.executor("kafka", Arc::clone(&kafka))
    }));
}

fn scenario_kafka(world: &LibWorld) -> Arc<Kafka> {
    let key = scenario_key(world);
    lock(&KAFKAS)
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, kafka)| Arc::clone(kafka))
        .expect("the scenario's executor")
}

const KAFKA_YAML: &str = r#"
document: { dsl: '1.0.3', namespace: interop, name: publishes, version: '1.0.0' }
do:
  - publish:
      call: kafka
      with:
        topic: orders
"#;

async fn publish(world: &mut LibWorld) -> Value {
    let workflow = Workflow::<Value, Value>::from_yaml(KAFKA_YAML).expect("parses");
    world
        .engine()
        .execute(&workflow, json!({}))
        .await
        .expect("starts")
        .await
        .expect("finishes")
}

#[given(regex = r#"^an executor "kafka" that implements "Executor" and records each call$"#)]
fn kafka_executor(world: &mut LibWorld) {
    with_kafka(world, Kafka::default());
}

#[when(regex = r#"^I build an engine with "EngineBuilder::executor\(\\"kafka\\", executor\)"$"#)]
fn build_with_kafka(world: &mut LibWorld) {
    world.engine();
}

#[when(regex = r#"^a YAML workflow with "call: kafka" and arguments "\{ topic: orders \}"$"#)]
async fn yaml_calls_kafka(world: &mut LibWorld) {
    let output = publish(world).await;
    world.notes.insert("kafka-output".into(), output);
}

#[then("the executor receives the task name and the arguments")]
fn kafka_received(world: &mut LibWorld) {
    let kafka = scenario_kafka(world);
    let calls = lock(&kafka.calls).clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_type, "kafka");
    assert_eq!(calls[0].task_name, "publish");
    assert_eq!(calls[0].arguments, json!({"topic": "orders"}));
    assert!(!calls[0].instance_id.is_empty());
}

#[then("its return value is the task's output")]
fn kafka_output(world: &mut LibWorld) {
    assert_eq!(world.notes["kafka-output"], json!({"published": "orders"}));
}

#[when(regex = r#"^I register "kafka" twice$"#)]
fn kafka_twice(world: &mut LibWorld) {
    world.build_error = world
        .builder()
        .executor("kafka", Minimal)
        .executor("kafka", Minimal)
        .build()
        .err()
        .map(|e| match e {
            Error::Invalid(message) => format!("Invalid: {message}"),
            other => format!("other: {other}"),
        });
}

#[when(regex = r#"^I implement "jackdaw::Executor" for a new type$"#)]
fn implement_executor(world: &mut LibWorld) {
    // `Minimal` above is that type; building an engine with it shows it is a complete implementation.
    world.build_error = world
        .builder()
        .executor("minimal", Minimal)
        .build()
        .err()
        .map(|e| e.to_string());
}

#[then(regex = r#"^I implement only "exec" and optionally "cacheable"$"#)]
fn only_exec(world: &mut LibWorld) {
    assert_eq!(world.build_error, None);
    assert!(
        !jackdaw::Executor::cacheable(&Minimal),
        "calls are not cached unless the executor says so"
    );
}

#[then(regex = r#"^"exec" has no "TaskOutputStreamer" parameter$"#)]
fn no_streamer(_world: &mut LibWorld) {
    // `Minimal::exec` takes the call alone, and it compiles.
}

#[then(regex = r#"^the trait has no "as_any" method$"#)]
fn no_as_any(_world: &mut LibWorld) {
    // `Minimal` defines no `as_any`, and it compiles.
}

#[given(regex = r#"^a custom executor whose "cacheable" returns true$"#)]
fn cacheable_kafka(world: &mut LibWorld) {
    with_kafka(
        world,
        Kafka {
            cacheable: true,
            ..Kafka::default()
        },
    );
}

#[when("two instances call it with the same arguments")]
async fn two_instances_call(world: &mut LibWorld) {
    for _ in 0..2 {
        assert_eq!(publish(world).await, json!({"published": "orders"}));
    }
}

#[then("it is invoked once")]
fn invoked_once(world: &mut LibWorld) {
    assert_eq!(lock(&scenario_kafka(world).calls).len(), 1);
}

// ---------------------------------------------------------------------------------------------------------------
// The documented examples
// ---------------------------------------------------------------------------------------------------------------

#[when(regex = r#"^I run "cargo run -p jackdaw-wf --example (\w+)"$"#)]
async fn run_example(world: &mut LibWorld, example: String) {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(600),
        tokio::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .args(["run", "-q", "-p", "jackdaw-wf", "--example", &example])
            .output(),
    )
    .await
    .expect("the example finishes within 10 minutes")
    .expect("cargo runs");
    world.notes.insert(
        "example".into(),
        json!({
            "success": output.status.success(),
            "stderr": String::from_utf8_lossy(&output.stderr),
        }),
    );
}

#[then("it completes successfully")]
fn example_succeeded(world: &mut LibWorld) {
    let example = &world.notes["example"];
    assert_eq!(example["success"], json!(true), "{}", example["stderr"]);
}

// ---------------------------------------------------------------------------------------------------------------
// Building jackdaw with fewer features
// ---------------------------------------------------------------------------------------------------------------

/// A downstream crate's native workflow, which must build and run without `yaml`.
const NATIVE_ONLY: &str = r#"use jackdaw::prelude::*;

#[task]
async fn double(n: u64) -> Result<u64, TaskError> {
    Ok(n * 2)
}

#[workflow(namespace = "check", name = "native", version = "1.0.0")]
struct Native;

#[workflow_methods]
impl Native {
    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>, n: u64) -> WorkflowResult<u64> {
        Ok(ctx.call(Double, &n).await?)
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let engine = Engine::builder().task(Double).workflow::<Native>().build()?;
    let out = engine.execute(Native::run, 21).await?.await?;
    assert_eq!(out, 42);
    Ok(())
}
"#;

/// A downstream crate that names the YAML API, which must not compile without `yaml`.
const USES_YAML: &str = r#"fn main() {
    let _ = jackdaw::api::Workflow::<serde_json::Value, serde_json::Value>::from_yaml("");
}
"#;

/// A downstream crate that declares a catalog, which must fail naming the `yaml` feature.
const USES_CATALOG: &str = r#"use jackdaw::prelude::*;

#[catalog(source = "file://./catalog")]
pub trait Local {
    #[task(name = "add-numbers", version = "1.0.0")]
    async fn add(input: u64) -> Result<u64, TaskError>;
}

fn main() {}
"#;

/// Runs cargo in the downstream crate. It has its own target directory, so it does not wait on the test build's lock,
/// and it reuses the workspace's lock file offline.
async fn downstream_cargo(world: &LibWorld, args: &[&str]) -> (bool, String) {
    let dir = world.notes["downstream"]
        .as_str()
        .expect("the crate")
        .to_string();
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(900),
        tokio::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .args(args)
            .arg("--offline")
            .current_dir(&dir)
            .env("CARGO_TARGET_DIR", format!("{dir}/../target"))
            // CI turns color on, and the steps read the messages.
            .env("CARGO_TERM_COLOR", "never")
            .output(),
    )
    .await
    .expect("cargo finishes within 15 minutes")
    .expect("cargo runs");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[given(regex = r#"^"jackdaw" built without the "yaml" feature$"#)]
fn without_yaml(world: &mut LibWorld) {
    let manifest = env!("CARGO_MANIFEST_DIR");
    let dir = format!("{manifest}/../target/feature-checks/no-yaml");
    std::fs::create_dir_all(format!("{dir}/src/bin")).expect("the crate directory");
    std::fs::write(
        format!("{dir}/Cargo.toml"),
        format!(
            r#"[package]
name = "no-yaml"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
jackdaw = {{ package = "jackdaw-wf", path = "{manifest}", default-features = false }}
serde = {{ version = "1", features = ["derive"] }}
serde_json = "1"
tokio = {{ version = "1", features = ["macros", "rt-multi-thread"] }}

[workspace]
"#
        ),
    )
    .expect("Cargo.toml");
    std::fs::copy(
        format!("{manifest}/../Cargo.lock"),
        format!("{dir}/Cargo.lock"),
    )
    .expect("the lock file");
    std::fs::write(format!("{dir}/src/bin/native.rs"), NATIVE_ONLY).expect("native.rs");
    std::fs::write(format!("{dir}/src/bin/uses_yaml.rs"), USES_YAML).expect("uses_yaml.rs");
    std::fs::write(format!("{dir}/src/bin/uses_catalog.rs"), USES_CATALOG)
        .expect("uses_catalog.rs");
    world.notes.insert("downstream".into(), json!(dir));
}

#[then(regex = r#"^"Workflow::from_yaml" does not exist$"#)]
async fn no_from_yaml(world: &mut LibWorld) {
    let (ok, stderr) = downstream_cargo(world, &["build", "-q", "--bin", "uses_yaml"]).await;
    assert!(
        !ok,
        "naming the YAML API compiled without the `yaml` feature"
    );
    assert!(
        stderr.contains("error[E0") && stderr.contains("Workflow"),
        "{stderr}"
    );
}

#[then(regex = r##"^"#\[catalog\]" fails naming the "yaml" feature$"##)]
async fn catalog_names_the_feature(world: &mut LibWorld) {
    let (ok, stderr) = downstream_cargo(world, &["build", "-q", "--bin", "uses_catalog"]).await;
    assert!(!ok, "a catalog compiled without the `yaml` feature");
    assert!(
        stderr.contains("needs the `yaml` feature")
            && stderr
                .lines()
                .filter(|line| line.starts_with("error"))
                .count()
                == 2,
        "{stderr}"
    );
}

#[then("the native Rust API works")]
async fn native_api_works(world: &mut LibWorld) {
    let (ok, stderr) = downstream_cargo(world, &["run", "-q", "--bin", "native"]).await;
    assert!(ok, "{stderr}");
}

// ---------------------------------------------------------------------------------------------------------------
// YAML workflows across a restart
// ---------------------------------------------------------------------------------------------------------------

const WAIT_BETWEEN_SETS: &str = r#"
document:
  dsl: '1.0.0'
  namespace: specs
  name: wait-between-sets
  version: '1.0.0'
do:
  - first:
      set:
        stage: one
  - pause:
      wait:
        hours: 1
  - second:
      set:
        stage: two
"#;

/// The stored history of the YAML run, from the scenario's current engine.
async fn yaml_history(world: &mut LibWorld) -> Vec<Event> {
    let id = world.notes["yaml-id"]
        .as_str()
        .expect("an instance")
        .to_string();
    world.engine().history(&id).await.expect("the history")
}

fn started(history: &[Event], task: &str) -> usize {
    history
        .iter()
        .filter(|event| matches!(event, Event::TaskStarted { task_name, .. } if task_name == task))
        .count()
}

#[given(regex = r#"^a YAML workflow with a "wait" of 1 hour between two "set" tasks$"#)]
fn wait_between_sets(world: &mut LibWorld) {
    let workflow = Workflow::<Value, Value>::from_yaml(WAIT_BETWEEN_SETS).expect("parses");
    // Registered on every engine of the scenario, so a new engine can resume it.
    world
        .extras
        .push(Arc::new(move |builder| builder.yaml_workflow(&workflow)));
    world.notes.insert("yaml".into(), json!(WAIT_BETWEEN_SETS));
}

#[when("I execute it and drop the engine during the wait")]
async fn execute_and_drop(world: &mut LibWorld) {
    let workflow =
        Workflow::<Value, Value>::from_yaml(world.notes["yaml"].as_str().expect("a workflow"))
            .expect("parses");
    let id = {
        let handle = world
            .engine()
            .execute(&workflow, json!({}))
            .await
            .expect("starts");
        handle.id().to_string()
    };
    world.notes.insert("yaml-id".into(), json!(id));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while started(&yaml_history(world).await, "pause") == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the wait never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // Most of the hour passes before the crash; a resumed wait only has the rest left.
    world.clock.advance(std::time::Duration::from_secs(59 * 60));
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    world.crash().await;
}

#[given(regex = r#"^"worker-1" is running it during the wait$"#)]
async fn worker1_runs_yaml(world: &mut LibWorld) {
    let workflow =
        Workflow::<Value, Value>::from_yaml(world.notes["yaml"].as_str().expect("a workflow"))
            .expect("parses");
    let handle = world
        .engine()
        .execute(&workflow, json!({}))
        .await
        .expect("starts");
    world.notes.insert("yaml-id".into(), json!(handle.id()));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while started(&yaml_history(world).await, "pause") == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the wait never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[then(regex = r#"^"worker-2" does not resume the YAML instance$"#)]
fn yaml_not_resumed(world: &mut LibWorld) {
    assert_eq!(world.notes["resumed"], json!([]));
}

#[then(regex = r#"^"worker-2" takes over the YAML instance$"#)]
fn yaml_taken_over(world: &mut LibWorld) {
    assert_eq!(world.notes["resumed"], json!([world.notes["yaml-id"]]));
}

#[then(regex = r#"^the YAML instance completes on "worker-2" without repeating its first task$"#)]
async fn yaml_completes_on_worker2(world: &mut LibWorld) {
    let id = world.notes["yaml-id"]
        .as_str()
        .expect("an instance")
        .to_string();
    let engine = super::workers::worker(world, "worker-2");
    world.clock.advance(std::time::Duration::from_secs(60 * 60));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while engine.status(&id).await.expect("a status") != Status::Completed {
        assert!(
            std::time::Instant::now() < deadline,
            "the instance did not complete on worker-2"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let history = engine.history(&id).await.expect("the history");
    assert_eq!(started(&history, "first"), 1, "{history:?}");
    assert_eq!(started(&history, "second"), 1, "{history:?}");
}

#[when(regex = r#"^a new engine calls "Engine::recover\(\)"$"#)]
async fn new_engine_recovers(world: &mut LibWorld) {
    world.recover().await;
}

#[then("the YAML instance completes")]
async fn yaml_instance_completes(world: &mut LibWorld) {
    let id = world.notes["yaml-id"]
        .as_str()
        .expect("an instance")
        .to_string();
    let recovery = world.recovery.clone().expect("recovered");
    assert!(recovery.resumed.contains(&id), "{recovery:?}");
    // The minute that was left, and no more.
    world.clock.advance(std::time::Duration::from_secs(61));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let history = yaml_history(world).await;
        if history
            .iter()
            .any(|event| matches!(event, Event::WorkflowCompleted { .. }))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the resumed instance did not complete within the minute left of its wait: {history:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[then(regex = r#"^the first "set" task is not re-executed$"#)]
async fn first_set_once(world: &mut LibWorld) {
    let history = yaml_history(world).await;
    assert_eq!(started(&history, "first"), 1, "{history:?}");
    assert_eq!(started(&history, "second"), 1, "{history:?}");
}
