//! The control plane's HTTP API, with a control engine that registers no workflows and a worker that runs them.
use super::support::*;
use jackdaw::PersistenceProvider;
use jackdaw::providers::persistence::InMemoryPersistence;
use serde_json::{Value, json};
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

#[workflow(namespace = "api", name = "waiter", version = "1")]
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

struct Api {
    base: String,
    client: reqwest::Client,
    _worker: Engine,
}

impl Api {
    async fn start(with_worker: bool) -> Api {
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
            .workflow::<Waiter>()
            .build()
            .unwrap();
        if with_worker {
            let worker = worker.clone();
            tokio::spawn(async move { worker.serve().await });
        }
        let control = build("control").build().unwrap();
        let app = jackdaw::server::router(Arc::new(control));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Api {
            base,
            client: reqwest::Client::new(),
            _worker: worker,
        }
    }

    async fn post(&self, path: &str, body: Option<Value>) -> (u16, Value) {
        let request = self.client.post(format!("{}{path}", self.base));
        let request = match body {
            Some(body) => request.json(&body),
            None => request,
        };
        Self::answer(request.send().await.unwrap()).await
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        Self::answer(
            self.client
                .get(format!("{}{path}", self.base))
                .send()
                .await
                .unwrap(),
        )
        .await
    }

    async fn answer(response: reqwest::Response) -> (u16, Value) {
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn until_registered(&self) {
        for _ in 0..250 {
            let (_, body) = self.get("/v1/workflows").await;
            if body["items"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no worker registered its workflows");
    }

    async fn until_status(&self, id: &str, wanted: &str) {
        for _ in 0..250 {
            let (_, run) = self.get(&format!("/v1/runs/{id}")).await;
            if run["status"] == wanted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("run {id} never became {wanted}");
    }
}

fn request(name: &str, id: &str, input: Value) -> Value {
    json!({"workflow": {"namespace": "api", "name": name, "version": "1"}, "id": id, "input": input})
}

#[tokio::test]
async fn a_submitted_run_is_pending_then_run_by_a_worker() -> TestResult {
    let api = Api::start(false).await;
    let (status, body) = api
        .post("/v1/runs", Some(request("double", "r1", json!(21))))
        .await;
    assert_eq!((status, &body["created"]), (201, &json!(true)));

    // The same id again records nothing.
    let (status, body) = api
        .post("/v1/runs", Some(request("double", "r1", json!(21))))
        .await;
    assert_eq!((status, &body["created"]), (200, &json!(false)));

    let (status, run) = api.get("/v1/runs/r1").await;
    assert_eq!(status, 200);
    assert_eq!(run["status"], "pending");
    assert_eq!(run["workflow"]["name"], "double");
    assert_eq!(run["input"], 21);

    // A worker appears and runs it.
    let api2 = Api::start(true).await;
    api2.post("/v1/runs", Some(request("double", "r2", json!(4))))
        .await;
    api2.until_status("r2", "completed").await;
    Ok(())
}

#[tokio::test]
async fn runs_are_listed_and_filtered() -> TestResult {
    let api = Api::start(false).await;
    api.post("/v1/runs", Some(request("double", "a", json!(1))))
        .await;
    api.post("/v1/runs", Some(request("waiter", "b", json!(null))))
        .await;

    let (_, all) = api.get("/v1/runs").await;
    assert_eq!(all["items"].as_array().unwrap().len(), 2);
    let (_, one) = api.get("/v1/runs?workflow=api/waiter").await;
    assert_eq!(one["items"].as_array().unwrap().len(), 1);
    assert_eq!(one["items"][0]["id"], "b");
    let (_, none) = api.get("/v1/runs?status=completed").await;
    assert!(none["items"].as_array().unwrap().is_empty());
    let (_, first) = api.get("/v1/runs?limit=1&order=newest").await;
    assert_eq!(first["items"][0]["id"], "b");
    let next = first["next"].as_str().unwrap();
    let (_, second) = api
        .get(&format!("/v1/runs?limit=1&order=newest&after={next}"))
        .await;
    assert_eq!(second["items"][0]["id"], "a");
    assert_eq!(second["next"], Value::Null);
    let (_, found) = api.get("/v1/runs?search=B").await;
    assert_eq!(found["items"][0]["id"], "b");
    let (_, counts) = api.get("/v1/counts").await;
    let counts: Vec<_> = counts["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["workflow"]["name"].clone(),
                c["status"].clone(),
                c["count"].clone(),
            )
        })
        .collect();
    assert_eq!(
        counts,
        [
            (json!("double"), json!("pending"), json!(1)),
            (json!("waiter"), json!("pending"), json!(1))
        ]
    );
    for bad in ["/v1/runs?after=nonsense", "/v1/runs?order=sideways"] {
        let (status, _) = api.get(bad).await;
        assert_eq!(status, 400, "{bad}");
    }
    Ok(())
}

#[tokio::test]
async fn a_signal_reaches_a_run_on_another_engine() -> TestResult {
    let api = Api::start(true).await;
    api.post("/v1/runs", Some(request("waiter", "w", json!(null))))
        .await;
    api.until_status("w", "running").await;

    let (status, _) = api
        .post("/v1/runs/w/signals/finish", Some(Value::Null))
        .await;
    assert_eq!(status, 202);
    api.until_status("w", "completed").await;

    // It has ended: signalling it is a client error.
    let (status, body) = api
        .post("/v1/runs/w/signals/finish", Some(Value::Null))
        .await;
    assert_eq!((status, &body["error"]["kind"]), (400, &json!("invalid")));
    Ok(())
}

#[tokio::test]
async fn a_run_is_cancelled_through_the_store() -> TestResult {
    let api = Api::start(true).await;
    api.post("/v1/runs", Some(request("waiter", "c", json!(null))))
        .await;
    api.until_status("c", "running").await;
    let (status, _) = api.post("/v1/runs/c/cancel", None).await;
    assert_eq!(status, 202);
    api.until_status("c", "cancelled").await;
    Ok(())
}

#[tokio::test]
async fn a_run_is_deleted_over_http() -> TestResult {
    let api = Api::start(false).await;
    let mut body = request("double", "d", json!(3));
    body["labels"] = json!({"team": "a"});
    api.post("/v1/runs", Some(body)).await;
    let (_, run) = api.get("/v1/runs/d").await;
    assert_eq!(
        (&run["labels"]["team"], &run["input"]),
        (&json!("a"), &json!(3))
    );

    let delete = || async {
        let response = api
            .client
            .delete(format!("{}/v1/runs/d", api.base))
            .send()
            .await
            .unwrap();
        Api::answer(response).await
    };
    assert_eq!(delete().await, (200, json!({"deleted": true})));
    assert_eq!(delete().await.0, 404);
    Ok(())
}

#[tokio::test]
async fn the_history_of_a_run_is_read_over_http() -> TestResult {
    let api = Api::start(true).await;
    api.post("/v1/runs", Some(request("double", "h", json!(4))))
        .await;
    api.until_status("h", "completed").await;

    let (status, history) = api.get("/v1/runs/h/history").await;
    assert_eq!(status, 200);
    let end = history["items"].as_array().unwrap().last().unwrap();
    assert_eq!(
        (&end["kind"], &end["data"]),
        (&json!("WorkflowCompleted"), &json!(8))
    );
    assert_eq!(api.get("/v1/runs/missing/history").await.0, 404);
    Ok(())
}

#[tokio::test]
async fn a_browser_on_another_site_cannot_change_anything() -> TestResult {
    let api = Api::start(false).await;
    api.post("/v1/runs", Some(request("double", "x", json!(1))))
        .await;
    let from = |site: &'static str, method: reqwest::Method, path: &str| {
        api.client
            .request(method, format!("{}{path}", api.base))
            .header("sec-fetch-site", site)
            .send()
    };
    let post = reqwest::Method::POST;
    let cross = from("cross-site", post.clone(), "/v1/runs/x/cancel").await?;
    assert_eq!(cross.status().as_u16(), 403);
    let read = from("cross-site", reqwest::Method::GET, "/v1/runs/x").await?;
    assert_eq!(read.status().as_u16(), 200);
    let own = from("same-origin", post, "/v1/runs/x/cancel").await?;
    assert_eq!(own.status().as_u16(), 202);
    Ok(())
}

#[cfg(feature = "ui")]
#[tokio::test]
async fn the_ui_is_served_next_to_the_api() -> TestResult {
    let control = Engine::builder().build()?;
    let app = jackdaw::server::router(Arc::new(control)).merge(jackdaw::server::ui());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });

    let page = reqwest::get(format!("{base}/")).await?;
    assert_eq!(page.status().as_u16(), 200);
    assert_eq!(page.headers()["x-frame-options"], "DENY");
    assert!(page.text().await?.contains("<title>"));
    let missing = reqwest::get(format!("{base}/_app/nothing.js")).await?;
    assert_eq!(missing.status().as_u16(), 404);
    assert_eq!(
        reqwest::get(format!("{base}/v1/runs"))
            .await?
            .status()
            .as_u16(),
        200
    );
    Ok(())
}

#[tokio::test]
async fn errors_have_the_right_status() -> TestResult {
    let api = Api::start(false).await;
    let (status, body) = api.get("/v1/runs/missing").await;
    assert_eq!((status, &body["error"]["kind"]), (404, &json!("not_found")));
    let (status, _) = api.post("/v1/runs/missing/cancel", None).await;
    assert_eq!(status, 404);
    let (status, _) = api.post("/v1/runs/missing/signals/x", Some(json!(1))).await;
    assert_eq!(status, 404);
    let (status, _) = api.get("/v1/runs?status=sleeping").await;
    assert_eq!(status, 400);
    let (status, body) = api.post("/v1/runs", Some(json!({"nope": true}))).await;
    assert_eq!((status, &body["error"]["kind"]), (400, &json!("invalid")));
    // An id that belongs to another workflow.
    api.post("/v1/runs", Some(request("double", "x", json!(1))))
        .await;
    let (status, _) = api
        .post("/v1/runs", Some(request("waiter", "x", json!(null))))
        .await;
    assert_eq!(status, 400);
    Ok(())
}

#[tokio::test]
async fn the_change_feed_is_read_over_http() -> TestResult {
    let api = Api::start(false).await;
    let (status, start) = api.get("/v1/changes").await;
    assert_eq!((status, &start["changes"]), (200, &json!([])));

    api.post("/v1/runs", Some(request("double", "r1", json!(1))))
        .await;
    let (_, page) = api
        .get(&format!("/v1/changes?since={}", start["revision"]))
        .await;
    assert_eq!(page["changes"][0]["kind"], "added");
    assert_eq!(page["changes"][0]["run"]["status"], "pending");
    let (_, next) = api
        .get(&format!("/v1/changes?since={}", page["revision"]))
        .await;
    assert_eq!(next["changes"], json!([]));

    let (status, _) = api.get("/v1/changes?since=999").await;
    assert_eq!(status, 400, "a revision the store has not reached");
    Ok(())
}

#[tokio::test]
async fn an_mcp_client_drives_runs_through_the_same_router() -> TestResult {
    use rmcp::ServiceExt as _;
    use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
    use rmcp::transport::StreamableHttpClientTransport;

    let api = Api::start(true).await;
    api.until_registered().await;
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("test", "1"),
    )
    .serve(StreamableHttpClientTransport::from_uri(format!(
        "{}/mcp",
        api.base
    )))
    .await?;

    let tools = client.list_all_tools().await?;
    let mut names: Vec<_> = tools.iter().map(|tool| tool.name.to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "cancel_run",
            "count_runs",
            "delete_run",
            "get_run",
            "get_run_history",
            "list_changes",
            "list_runs",
            "list_workers",
            "list_workflows",
            "signal_run",
            "start_api_double_v1",
            "start_api_waiter_v1",
            "submit_run"
        ]
    );
    // The start tool carries the workflow's own input schema.
    let double = tools
        .iter()
        .find(|tool| tool.name == "start_api_double_v1")
        .unwrap();
    assert_eq!(
        double.input_schema["properties"]["input"]["type"],
        "integer"
    );
    let started = client
        .call_tool(
            CallToolRequestParams::new("start_api_double_v1")
                .with_arguments(json!({"id": "d1", "input": 8}).as_object().unwrap().clone()),
        )
        .await?;
    assert_eq!(
        started.structured_content,
        Some(json!({"id": "d1", "created": true}))
    );
    api.until_status("d1", "completed").await;
    let feed = client
        .call_tool(
            CallToolRequestParams::new("list_changes")
                .with_arguments(json!({"since": 0}).as_object().unwrap().clone()),
        )
        .await?;
    assert_eq!(
        feed.structured_content.unwrap()["changes"][0]["run"]["status"],
        "completed"
    );
    // An input that does not match it is refused as a tool error.
    let wrong = client
        .call_tool(
            CallToolRequestParams::new("start_api_double_v1")
                .with_arguments(json!({"input": "eight"}).as_object().unwrap().clone()),
        )
        .await?;
    assert_eq!(wrong.is_error, Some(true));

    let call = |name: &'static str, arguments: Value| {
        let client = &client;
        async move {
            client
                .call_tool(
                    CallToolRequestParams::new(name)
                        .with_arguments(arguments.as_object().unwrap().clone()),
                )
                .await
        }
    };

    let submitted = call(
        "submit_run",
        json!({"namespace": "api", "name": "waiter", "version": "1", "id": "m1"}),
    )
    .await?;
    assert_eq!(
        submitted.structured_content,
        Some(json!({"id": "m1", "created": true}))
    );
    api.until_status("m1", "running").await;

    let run = call("get_run", json!({"id": "m1"})).await?;
    assert_eq!(run.structured_content.unwrap()["status"], "running");

    call("signal_run", json!({"id": "m1", "signal": "finish"})).await?;
    api.until_status("m1", "completed").await;

    // A failure the caller should see is a tool error, not a protocol error.
    let missing = call("get_run", json!({"id": "nope"})).await?;
    assert_eq!(missing.is_error, Some(true));
    // A request that is not valid is a protocol error.
    assert!(call("get_run", json!({})).await.is_err());
    assert!(call("no_such_tool", json!({})).await.is_err());

    let listed = call("list_runs", json!({"status": "completed"})).await?;
    assert_eq!(
        listed.structured_content.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let counted = call("count_runs", json!({"workflow": "api/waiter"})).await?;
    assert_eq!(counted.structured_content.unwrap()["items"][0]["count"], 1);
    client.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn workers_publish_their_workflows_and_the_control_plane_checks_against_them() -> TestResult {
    let api = Api::start(true).await;
    api.until_registered().await;

    let (_, catalog) = api.get("/v1/workflows").await;
    let items = catalog["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let double = items
        .iter()
        .find(|item| item["id"]["name"] == "double")
        .unwrap();
    assert_eq!(double["workers"], 1);
    assert_eq!(double["input_schema"]["type"], "integer");
    let waiter = items
        .iter()
        .find(|item| item["id"]["name"] == "waiter")
        .unwrap();
    assert_eq!(waiter["signals"][0]["name"], "finish");

    let (_, workers) = api.get("/v1/workers").await;
    assert_eq!(workers["items"][0]["engine_id"], "worker");

    // Input that does not match the schema is refused before anything is recorded.
    let (status, body) = api
        .post("/v1/runs", Some(request("double", "bad", json!("x"))))
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not valid")
    );
    assert_eq!(api.get("/v1/runs/bad").await.0, 404);

    // Signals are checked by name and by argument.
    api.post("/v1/runs", Some(request("waiter", "s", json!(null))))
        .await;
    api.until_status("s", "running").await;
    let (status, body) = api.post("/v1/runs/s/signals/nope", Some(Value::Null)).await;
    assert_eq!(status, 400, "{body}");
    let (status, _) = api
        .post("/v1/runs/s/signals/finish", Some(json!({"unexpected": 1})))
        .await;
    assert_eq!(status, 400);
    // The argument is a JSON body: none at all is not `null`.
    let (status, body) = api.post("/v1/runs/s/signals/finish", None).await;
    assert_eq!((status, &body["error"]["kind"]), (415, &json!("invalid")));
    let (status, _) = api
        .post("/v1/runs/s/signals/finish", Some(Value::Null))
        .await;
    assert_eq!(status, 202);
    Ok(())
}

#[tokio::test]
async fn a_worker_that_shuts_down_leaves_the_catalog() -> TestResult {
    let api = Api::start(true).await;
    api.until_registered().await;
    api._worker.shutdown(Duration::from_millis(50)).await;
    let (_, catalog) = api.get("/v1/workflows").await;
    assert!(catalog["items"].as_array().unwrap().is_empty());
    // With no live worker, a request is accepted unchecked and waits.
    let (status, _) = api
        .post(
            "/v1/runs",
            Some(request("double", "late", json!("anything"))),
        )
        .await;
    assert_eq!(status, 201);
    Ok(())
}

#[tokio::test]
async fn the_control_plane_reports_what_the_runs_of_a_workflow_need_from_workers() -> TestResult {
    use jackdaw::api::WorkflowId;
    use jackdaw::server::Control as _;
    let store: Arc<dyn PersistenceProvider> = Arc::new(InMemoryPersistence::new());
    let build = |id: &str| {
        Engine::builder()
            .persistence(Arc::clone(&store))
            .engine_id(id)
            .lease(Duration::from_secs(60))
            .poll_interval(Duration::from_millis(20))
    };
    let control = build("control").build()?;
    let waiter = WorkflowId::of::<Waiter>();

    // Submitted, and nobody to run it: it is ready to be claimed.
    control.submit(&waiter, Some("w-1"), ()).await?;
    let demand = control.demand(&waiter).await?;
    assert_eq!((demand.ready, demand.held, demand.parked), (1, 0, 0));
    assert_eq!(demand.next_wake, None);

    // A worker that parks idle runs holds it, then lets it go.
    let worker = build("worker")
        .park_idle_after(Duration::from_millis(100))
        .workflow::<Waiter>()
        .build()?;
    let serving = worker.clone();
    tokio::spawn(async move { serving.serve().await });
    for _ in 0..250 {
        if control.demand(&waiter).await?.parked == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let demand = control.demand(&waiter).await?;
    assert_eq!((demand.ready, demand.held, demand.parked), (0, 0, 1));

    // Another workflow's runs are not counted.
    assert_eq!(
        control.demand(&WorkflowId::of::<Double>()).await?,
        jackdaw::server::RunDemand::default()
    );
    Ok(())
}
