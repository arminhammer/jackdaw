# Changelog

All notable changes to jackdaw are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and versions follow [Semantic Versioning](https://semver.org/) (before 1.0, a minor version may break the API; see
CONTRIBUTING.md for what is considered stable).

The workspace publishes three crates with the same version: `jackdaw-wf` (the library, imported as `jackdaw`),
`jackdaw-wf-macros` and `jackdaw-cli` (the `jackdaw` binary).

## [Unreleased]

The next release is 0.5.0 (the workspace version is already 0.5.0; 0.4.0 is published).

### Added

- The chart can attach an `HTTPRoute` (Gateway API) to the server, `route.*`, with an Istio `DestinationRule` for TLS to the
  server. The route's host name is allowed for `/mcp`. `chart/kcl` types it and has an example, `values-istio`.
- The run page draws the shape of a run (forks and joins, read from when its steps ran) with graphfu's WebAssembly layout,
  when the UI was built with it (`GRAPHFU_DIR=… mise run graphfu`). Without it the page shows its timeline only.
- The shape is live and interactive: nodes are green when done, red when failed, blue while running and yellow when left
  unfinished, and the edges into a running step move. Clicking a node narrows the timeline to its steps (a task that
  ran many times is one node, such as `process_shard ×500`).
- A step shows what it was called with, what it returned and its context. `TaskStarted` events now record the task's
  input (`Event::TaskStarted::input`, `RunEvent::data`); runs recorded before show no input.
- The templates page draws the shape of each workflow, from its newest finished run.
- `chart/kcl`: a [KCL](https://www.kcl-lang.io/) package that types `WorkflowTemplate`s and the chart's values. Its models are
  generated from the CRDs and checked against them (`mise run kcl:test`, and a CI job); the schemas add the rules the CRDs
  and `values.yaml` cannot state, and `invalid/` proves that wrong inputs are refused.

### Changed

- **Breaking (`jackdaw-operator` and its Helm chart):** workers are no longer deployed by hand. The chart's `workers` list
  is gone, and a `WorkflowRun` names a `WorkflowTemplate` (`spec.templateRef`) instead of a workflow (`spec.workflow`
  and `spec.version` are refused). A new `WorkflowTemplate` CRD (`jackdaw.dev/v1alpha1`, in `chart/crds/`) names a
  worker image and the size of its pool, and a pool controller in the server creates that pool as a Deployment and
  scales it between `minReplicas` and `maxReplicas` from the runs waiting for it, down to zero when idle. The server now
  calls the Kubernetes API (a namespaced Role, in the release namespace) and needs `JACKDAW_WORKER_DATABASE_SECRET`
  in a cluster. Runs are validated against the input schema that the template keeps in its status, so they are
  accepted while the pool is at zero. `api::router` takes a `Templates` source. A run, as read, shows the workflow and
  version under `status`, and its template under `spec.templateRef`.
- Development tasks and tools are managed with [mise](https://mise.jdx.dev) (`mise.toml`) instead of `just`:
  `just <recipe>` is now `mise run <task>`.
- **Breaking:** every workflow input, and the argument of every `#[signal]` and `#[update]`, must implement
  `JsonSchema`, in addition to the `serde` traits. The bound is on `WorkflowDef::In` and on `SignalHandler::new` and
  `UpdateHandler::new`, through the new `api::Payload` trait, so a type without `#[derive(JsonSchema)]` does not
  compile. There is no feature flag and no opt-out. A control plane uses the schemas to reject a bad input or message,
  naming the field, before it reaches a workflow. Add the derive to the input type and to the types inside it
  (`jackdaw::prelude` exports `JsonSchema`; `#[schemars(crate = "jackdaw::schemars")]` points the derive at the
  re-exported crate).
- **Breaking for code that uses redb types with jackdaw:** `redb` is now 5 (was 4). `RedbPersistence::db`,
  `RedbCache::new` and the `*_TABLE` definitions in `providers::persistence::redb` are redb types, so a program that
  passes in or reads its own `redb::Database` must move to redb 5 too. Programs that use `Redb::open` or
  `RedbPersistence::new` need no change.
- `jsonschema` is now 0.62 (was 0.61), with its fixes to how `$ref`, `$dynamicRef` and `$schema` resolve. The HTTP
  listener may judge a request differently against an OpenAPI schema that depends on those.

### Fixed

- Postgres stores that start together on an empty database no longer fail to create the schema.
- Deleting an instance also removes the messages queued for it, so they cannot reach a later instance with its id.

### Added

- **WorkTasks.** In a cluster the operator runs each attempt that leaves a worker in a Pod of its own: the worker records the attempt in the store (`PersistenceProvider::enqueue_task_attempt` and its siblings, the `task_attempts` table, new in the in-memory, SQLite and PostgreSQL stores) and waits; the operator makes a `WorkTask` (`kubectl get worktasks`) and a Pod, which runs the attempt and writes the answer. `RemoteMode::Kubernetes`, `JACKDAW_REMOTE=kubernetes` (set by the pool controller), `Engine::run_task_attempt`, `Control::task_attempts` and `Control::fail_task_attempt`. A Pod that fails without an answer is a retryable failure. The chart installs the `WorkTask` CRD and grants the server `worktasks` and `pods` in its namespace.

- **Fan-outs that leave the worker.** The items of `ctx.for_each` run in a child process of the same program when the engine serves runs (`Engine::serve`), so one item that crashes or runs out of memory does not take the worker down, and the step's retry policy runs it again. `.local()` keeps a fan-out in the worker; `.remote()` on a step sends a single call out. `EngineBuilder::remote_mode`, `RemoteMode` and `JACKDAW_REMOTE` choose the context; `Engine::run_task_if_requested` is for programs that do not serve. An engine that does not serve is unchanged.

- `jackdaw-operator`: the `pipeline_worker` example (`mise run build-pipeline-worker`), a workflow of `analytics/pipeline` with seven durable tasks, two forks (`try_join!`, and `for_each` with a concurrency limit) and a join, which takes about ten seconds with its defaults.

- Web UI: the input of a run and the argument of a signal are edited in a **form** laid out from the JSON Schema (text, number with its limits, checkbox, dropdown for an enum, nested objects, lists with add and remove, optional properties, `no value` for a nullable one, a variant picker for `oneOf`), with a JSON view to switch to. Parts the form cannot lay out (maps, tuples) are JSON fields; without a schema, only JSON is offered.

- `jackdaw-operator`, web UI: the **Templates** page replaces Workflows. It lists the `WorkflowTemplate`s with their pool (ready, scaled to zero), the message of the pool controller and the input schema that outlives the workers, and starts a run through the `WorkflowRun` API, so the input is validated and a pool at zero starts a worker. The server serves them at `GET /v1/templates`; `Templates` gained `list`, and `TemplateInfo` is new.

- `jackdaw-operator`: runs with an id that has no namespace (the generated ones, such as those started from the web UI) are `WorkflowRun`s of the namespace the server serves, so `kubectl` and k9s show them too. `api::Options` gained `namespace`.

- **Parking.** `EngineBuilder::park_idle_after(idle)` lets a worker (`Engine::serve`) let go of the runs it claimed once
  they have had no step working for `idle` and wait only for a durable timer (due later than `idle`) or a signal. A
  parked run has no owner and is not offered to workers until its timer is due or a message for it arrives, and then any
  worker resumes it from its journal. So a pool of workers can be stopped while runs sleep. New
  `PersistenceProvider::{supports_parking, park, claim_summary}` (defaults: no parking), implemented for the in-memory,
  SQLite and PostgreSQL stores with no schema change, `Engine::claim_summary`, `Control::demand` and
  `server::RunDemand`, and `WorkflowId::key` is public. `post_message` wakes a parked run.
- `jackdaw-operator`: `WorkflowTemplate` `pool.startupLeadSeconds` (default 30) and `status.nextWakeTime`, and scale to
  zero with parked runs.
- `Engine::submit` records a request to run a workflow, by `WorkflowId` and a JSON input, without running it. The
  instance is `Status::Pending` until an engine on the same store that registers the workflow claims it. The submitting
  engine need not register the workflow. An id that exists for the same workflow records nothing (`created: false`).
- `Engine::serve` makes an engine a worker: it claims pending instances for the workflows it registers and takes over
  instances whose engine stopped, at each `poll_interval`, until `shutdown`. `Engine::recover` claims pending instances
  too (`Recovery::started`).
- `Engine::shutdown` releases the engine's leases, so another engine takes its instances over at its next look instead
  of when the leases run out.
- `jackdaw::server` (feature `server`): the `Control` trait (submit, get, list, signal, cancel runs by name and id, with
  no Rust types) implemented by `Engine`, and `server::router`, a JSON API over it as an axum `Router`. The control
  engine registers no workflows; workers on the same store run what it submits.
- Worker registry: a serving engine writes a record of its workflows (identity, input schema, signal and update schemas)
  to the store every 10 seconds and removes it on shutdown. `Engine::workers` and `Engine::workflow_catalog` read the
  records renewed in the last 30 seconds. `server::Control` gains `workflows` and `workers` (`GET /v1/workflows`,
  `GET /v1/workers`, MCP tools `list_workflows` and `list_workers`). `Control::submit` and `signal` for an `Engine`
  check input and signal arguments against the registered JSON Schema (an unknown signal is refused too); with no live
  worker for the workflow the request is accepted unchecked. The MCP server lists one `start_<ns>_<name>_v<version>`
  tool per registered workflow, with the workflow's input schema.
- `jackdaw::server::mcp` (feature `mcp-server`): the control plane as an MCP server with the tools `submit_run`,
  `get_run`, `list_runs`, `signal_run` and `cancel_run`. `server::router` serves it at `/mcp` (Streamable HTTP, with
  `server::Options::mcp_allowed_hosts` for the `Host` check), and `ControlServer::serve_stdio` serves it on stdio.
- `Engine::signal_instance` and `Engine::cancel_instance`: signal or cancel an instance by id and name, locally or
  through the store for an instance another engine runs or will run (including one that is still `Pending`).
- `Error::NotFound`: no such instance. It replaces the `Error::Engine` message "workflow instance ... was not found".
- Change feed: `PersistenceProvider::record_change`, `list_changes` and `current_revision` (in-memory, SQLite and
  PostgreSQL), `Engine::revision` and `Engine::changes`, and `server::Control::changes` (`GET /v1/changes`, MCP tool
  `list_changes`). The engine records a run when it appears and when its status changes, not at every step, and a
  purge records the removal. Revisions become visible in order, and a reader sees each run once with its latest change.
- A web UI for the server (`web/`, SvelteKit; feature `ui`, `server::ui`): runs on a board or in a table by state, live
  from the change feed; a timeline of each run's tasks with retries, errors, timers and output; start, signal, cancel
  and delete. Build it with `npm run build` in `web/` before building the server. `jackdaw-operator` serves it at `/`.
- A Helm chart (`chart/`) for the server and your workers, over your own Postgres or a throwaway one, and a Dockerfile
  for the server (`jackdaw-operator/Dockerfile`). `jackdaw-operator` reads `JACKDAW_LISTEN` and
  `JACKDAW_MCP_ALLOWED_HOSTS`, and stops on `SIGTERM`.
- Pagination of runs: `Engine::page` and `Engine::count`, `ListFilter::order`, `after`, `search` and `id_prefix`,
  and `api::{Page, RunCount, RunOrder}`. `GET /v1/runs` and the MCP tool `list_runs` return a page of 50 (at most 500)
  with `next` for `after`; `GET /v1/counts` and `count_runs` count runs by workflow version and status. The
  `WorkflowRun` API honours `limit` and `continue`. The web UI loads only the page it shows. The in-memory, SQLite and
  PostgreSQL stores answer from a run index (`PersistenceProvider::query_runs` and `count_runs`;
  `record_change` takes the `IndexedRun`). The index holds runs started or changed by 0.4.0 or later: runs that ended
  under an earlier version are in `Engine::list` but not in pages or counts.
- `server::Control::history` and `server::RunEvent` (`GET /v1/runs/{id}/history`, MCP tool `get_run_history`).
- The server refuses (`403`) a change that a browser says another site requested.
- `Engine::delete` removes a run whatever its state: a running one is cancelled first and removed when it has ended.
  `server::Control::delete`, `DELETE /v1/runs/{id}`, MCP tool `delete_run`.
- Labels and annotations on runs: `api::RunMetadata`, `Engine::submit_with_metadata`, and `labels` and `annotations` on
  `server::SubmitRequest` and `RunSummary`. `RunSummary` also has the run's first `input` and `deletion_requested_at`,
  and `InstanceInfo` and `InstanceDetails` have the matching fields.
- `jackdaw-operator`: a `WorkflowRun` API (`runs.jackdaw.dev/v1alpha1`) with discovery, get, list, watch, create, delete
  and `kubectl get` tables, and a binary that serves it with the jackdaw server API. A run is a resource when its id is
  `<namespace>.<name>`. It has no authentication or TLS yet.
- `PersistenceProvider::offer`, `yield_lease` and `list_claimable`: a store can answer "which offered instances of these
  workflows have a free or expired lease" without reading any instance. The in-memory, SQLite and PostgreSQL stores do
  (a nullable `workflow` column and an index on `workflow_leases`, added to existing databases when the store is opened).
  `serve` uses it between a full read at start and one every five minutes, and falls back to the full read for a store
  that returns `None` (the default, and redb). `serve` now requires `EngineBuilder::lease`.
- `WorkflowDef::input_schema()`, and `name()` and `schema()` on `SignalHandler` and `UpdateHandler`.
- `jackdaw::schemars`, a re-export of the crate. Its `chrono04` and `uuid1` features are on, so `DateTime<Utc>` and
  `Uuid` fields have schemas.
- The `jackdaw-operator` crate (a skeleton), the home of the Kubernetes integration. See `jackdaw-operator/docs/design.md`.

### Changed

- The minimum supported Rust version is 1.95 (kube 5.2 fixes RUSTSEC-2026-0600).

## [0.3.0] - 2026-11-24

### Added

- YAML `call: mcp`, behind the new `mcp` feature (included in `full`): a client for [Model Context Protocol](https://modelcontextprotocol.io/)
  servers, built on the official `rmcp` SDK. It speaks to servers over stdio (a child process) and Streamable HTTP,
  supports `tools/list`, `tools/call`, `prompts/list`, `prompts/get`, `resources/list`, `resources/read` and
  `resources/templates/list`, takes runtime expressions in `parameters` and in the HTTP `endpoint`, honours `timeout`,
  `protocolVersion` (default `2025-06-18`) and `client`, and outputs the JSON-RPC result. Any failure is a `runtime`
  error. Not available on wasm. The task definition's `with` gained `timeout`. See the tasks guide and
  `jackdaw-cli/examples/mcp`.

## [0.2.5] - 2026-11-09

### Changed

- Spans are named for what they do. Each span sets `otel.name`, which `tracing-opentelemetry` exports as its name, so a
  trace in Grafana, Jaeger or another OpenTelemetry backend reads `workflow shop/order@1`, `call charge`, `attempt 2`,
  `retry backoff 200ms`, `sleep 1h`, `run shipping`, `HTTP POST pay.example`, instead of `step` for every step. The
  `tracing` names (`workflow`, `step`) and their existing fields stay.
- A step's span covers the whole step: its `TaskStarted` event, the call, the journal write and its `TaskCompleted` or
  `TaskFaulted`. It records its position, call site, outcome, timeout, cache hit, child instance, and the sizes of its
  input and output. Task code now logs inside the step's `attempt` span (a child of the step span).
- A workflow started with `ctx.start`, and each instance `Engine::recover` resumes, is a trace of its own that follows
  from the span that started it (a started workflow used to appear under the starting step).
- `jackdaw_step_duration_seconds` has an `outcome` label.

### Added

- Spans for task attempts, retry waits, limit waits, journal writes, the steps replayed on resume (one `replay` span),
  signals, updates, queries and events sent to an instance, schedule ticks, lease renewal, recovery and replay checks,
  and the calls the engine makes (HTTP, scripts, shell commands, containers). Failures are marked with
  `otel.status_code = "ERROR"`.
- The YAML engine has spans: one per workflow run, one per task (nested as in the workflow, with its JSON pointer as
  `task.reference`) and one per `for` iteration, and it reports the same workflow and step metrics as Rust workflows.
- Every `Event` of a run is logged (target `jackdaw::event`) in the span it happened in, so it shows as a span event.
- `EngineBuilder::trace_payloads(max_bytes)`: step inputs and outputs on spans, truncated. Off by default.
- Feature `otel`: a listener request with a W3C `traceparent` header continues the caller's trace, and HTTP calls
  (`ctx.http`, YAML `call: http`) carry the current one on, through the propagator the application installs.
- Listener requests (HTTP and gRPC) have server spans.
- Metrics: workflow duration, running and resumed instances, continue-as-new, step timeouts, replayed steps, task
  attempt duration, heartbeat timeouts, cache hits and misses, limit waits, active tasks, store operation latency and
  errors, lease renewals and losses, delivered messages, emitted events, schedule ticks and lag, replay divergences,
  listener requests and jq evaluations.
- `jackdaw run --otlp-endpoint URL` sends the run's traces to an OpenTelemetry collector over OTLP/HTTP, and
  `--metrics-addr ADDR` serves its metrics for Prometheus (CLI feature `telemetry`, on by default).
- A guide chapter, `guide::observability`: the spans, their fields, the metrics, and Grafana queries.

### Fixed

- Spans and logs from blocking store calls (Redb) and from script output readers are in the span of the step that made
  them; they used to start traces of their own.

## [0.2.4] - 2026-11-06

### Added

- A workflow's input is its configuration. `#[derive(Config)]` (feature `config`) gives the input type of a workflow
  one command line flag per field, named after it, with the field's doc comment as help. `Option<T>`, `Vec<T>` and
  `bool` (a switch) are understood, `#[config(skip)]` leaves a field without a flag (nested structs still come from
  files and the environment), and `#[config(short = 'w')]` and `#[config(long = "..")]` name a flag.
- `jackdaw::config::Layers`: reads any serde type from defaults, files (`.toml`, `.json`, `.yaml`, `.yml`, by
  extension), environment variables (`PREFIX_NAME`, `__` for nested settings) and arguments, each overriding the ones
  before. Errors name the setting or the file.
- `jackdaw::runner::Program` (feature `cli`): `main` for a workflow. It reads the input from `--config` files, the
  environment (`<WORKFLOW>_` by default) and the derived flags, runs the workflow with a `Runner` and prints the output
  as JSON. It has `--config`, `--run-id`, `--quiet`, `--json`, `--plain` and `--restart` of its own. `Program::run`
  does the same for arguments and variables you give it, for tests.
- Features `config` (figment) and `cli` now includes it. A guide chapter, `guide::config`, covers the pattern.

### Changed

- The README, the crate documentation and all examples take their input from a `Config` struct.

## [0.2.3] - 2026-11-05

### Changed

- `jackdaw run` shows its progress through `jackdaw::runner`, from the run's events: a progress bar and a line per step
  on standard error on a terminal, plain lines when piped, and the result on standard output. New flags: `--quiet`,
  `--json` (one JSON object per event), `--plain`, `--id` and `--restart` (a run with an id continues, or returns its
  result if it finished). `--debug` shows what each step returned in addition to each task's input and cache use.
  Failures are reported on standard error, not standard output.

### Added

- `jackdaw::runner`: a `Runner` that runs a workflow as a program. `Runner::run` starts the run, continues one a crash
  stopped (reporting the steps already done as replayed), returns the stored output of one that finished, and refuses one
  that was started with other input or ended in failure unless asked to restart; `Runner::status` tells where a run is.
  What it shows is up to a `Reporter`: `Headless`, `Lines` (one line per step, with `.total(n)` and `.describe(..)`),
  `Json` (one object per event) and, with the new `terminal` feature, `Terminal` (a progress bar from `indicatif`).
  `Env::detect().kind()` picks one from where the program runs, and the new `cli` feature adds `RunnerArgs`
  (`--quiet`, `--json`, `--plain`, `--restart`) for `clap` programs. The default build gains no dependency. See the guide
  chapter `guide::runner`.
- `RunOptions::timeout`; `Lines::outputs` and `Terminal::outputs` (show what each step returned); `Terminal` shows how long
  each step took and which steps a resumed run did not redo, and `Terminal::in_group` / `label` / `group` let several runs
  share one display.
- A YAML run's events include its tasks (`TaskStarted`, `TaskCompleted`, `TaskFaulted`, `TaskRetried`) as they happen,
  not only its start and end; steps done before a resume are reported as replayed.
- `Engine::execute_with` with the id of a YAML instance the store already has continues it if it was running, or returns
  its stored outcome if it had ended, as for a Rust workflow (it used to fail with "already exists"). `Engine::purge`
  works for a finished YAML instance.
- `InstanceDetails::input`: the input a Rust workflow was started with.
- WebAssembly: the library builds for `wasm32-wasip2` (wasmtime, Spin, wasmCloud) and runs there. The native API, the YAML
  interpreter (`set`, `for`, `fork`, `switch`, `call:` of Rust tasks, ...) and the Redb store work, in a program that uses
  tokio's `current_thread` runtime. The new guide chapter `guide::wasm` says what works and what does not.
  - What needs a child process or an HTTP client is left out on wasm: `ctx.run_shell`, `ctx.run_script`,
    `ctx.run_container` and `ctx.http` (with `Shell`, `Script`, `ProcessOutput`, `Request` and `Response`) are not
    compiled, and YAML `run: shell`, `run: script`, `call: http` and remote catalogs fail with a message that says they
    are not available on wasm. The `http-client` feature does nothing there.
  - Building with `sqlite`, `postgres`, `docker`, `http-listener`, `grpc-listener` or `openapi` for wasm stops with a
    message that names the feature.
  - `#[task(blocking)]` tasks and Redb's reads and writes run where they are called, as wasm has no threads to hand them
    to.
- `just wasm` and a `WebAssembly (WASI)` CI job check the library for `wasm32-wasip2` and run example programs under
  wasmtime.

### Changed

- The dependencies that need an operating system (`sqlx`, `axum`, `tonic` and the gRPC crates, `bollard`,
  `openapiv3-extended`, `jsonschema`, `reqwest`) are declared for non-wasm targets only. Nothing changes for native
  builds, except that tokio's `rt-multi-thread` feature is now enabled on native targets whatever the features (it adds no
  crates), and the `yaml` feature no longer asks for it. tokio's `fs` feature is no longer enabled: files are read with
  `std::fs` on the blocking pool.

## [0.2.2] - 2026-11-02

### Added

- Named limits on how many task calls run at once. `#[task(limit = "name")]` (async or blocking, free functions and
  `#[tasks]` methods) names a limit, and `EngineBuilder::limit(name, permits)` defines it for every instance the
  engine runs. `EngineBuilder::blocking_limit(permits)` limits the blocking tasks that name none. Calls wait for a
  permit in order without holding a thread. A YAML workflow's `call:` of a Rust task waits for the task's limit too.
  `build` fails when a task names a limit the engine does not define.
- With the `metrics` feature, the `jackdaw_task_limit_waiting` gauge counts the calls waiting for each limit.
- An engine with leases logs a warning when its lease renewal runs late because the async runtime's threads were
  busy (for more than a quarter of the lease TTL). The warning points at code that blocks inside an async task, the
  usual cause, before another engine takes the instances over.

### Changed

- Each call of an async task runs as a tokio task of its own. The calls a workflow makes at once
  (`futures::try_join!`, `join_all`, `ctx.for_each(..).concurrency(n)`) used to share the workflow's tokio task, and
  so one thread; they now run in parallel. Dropping a call's future still stops it.

## [0.2.1] - 2026-11-01

### Fixed

- The YAML interpreter's HTTP listener passes path parameters under the names the route gives them, and adds the
  query string, for every method. It used to report the last path segment of a GET or DELETE as `petId`, whatever
  the route said, and drop a GET or DELETE body. Engine listeners and YAML listeners now build a request's input the
  same way.
- `#[catalog]` in a build without the `yaml` feature fails with one error that names the feature, instead of errors
  about missing `__private` items.
- The docs build without warnings when some features are off.
- YAML instances appear in `Engine::list`, `Engine::status` and `Engine::describe`, read from the YAML engine's
  stored events. Before, those saw only Rust instances.
- With a `PayloadCodec` (`EngineBuilder::codec`), the YAML interpreter's records go through it as well: event
  payloads (inputs, task results, outputs, published events) and checkpoint data. Before, only Rust instances'
  journals and history were encoded, and a YAML workflow's data was stored as plain JSON. Records written before
  still read.
- With leases on, the YAML interpreter's own store writes for an instance are checked against the lease, as a
  Rust instance's are. An engine that lost the lease has its writes refused. Before, a stalled engine could write
  until its next renewal noticed.
- `Engine::sweep` also purges finished YAML instances older than the retention period. It also deletes the events
  published on the engine, which are now kept in one store stream per day, after the same period.
- The YAML interpreter stamps every event and checkpoint it stores with the engine's clock. Some used to take the
  wall clock, so a custom or test clock gave an instance timestamps from two clocks.
- The YAML interpreter's own HTTP listener checks requests against the listen task's OpenAPI document, as engine
  listeners do. The operation is the document path that the listen URI's path ends with (`/api/v1/add` matches
  `/add`); without one, the body schema named by `resource.name` applies. A document that cannot be read is
  skipped with a warning.
- YAML instances are leased like Rust ones under `EngineBuilder::lease`. An engine takes the lease before it starts
  or resumes one, and renews it while the run lasts. `Engine::recover` skips an instance whose lease another engine
  holds. Before, two engines could both resume the same YAML instance. The YAML interpreter writes to the store
  directly, so its writes are not checked against the lease. An engine that loses a lease stops the run at its next
  renewal.
- YAML runs, the readers of a script's output, and listener servers keep the caller's `tracing` subscriber, as Rust
  workflows already did.
- A YAML `listen` task for events emitted on the engine follows more of the spec:
  - A string in `with` is a regular expression that the whole attribute must match.
  - A runtime expression in `with` is evaluated against the workflow's data, and its value is matched the same way.
  - `correlate` is supported. A `from` value must equal `expect`, or without `expect`, the value the first matching
    event gave.
  - A listen task that resumes after a restart also sees the events emitted since it first started. The engine keeps
    published events in the store for this.
  - A YAML `emit` task stamps `time` from the engine's clock.
  - Before, `with` matched only by equality, `correlate` was ignored, and an event emitted while the listening
    instance's engine was down was lost.

### Changed

- The library no longer prints. The YAML interpreter's trace, the lines a script task prints and listener startup
  are `tracing` events on the `jackdaw::yaml` target (see "Logs and traces" in the events chapter of the guide).
  Before, a YAML script task's output went to the process's stdout and stderr, whatever the application did.
  `set_yaml_trace` is deprecated and does nothing. The gRPC listener's request diagnostics and the OpenAPI caller's
  request lines are `DEBUG` logs.
- Engine OpenAPI listeners (`Listener::openapi`) check each request against its operation before a workflow
  starts:
  - required parameters;
  - the schemas of path, query and header parameters;
  - the JSON request body's schema, with `$ref`s into `components` resolved. An `openapi: 3.0` document's schemas are
    read as JSON Schema draft 4, a 3.1 one's as 2020-12.
  A request that does not match gets a `400` listing the problems. A document with an invalid schema is rejected
  when the listener is built. This adds the `jsonschema` dependency to the `http-listener` feature, without its
  default features (no remote `$ref`s, no C code). The listener docs now say to terminate TLS in a proxy or
  sidecar.
- The `jackdaw` CLI renders that trace as before, and now also prints warnings and errors from the library on stderr
  (everything with `--verbose`; `RUST_LOG` overrides).
- `console` is no longer a dependency of the library.
- CI checks the public API against the latest release with `cargo semver-checks`, and dependency licenses and
  sources with `cargo deny` (`deny.toml`).

## [0.2.0] - 2026-11-01

Jackdaw becomes a library first: durable workflows written in Rust, with the Open Workflow YAML interpreter as
an optional part of the same engine. The CLI is now a separate crate built on the library's public API.

### Added

- The `jackdaw::api` and `jackdaw::prelude` API: `Engine` and `EngineBuilder`; typed tasks and workflows with
  `#[task]`, `#[tasks]`, `#[workflow]` and `#[workflow_methods]`; `WorkflowContext` (`call`, `run`, `start`,
  `for_each` with a concurrency limit, `race`, `sleep`, `wait_for_event`, `wait_condition`, `continue_as_new`,
  `patched`, `now`, `random`, `uuid`, `emit`); signals, queries and updates; retries, timeouts, heartbeats and caching
  per step; `ExecutionHandle`; and the `ctx.http`, `ctx.run_shell`, `ctx.run_script` and `ctx.run_container` helpers.
- Durability: a journal per instance (a header plus an append-only log), replay with compile-time checks against
  non-deterministic calls, `Engine::resume`, `Engine::recover`, `Engine::replay_all`, durable timers, persisted
  events, idempotent starts (`execute_with_id`, `ExecuteOptions`), workflow deadlines, graceful `shutdown`,
  retention, and leases so several engines can share one store.
- Stores: `Redb`, `Sqlite` and `Postgres` behind the `Store` trait, and `PersistenceProvider`/`CacheProvider` for your
  own; `PayloadCodec` to encode what is stored.
- Schedules (`Schedule::cron`, `Schedule::every`, with catch-up and overlap policies), including YAML workflows'
  `schedule` blocks (`Schedule::from_workflow`).
- Catalogs with typed bindings (`#[catalog]`).
- Custom call types for YAML (`EngineBuilder::executor` and the `Executor` trait).
- `api::Listener`: the engine serves an OpenAPI document's operations or a gRPC service, each request starting a
  workflow (`EngineBuilder::listener`, `Engine::listener_addr`).
- YAML workflows on the same engine: `Workflow::from_yaml` and `Workflow::validate`, `ctx.run_definition`, YAML
  workflows that call Rust tasks, recovery of YAML instances after a restart, and `listen` tasks that receive events
  emitted on the engine (by `ctx.emit` or YAML `emit`).
- `jackdaw::testing::TestEngine`: a virtual clock, self-replay checks, simulated crashes, and fake tasks.
- Observability: `tracing` spans per instance and step, and `metrics` counters and histograms (`metrics` feature).
- Cargo features: `yaml`, `redb` and `http-client` by default; `sqlite`, `postgres`, `docker`, `openapi`,
  `http-listener`, `grpc-listener` and `metrics` on request; `full` for everything.
- `jackdaw::dsl`, the Open Workflow DSL 1.0.3 types, vendored from the Rust SDK (`just update-dsl` refreshes it).
- A guide in the rustdoc (`jackdaw::guide`) and runnable examples.
- `jackdaw visualize` now renders a workflow, and with `-i` the task states of a stored run.

### Changed

- **Breaking:** the project is a workspace of three crates. The library is published as `jackdaw-wf` (the name
  `jackdaw` on crates.io belongs to another project) and is still imported as `jackdaw`.
- **Breaking:** the YAML interpreter's types (`DurableEngine`, `DurableEngineBuilder`, the expression and context
  modules) are private; YAML workflows run through `Engine`.
- **Breaking:** the standard error types are the URIs the specification's DSL reference gives,
  `https://open-workflow-specification.org/spec/1.0.0/errors/<type>` (`api::error_types`); 0.1 raised
  `https://serverlessworkflow.io/dsl/errors/types/<type>`. A YAML `catch` still matches the older spellings.
- The YAML interpreter uses the engine's clock, saves a checkpoint when an instance starts, stores failures, and stops
  its runs when the engine is dropped.
- YAML HTTP and gRPC listeners fail the workflow when they cannot bind their port (before, the error was only logged),
  and the HTTP listener uses axum 0.8.
- `jackdaw run` prints its result when the output is not a terminal.
- The minimum supported Rust version is 1.94.
- **Breaking:** Redb stores use redb 4, whose file format replaces the one redb 2 wrote; a Redb database from 0.1
  cannot be opened.
- YAML is parsed with `serde-saphyr`, a pure-Rust parser, instead of the deprecated `serde_yaml` (and the
  unmaintained `unsafe-libyaml` under it).
- The documentation uses the specification's new name, the Open Workflow Specification (formerly Serverless Workflow),
  and links to open-workflow-specification.org and the `open-workflow-specification` GitHub organization.

### Removed

- The Python bindings.
- The `.ci` pipeline written as a jackdaw workflow, and its `just ci`, `ci-clean` and `ci-reset` recipes (CI runs on
  GitHub Actions).
- `serverless_workflow_core` as a git dependency (its models are vendored as `jackdaw::dsl`).

## [0.1.1] - 2025-12-31

The CLI release before the library refactor; see the GitHub release.

[Unreleased]: https://github.com/arminhammer/jackdaw/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/arminhammer/jackdaw/compare/v0.2.5...v0.3.0
[0.2.5]: https://github.com/arminhammer/jackdaw/compare/v0.2.4...v0.2.5
[0.2.4]: https://github.com/arminhammer/jackdaw/compare/v0.2.3...v0.2.4
[0.2.3]: https://github.com/arminhammer/jackdaw/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/arminhammer/jackdaw/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/arminhammer/jackdaw/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/arminhammer/jackdaw/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/arminhammer/jackdaw/releases/tag/v0.1.1
