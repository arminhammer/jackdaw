//! The `WorkflowRun` API over a control engine that registers no workflows, templates that name the workflows, and a
//! worker that runs them.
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
use jackdaw_operator::template::{Resolved, StaticTemplates};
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
        let template = |name: &str, schema: Option<Value>| {
            (
                ("shop".to_string(), name.to_string()),
                Resolved {
                    workflow_namespace: "api".to_string(),
                    workflow_name: name.to_string(),
                    version: "1".to_string(),
                    input_schema: schema,
                },
            )
        };
        let templates = StaticTemplates::new([
            template("double", Some(json!({"type": "integer", "minimum": 0}))),
            template("sleeper", Some(json!({"type": "null"}))),
            // A template whose pool has not yet shown a worker's schema.
            template("unlearned", None),
        ]);
        let app = jackdaw_operator::api::router(
            Arc::new(control.clone()),
            Arc::new(templates),
            jackdaw_operator::api::Options {
                poll: Duration::from_millis(20),
                namespace: "shop".to_string(),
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
            let chunk = tokio::time::timeout(Duration::from_secs(60), self.response.chunk())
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
    // Not a valid name, so not a resource.
    api.submit("Not_A_Name").await;
    // A generated id has no namespace: it is a run of the namespace the server serves.
    api.submit("0b6c5f3e-1d2a-4c55-9d7e-3f1a8f0c9a11").await;

    let (status, list) = api.get(RUNS).await;
    assert_eq!(status, 200);
    let names: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["metadata"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["0b6c5f3e-1d2a-4c55-9d7e-3f1a8f0c9a11", "a", "b"]);
    assert_eq!(list["metadata"]["resourceVersion"], "5");
    assert_eq!(list["items"][0]["status"]["workflow"], "api/double");
    assert_eq!(list["items"][0]["status"]["version"], "1");
    let (_, all) = api
        .get("/apis/runs.jackdaw.dev/v1alpha1/workflowruns")
        .await;
    assert_eq!(all["items"].as_array().unwrap().len(), 4);
    let (_, elsewhere) = api
        .get("/apis/runs.jackdaw.dev/v1alpha1/namespaces/elsewhere/workflowruns")
        .await;
    let names: Vec<&str> = elsewhere["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["metadata"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["c"],
        "a run without a namespace is in the served one only"
    );

    let (status, missing) = api.get(&format!("{RUNS}/zzz")).await;
    assert_eq!((status, &missing["reason"]), (404, &json!("NotFound")));
    let (status, _) = api.get(&format!("{RUNS}?labelSelector=a%3Db")).await;
    assert_eq!(status, 400, "a filter that cannot be applied is refused");
}

#[tokio::test]
async fn a_run_without_a_namespace_can_be_got_and_deleted_and_its_name_is_taken() {
    let api = Api::start().await;
    let id = "0b6c5f3e-1d2a-4c55-9d7e-3f1a8f0c9a11";
    api.submit(id).await;

    let (status, got) = api.get(&format!("{RUNS}/{id}")).await;
    assert_eq!(status, 200);
    assert_eq!(got["metadata"]["namespace"], "shop");
    assert_eq!(got["metadata"]["name"], id);
    let other = "/apis/runs.jackdaw.dev/v1alpha1/namespaces/elsewhere/workflowruns";
    assert_eq!(api.get(&format!("{other}/{id}")).await.0, 404);

    let (status, taken) = api
        .create(&run(
            id,
            json!({"templateRef": {"name": "double"}, "input": 1}),
        ))
        .await;
    assert_eq!((status, &taken["reason"]), (409, &json!("AlreadyExists")));

    assert_eq!(api.delete(id, json!({})).await.0, 200);
    assert_eq!(api.get(&format!("{RUNS}/{id}")).await.0, 404);
}

#[tokio::test]
async fn the_web_ui_lists_the_templates_of_the_served_namespace_with_their_schemas() {
    let api = Api::start().await;
    let (status, body) = api.get("/v1/templates").await;
    assert_eq!(status, 200);
    let names: Vec<(&str, bool)> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["name"].as_str().unwrap(),
                item["schemaKnown"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        names,
        [("double", true), ("sleeper", true), ("unlearned", false)]
    );
    assert_eq!(body["items"][0]["workflow"], "api/double");
    assert_eq!(body["items"][0]["version"], "1");
    assert_eq!(body["items"][0]["inputSchema"]["type"], "integer");
    assert_eq!(body["items"][2]["inputSchema"], Value::Null);
}

#[tokio::test]
async fn a_list_is_paged_with_limit_and_continue() {
    let api = Api::start().await;
    api.submit("shop.c").await;
    api.submit("elsewhere.x").await;
    api.submit("shop.a").await;
    api.submit("shop.b").await;

    // The served namespace is listed without an id prefix, so a page holds the runs of other namespaces too: `elsewhere.x`
    // takes a place of the limit and is left out of the page.
    let (_, first) = api.get(&format!("{RUNS}?limit=3")).await;
    assert_eq!(first["items"][0]["metadata"]["name"], "a");
    assert_eq!(first["items"][1]["metadata"]["name"], "b");
    let token = first["metadata"]["continue"].as_str().unwrap().to_string();
    api.submit("shop.d").await;
    let url = reqwest::Url::parse_with_params(
        &format!("{}{RUNS}", api.base),
        [("limit", "3"), ("continue", token.as_str())],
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
async fn creating_a_resource_submits_a_run_while_no_worker_is_alive() {
    // No worker is serving: the pool of a template may be at zero.
    let api = Api::start().await;
    let spec = json!({"templateRef": {"name": "double"}, "input": 4});

    let (status, created) = api.create(&run("a", spec.clone())).await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["spec"], spec);
    assert_eq!(created["metadata"]["labels"]["team"], "a");
    assert_eq!(
        created["metadata"]["labels"]["runs.jackdaw.dev/template"],
        "double"
    );
    assert_eq!(created["status"]["phase"], "Pending");
    assert_eq!(created["status"]["workflow"], "api/double");
    assert_eq!(created["status"]["version"], "1");
    let (_, read) = api.get(&format!("{RUNS}/a")).await;
    assert_eq!(read["metadata"]["uid"], created["metadata"]["uid"]);
    assert_eq!(read["spec"], spec, "what is read can be created again");

    let (status, again) = api.create(&run("a", spec)).await;
    assert_eq!((status, &again["reason"]), (409, &json!("AlreadyExists")));
}

#[tokio::test]
async fn a_run_created_from_a_template_is_run_by_a_worker() {
    let api = Api::start().await;
    api.serve();
    let (status, created) = api
        .create(&run(
            "b",
            json!({"templateRef": {"name": "double"}, "input": 4}),
        ))
        .await;
    assert_eq!(status, 201, "{created}");

    let mut phase = String::new();
    for _ in 0..250 {
        phase = api.get(&format!("{RUNS}/b")).await.1["status"]["phase"]
            .as_str()
            .unwrap()
            .to_string();
        if phase == "Succeeded" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the run did not succeed: {phase}");
}

#[tokio::test]
async fn a_bad_resource_creates_nothing() {
    let api = Api::start().await;
    let double = |extra: Value| {
        let mut spec = json!({"templateRef": {"name": "double"}});
        spec.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        spec
    };

    let bad_input = run("a", double(json!({"input": "four"})));
    let (status, body) = api.create(&bad_input).await;
    assert_eq!(
        (status, &body["reason"]),
        (422, &json!("Invalid")),
        "{body}"
    );
    assert!(
        body["message"].as_str().unwrap().contains("spec.input"),
        "{body}"
    );
    let negative = run("a", double(json!({"input": -1})));
    assert_eq!(api.create(&negative).await.0, 422);
    let misspelt = run("a", double(json!({"inptu": 4})));
    assert_eq!(api.create(&misspelt).await.0, 400);
    let legacy = run("a", json!({"workflow": "api/double", "input": 1}));
    assert_eq!(
        api.create(&legacy).await.0,
        400,
        "a run names a template, not a workflow"
    );
    let no_template = run("a", json!({"input": 1}));
    assert_eq!(api.create(&no_template).await.0, 400);
    let (status, missing) = api
        .create(&run("a", json!({"templateRef": {"name": "nothing"}})))
        .await;
    assert_eq!((status, &missing["reason"]), (404, &json!("NotFound")));
    let (status, unlearned) = api
        .create(&run("a", json!({"templateRef": {"name": "unlearned"}})))
        .await;
    assert_eq!(
        (status, &unlearned["reason"]),
        (503, &json!("ServiceUnavailable")),
        "{unlearned}"
    );
    let bad_name = run("A_b", double(json!({"input": 1})));
    assert_eq!(api.create(&bad_name).await.0, 422);
    let dry = format!("{}{RUNS}?dryRun=All", api.base);
    let valid = run("a", double(json!({"input": 1})));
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

    let (status, created) = api.create(&valid).await;
    assert_eq!((status, &created["status"]["version"]), (201, &json!("1")));
}

#[tokio::test]
async fn deleting_a_running_run_shows_it_terminating_until_it_has_ended() {
    let api = Api::start().await;
    api.serve();
    api.until_registered().await;
    let (_, created) = api
        .create(&run("s", json!({"templateRef": {"name": "sleeper"}})))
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
