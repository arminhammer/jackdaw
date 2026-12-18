//! The `WorkflowRun` API over a control engine that registers no workflows and a worker that runs them.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use jackdaw::PersistenceProvider;
use jackdaw::api::WorkflowId;
use jackdaw::prelude::*;
use jackdaw::providers::persistence::InMemoryPersistence;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

#[workflow(namespace = "api", name = "double", version = "1")]
struct Double;

#[workflow_methods]
impl Double {
    #[run]
    async fn run(_ctx: &mut WorkflowContext<Self>, n: u32) -> WorkflowResult<u32> {
        Ok(n * 2)
    }
}

/// Never ends on its own.
#[workflow(namespace = "api", name = "sleeper", version = "1")]
struct Sleeper;

#[workflow_methods]
impl Sleeper {
    #[run]
    async fn run(ctx: &mut WorkflowContext<Self>, _: ()) -> WorkflowResult<()> {
        ctx.sleep(Duration::from_secs(3600)).await?;
        Ok(())
    }
}

const RUNS: &str = "/apis/runs.jackdaw.dev/v1alpha1/namespaces/shop/workflowruns";

struct Api {
    base: String,
    client: reqwest::Client,
    control: Engine,
    worker: Engine,
}

impl Api {
    async fn start() -> Api {
        let store: Arc<dyn PersistenceProvider> = Arc::new(InMemoryPersistence::new());
        let build = |id: &str| {
            Engine::builder()
                .persistence(Arc::clone(&store))
                .engine_id(id)
                .lease(Duration::from_secs(60))
                .poll_interval(Duration::from_millis(20))
        };
        let worker = build("worker")
            .workflow::<Double>()
            .workflow::<Sleeper>()
            .build()
            .unwrap();
        let control = build("control").build().unwrap();
        let app = jackdaw_operator::api::router(
            Arc::new(control.clone()),
            jackdaw_operator::api::Options {
                poll: Duration::from_millis(20),
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Api {
            base,
            client: reqwest::Client::new(),
            control,
            worker,
        }
    }

    fn serve(&self) {
        let worker = self.worker.clone();
        tokio::spawn(async move { worker.serve().await });
    }

    async fn submit(&self, id: &str) {
        self.control
            .submit(&WorkflowId::of::<Double>(), Some(id), 1_u32)
            .await
            .unwrap();
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        let response = self
            .client
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.json().await.unwrap())
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> (u16, Value) {
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.json().await.unwrap())
    }

    async fn create(&self, body: &Value) -> (u16, Value) {
        let url = format!("{}{RUNS}", self.base);
        self.send(self.client.post(url).json(body)).await
    }

    async fn delete(&self, name: &str, options: Value) -> (u16, Value) {
        let url = format!("{}{RUNS}/{name}", self.base);
        self.send(self.client.delete(url).json(&options)).await
    }

    /// Waits for a worker to have published its workflows.
    async fn until_registered(&self) {
        for _ in 0..250 {
            if !self.control.workflow_catalog().await.unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no worker registered");
    }

    async fn watch(&self, query: &str) -> Watch {
        let response = self
            .client
            .get(format!("{}{RUNS}?watch=true&{query}", self.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        Watch {
            response,
            buffer: Vec::new(),
        }
    }
}

struct Watch {
    response: reqwest::Response,
    buffer: Vec<u8>,
}

impl Watch {
    /// The next event, or `None` when the server ends the stream.
    async fn next(&mut self) -> Option<Value> {
        loop {
            if let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                return Some(serde_json::from_slice(&line).unwrap());
            }
            let chunk = tokio::time::timeout(Duration::from_secs(10), self.response.chunk())
                .await
                .expect("the watch says nothing")
                .unwrap()?;
            self.buffer.extend_from_slice(&chunk);
        }
    }
}

fn name_and_phase(event: &Value) -> (&str, &str, &str) {
    (
        event["type"].as_str().unwrap(),
        event["object"]["metadata"]["name"].as_str().unwrap(),
        event["object"]["status"]["phase"]
            .as_str()
            .unwrap_or_default(),
    )
}

#[tokio::test]
async fn runs_named_namespace_dot_name_are_the_resources() {
    let api = Api::start().await;
    api.submit("shop.b").await;
    api.submit("shop.a").await;
    api.submit("elsewhere.c").await;
    api.submit("no-namespace").await;

    let (status, list) = api.get(RUNS).await;
    assert_eq!(status, 200);
    let names: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["metadata"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(list["metadata"]["resourceVersion"], "4");
    assert_eq!(list["items"][0]["spec"]["workflow"], "api/double");
    let (_, all) = api
        .get("/apis/runs.jackdaw.dev/v1alpha1/workflowruns")
        .await;
    assert_eq!(all["items"].as_array().unwrap().len(), 3);

    let (status, missing) = api.get(&format!("{RUNS}/zzz")).await;
    assert_eq!((status, &missing["reason"]), (404, &json!("NotFound")));
    let (status, _) = api.get(&format!("{RUNS}?labelSelector=a%3Db")).await;
    assert_eq!(status, 400, "a filter that cannot be applied is refused");
}

#[tokio::test]
async fn a_list_is_paged_with_limit_and_continue() {
    let api = Api::start().await;
    api.submit("shop.c").await;
    api.submit("elsewhere.x").await;
    api.submit("shop.a").await;
    api.submit("shop.b").await;

    let (_, first) = api.get(&format!("{RUNS}?limit=2")).await;
    assert_eq!(first["items"][0]["metadata"]["name"], "a");
    assert_eq!(first["items"][1]["metadata"]["name"], "b");
    let token = first["metadata"]["continue"].as_str().unwrap().to_string();
    api.submit("shop.d").await;
    let url = reqwest::Url::parse_with_params(
        &format!("{}{RUNS}", api.base),
        [("limit", "2"), ("continue", token.as_str())],
    )
    .unwrap();
    let (_, second) = api.send(api.client.get(url)).await;
    let names: Vec<&str> = second["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["metadata"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["c", "d"]);
    assert_eq!(second["metadata"].get("continue"), None);
    // Every page says to watch from where the first one started, so nothing is missed.
    assert_eq!(
        second["metadata"]["resourceVersion"],
        first["metadata"]["resourceVersion"]
    );

    let (status, _) = api.get(&format!("{RUNS}?limit=2&continue=junk")).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn a_watch_from_a_list_follows_a_run_to_its_end_with_a_stable_uid() {
    let api = Api::start().await;
    let (_, list) = api.get(RUNS).await;
    let from = list["metadata"]["resourceVersion"].as_str().unwrap();
    let mut watch = api.watch(&format!("resourceVersion={from}")).await;

    api.submit("shop.a").await;
    let added = watch.next().await.unwrap();
    assert_eq!(name_and_phase(&added), ("ADDED", "a", "Pending"));

    api.serve();
    let mut last = added.clone();
    let mut revision = 0;
    while last["object"]["status"]["phase"] != "Succeeded" {
        last = watch.next().await.unwrap();
        assert_eq!(last["type"], "MODIFIED");
        let next: u64 = last["object"]["metadata"]["resourceVersion"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(next > revision, "revisions only grow");
        revision = next;
    }
    assert_eq!(
        last["object"]["metadata"]["uid"],
        added["object"]["metadata"]["uid"]
    );

    api.control.purge("shop.a").await.unwrap();
    // The run's last changes may still be arriving when it is purged.
    let mut event = watch.next().await.unwrap();
    while event["type"] == "MODIFIED" {
        event = watch.next().await.unwrap();
    }
    assert_eq!(name_and_phase(&event), ("DELETED", "a", ""));
}

#[tokio::test]
async fn a_watch_without_a_revision_starts_with_what_exists_and_ends_on_time() {
    let api = Api::start().await;
    api.submit("shop.a").await;
    let mut watch = api.watch("timeoutSeconds=1").await;
    let first = watch.next().await.unwrap();
    assert_eq!(name_and_phase(&first), ("ADDED", "a", "Pending"));
    assert_eq!(watch.next().await, None);

    let (status, expired) = api
        .get(&format!("{RUNS}?watch=true&resourceVersion=999"))
        .await;
    assert_eq!((status, &expired["reason"]), (410, &json!("Expired")));
}

fn run(name: &str, spec: Value) -> Value {
    json!({
        "apiVersion": "runs.jackdaw.dev/v1alpha1",
        "kind": "WorkflowRun",
        "metadata": {"name": name, "labels": {"team": "a"}},
        "spec": spec
    })
}

#[tokio::test]
async fn creating_a_resource_submits_a_run() {
    let api = Api::start().await;
    let spec = json!({"workflow": "api/double", "version": "1", "input": 4});

    let (status, created) = api.create(&run("a", spec.clone())).await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["spec"], spec);
    assert_eq!(created["metadata"]["labels"]["team"], "a");
    assert_eq!(created["status"]["phase"], "Pending");
    let (_, read) = api.get(&format!("{RUNS}/a")).await;
    assert_eq!(read["metadata"]["uid"], created["metadata"]["uid"]);

    let (status, again) = api.create(&run("a", spec)).await;
    assert_eq!((status, &again["reason"]), (409, &json!("AlreadyExists")));
}

#[tokio::test]
async fn a_bad_resource_creates_nothing() {
    let api = Api::start().await;
    api.serve();
    api.until_registered().await;

    let bad_input = run("a", json!({"workflow": "api/double", "input": "four"}));
    let (status, body) = api.create(&bad_input).await;
    assert_eq!(
        (status, &body["reason"]),
        (422, &json!("Invalid")),
        "{body}"
    );
    let misspelt = run("a", json!({"workflow": "api/double", "inptu": 4}));
    assert_eq!(api.create(&misspelt).await.0, 400);
    let unknown = run("a", json!({"workflow": "api/nothing"}));
    assert_eq!(api.create(&unknown).await.0, 422, "no version to pick");
    let bad_name = run("A_b", json!({"workflow": "api/double", "input": 1}));
    assert_eq!(api.create(&bad_name).await.0, 422);
    let dry = format!("{}{RUNS}?dryRun=All", api.base);
    let valid = run("a", json!({"workflow": "api/double", "input": 1}));
    assert_eq!(api.send(api.client.post(dry).json(&valid)).await.0, 400);
    let untyped = api.client.post(format!("{}{RUNS}", api.base));
    let (status, refused) = api.send(untyped.body(valid.to_string())).await;
    assert_eq!(
        (status, &refused["reason"]),
        (415, &json!("UnsupportedMediaType"))
    );
    assert!(
        api.get(RUNS).await.1["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // With one registered version, it need not be named.
    let (status, created) = api.create(&valid).await;
    assert_eq!((status, &created["spec"]["version"]), (201, &json!("1")));
}

#[tokio::test]
async fn deleting_a_running_run_shows_it_terminating_until_it_has_ended() {
    let api = Api::start().await;
    api.serve();
    api.until_registered().await;
    let (_, created) = api
        .create(&run("s", json!({"workflow": "api/sleeper"})))
        .await;
    let uid = created["metadata"]["uid"].as_str().unwrap();
    let from = created["metadata"]["resourceVersion"].as_str().unwrap();
    let mut watch = api.watch(&format!("resourceVersion={from}")).await;

    let (status, conflict) = api
        .delete("s", json!({"preconditions": {"uid": "another"}}))
        .await;
    assert_eq!((status, &conflict["reason"]), (409, &json!("Conflict")));
    // As in Kubernetes, options sent without a content type count too.
    let untyped = api.client.delete(format!("{}{RUNS}/s", api.base));
    let body = json!({"preconditions": {"uid": "another"}}).to_string();
    assert_eq!(api.send(untyped.body(body)).await.0, 409);
    let (status, _) = api
        .delete("s", json!({"preconditions": {"uid": uid}}))
        .await;
    assert_eq!(status, 200);

    // The watch ends at the removal; a terminating state may be seen on the way.
    let mut event = watch.next().await.unwrap();
    while event["type"] != "DELETED" {
        let metadata = &event["object"]["metadata"];
        if metadata.get("deletionTimestamp").is_some() {
            assert_eq!(metadata["finalizers"], json!(["runs.jackdaw.dev/cancel"]));
        }
        event = watch.next().await.unwrap();
    }
    assert_eq!(api.get(&format!("{RUNS}/s")).await.0, 404);
    assert_eq!(api.delete("s", json!({})).await.0, 404);
}

#[tokio::test]
async fn a_watch_accepts_a_timeout_longer_than_the_clock_can_count() {
    let api = Api::start().await;
    api.submit("shop.a").await;
    let mut watch = api.watch(&format!("timeoutSeconds={}", u64::MAX)).await;
    let first = watch.next().await.unwrap();
    assert_eq!(name_and_phase(&first), ("ADDED", "a", "Pending"));
}
