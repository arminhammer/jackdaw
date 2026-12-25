# jackdaw on Kubernetes: design

Status: draft, 2026-12-09. See [Implementation status](#implementation-status) for what exists.
"Decided" means settled in discussion. "Proposed" means a recommendation that is still open.

## Goals

- Run durable **Rust workflows** on Kubernetes with a control plane, workers, and one-off pods for heavy tasks.
- Ship **one binary and one image**. Roles are chosen by arguments.
- Make runs visible and controllable through Kubernetes (`kubectl get`, RBAC, `kubectl wait`).
- Keep runs **out of etcd**.
- Keep `jackdaw` itself portable. Everything Kubernetes-specific lives in `jackdaw-operator`.

## Non-goals

- Defining workflows in YAML for this feature. Workflows are Rust code in a worker. (The Open Workflow YAML interpreter
  in `jackdaw` is separate and unchanged.)
- A second storage backend. Postgres is the store.
- Container-level checkpointing (CRIU). See [Checkpointing](#checkpointing).
- Cloud-specific adapters (AWS, GCP, Cloudflare), a UI, drain-aware rollouts. These are possible later and are not part
  of this design. (A simple queue-depth scaler for worker pools **is** in scope: see [Worker pools](#worker-pools).)

## Decided

| # | Decision |
|---|---|
| 1 | The store is **Postgres**. |
| 2 | `WorkflowRun` is served as a **Kubernetes aggregated API** backed by Postgres, not by etcd. |
| 3 | `WorkflowTemplate` and `CronWorkflow` are **real CRDs** (few, human-written). |
| 4 | The branches of a fan-out run in a **`WorkTask` CR** that the operator turns into a **Pod** (not a Job) from the same image. The worker records the attempt in the store and the operator makes the CR, so workers need no Kubernetes permission. |
| 5 | The `WorkTask` reconciler is a candidate for **Anvil** verification, built in its own workspace. |
| 6 | All Kubernetes work lives in the **`jackdaw-operator`** crate. |
| 7 | Long tasks checkpoint at the **application level**. CRIU is out. |
| 8 | The server is **embeddable** as a library (`server` feature of `jackdaw`) as well as standalone. |
| 9 | A run's **configuration** (the workflow's input) can live in the `WorkflowTemplate`, and is merged with the same figment-based layering jackdaw already uses (`jackdaw::config::Layers`). |
| 10 | **`JsonSchema` is required, unconditionally**, on every workflow's input and on every signal and update argument type (queries take none). The API validates against these schemas. There is no feature gate and no second registration method. |
| 11 | Template config can be read from a **ConfigMap by reference** (`configFrom`), **in the template's own namespace only**. Arrays in a later layer **replace** earlier ones. |
| 12 | Decided 2026-12-19. A `WorkflowTemplate` owns a **pool of workers** for its workflow. The control plane creates the pool as a Deployment and scales it **between zero and N from the demand of runs**. A run is still a row in Postgres that a worker claims; it does not get its own pod. See [Worker pools](#worker-pools). |
| 13 | Decided 2026-12-19. **Scale to zero is done by the pool controller, not by KEDA or an HPA.** Only the controller knows which pods hold a lease, so only it can promise never to stop a pod mid-run. See [Scaling to zero](#scaling-to-zero). |
| 14 | Decided 2026-12-20. **Where a fan-out runs is decided by the context, not by the workflow**: a Pod in a cluster, a child process elsewhere, the worker itself for an engine that does not serve. Fan-outs (`for_each`) leave the worker by default; `.local()` and `.remote()` override it. There is no trait to implement. |

## Architecture

```
 kubectl / clients
        │
   kube-apiserver ──(APIService: runs.jackdaw.dev)──▶ control plane (Deployment, N replicas, stateless)
        │                                              ├ WorkflowRun API (aggregated), RBAC via SubjectAccessReview
        │                                              ├ jackdaw server (start, signal, query, ...)
        │                                              └ CronWorkflow controller
        │
   etcd: WorkflowTemplate, CronWorkflow, WorkTask, Pods
                                                       │
                                  Postgres  ◀──────────┼──────────────┐
                                  (journal, runs,      │              │
                                   task progress)   workers        task pods
                                                   (Deployment)    (same image,
                                                   Engine::serve()  --run-task)
                                                       ▲
                                  WorkTask reconciler ─┘  (own Deployment, single replica,
                                  creates one Pod per WorkTask        verified with Anvil)
```

In the diagram, "workers" are the pool of a template (decision 12): a Deployment that the control plane creates and
scales. Nothing deploys a worker by hand: there is no other way to get one, and a `WorkflowRun` always names a template.

**Proposed:** the control plane Deployment runs the `jackdaw-operator` binary, which embeds the `jackdaw` server as a
library. A plain `jackdaw server` (in `jackdaw-cli`) serves the same API without any Kubernetes façade.

## Resources

API groups are placeholders. One group and version cannot be both a CRD and an aggregated API, so there are two groups.

| Kind | Group | Stored in | Volume | Purpose |
|---|---|---|---|---|
| `WorkflowRun` | `runs.jackdaw.dev` | Postgres (aggregated API) | high | One run of a registered Rust workflow |
| `WorkflowTemplate` | `jackdaw.dev` | etcd (CRD) | low | Binds a Rust workflow to defaults, retry settings and task profiles |
| `CronWorkflow` | `jackdaw.dev` | etcd (CRD) | low | A schedule that creates runs from a template |
| `WorkTask` | `jackdaw.dev` | etcd (CRD) | one per remote task attempt | Desired state of one task attempt. It exists exactly while the attempt is wanted. |

### WorkflowTemplate

Configuration of a workflow that is defined in Rust. It never describes steps.

```yaml
apiVersion: jackdaw.dev/v1alpha1
kind: WorkflowTemplate
metadata: { name: process-order, namespace: shop }
spec:
  workflow: shop/process_order        # what the pool's workers register
  version: "1"                        # an exact version: runs of this template use it, and there is no discovery
  pool: { image: registry/orders:1.0, minReplicas: 0, maxReplicas: 10 }   # see Worker pools
  configFrom:                         # optional: ConfigMaps whose content is config, merged in order (later wins)
    - configMapRef: { name: shop-defaults, key: process-order.yaml }   # the key's extension picks the format
  config:                             # inline config: wins over configFrom. Part or all of the Rust input struct
    currency: EUR
    limits: { retries: 5 }
  taskProfiles:                       # what the profile names used in code mean in this cluster
    heavy: { image: self, resources: { cpu: "4", memory: 8Gi } }
    gpu:   { image: self, resources: { cpu: "8", memory: 32Gi, gpu: 1 }, nodeSelector: { pool: gpu } }
  retry: { maxAttempts: 3 }
  timeout: 2h
  serviceAccount: shop-tasks
status:
  schemaKnown: true                   # a worker has published the workflow's input schema (kept here)
  desiredReplicas: 2
  readyReplicas: 2
```

Code says what, the template says how. A task names a profile and no numbers:

```rust
ctx.call(RenderVideo, &req).on(K8s::pod().profile("gpu")).await?
```

### WorkflowRun

```yaml
apiVersion: runs.jackdaw.dev/v1alpha1
kind: WorkflowRun
metadata: { name: order-8841, namespace: shop }
spec:
  templateRef: { name: process-order }   # required: a run names a template, never a workflow or a worker
  input: { orderId: 8841 }               # optional: per-run overrides on top of the template's config
  cancel: false
status:
  phase: Pending | Running | Waiting | Succeeded | Failed | Cancelled
  waitingOn: ["timer 2026-12-10T09:00Z", "signal approve", "task render_video"]
  startedAt: ...
  completedAt: ...
  output: { ... }
  error: ...
```

- `create` writes a `Pending` instance in Postgres and returns the object. An existing name is `409 AlreadyExists`, and
  invalid input is rejected synchronously (422) against the input schema kept in the template's status. A template that
  has not learned its schema yet refuses the run with `503`.
- `delete` cancels the run, through a finalizer.
- Subresources: `signal`, `cancel`, `query/<name>`, `history`, and a read-only `status`.
- `status` is computed from the journal. There is no mirror and no sync loop.
- RBAC applies to `workflowruns` and each subresource through `SubjectAccessReview`.

### CronWorkflow

```yaml
kind: CronWorkflow
spec:
  templateRef: { name: process-order }
  schedule: "0 3 * * *"
  timezone: Europe/Berlin
  input: { batch: nightly }             # a layer above the template's config, like a run's input
  concurrencyPolicy: Forbid           # Allow | Forbid | Replace
  startingDeadlineSeconds: 300
  suspend: false
  successfulRunsHistoryLimit: 3
  failedRunsHistoryLimit: 5
```

A controller in the control plane syncs each `CronWorkflow` into the engine's existing `Schedule`. A store lease means
only one replica fires it. Fired runs are ordinary `WorkflowRun`s labelled with, and owned by, the `CronWorkflow`.
Status shows the last and next schedule times and the active runs.

### WorkTask

One attempt of a task that runs in a Pod of its own. The operator makes it and removes it; nobody writes one by hand. Built
in `jackdaw_operator::worktask`.

```yaml
kind: WorkTask
metadata:
  name: wt-5f0c2e0a9b6a5d7c8f3a1b2c4d5e6f70   # the id of the attempt in the store
  ownerReferences: [ { kind: WorkflowTemplate, name: pipeline } ]
spec:                                   # does not change
  template: pipeline
  task: process_shard
  run: pipeline-ab12c
  attempt: 1
status:
  phase: Running                        # Pending, Running, Succeeded or Failed
  podName: wt-5f0c2e0a9b6a5d7c8f3a1b2c4d5e6f70
  message: null                         # why, when it failed
```

## Worker pools

Decided 2026-12-19, built in `jackdaw_operator::{template, pool}`. A worker is not a thing you deploy next to the
operator. A `WorkflowTemplate` describes the pool of workers that runs its workflow, and the control plane creates that
pool and sizes it from the runs waiting for it. With nothing to do, a pool has **zero pods**. There is no other way to get
a worker: the chart has no list of them, and a `WorkflowRun` names a template.

A run is still a row in Postgres with a journal, and one worker holds it at a time under a lease. The worker program is
the one that always existed (`Engine::serve()`); what changed is who creates workers, and when.

```yaml
kind: WorkflowTemplate
spec:
  workflow: shop/process_order
  version: "1"
  pool:
    image: registry.example.com/process-order@sha256:abc...
    minReplicas: 0           # 0: scale to zero when idle. 1 or more: always warm, no cold start
    maxReplicas: 10
    runsPerReplica: 20       # target concurrent runs in one pod
    idleTimeoutSeconds: 300  # no pending or running runs for this long, then scale down to minReplicas
    startupLeadSeconds: 30   # start a worker this long before a parked run's timer is due
    resources: { requests: { cpu: "1", memory: 1Gi } }
    serviceAccountName: shop-workers
status:
  desiredReplicas: 2
  readyReplicas: 2
  schemaKnown: true
  inputSchema: '{"type":"integer"}'   # kept after the workers are gone
  lastActiveTime: "2026-12-19T10:00:00Z"
  nextWakeTime: "2026-12-20T09:00:00Z"   # the first parked run's timer
  message: "scaled to zero: 3 runs wait; the next timer is due at 2026-12-20T09:00:00+00:00"
```

**How it works**

1. A `WorkflowRun` with a `templateRef` is created. The API resolves the template (workflow and version), validates the
   input against the schema in the template's status, labels the run with the template and records it as `Pending`.
2. The **pool controller** (`kube::runtime::Controller` over the templates of the server's namespace) owns a Deployment per
   template, `<template>-pool`, owned by it. Each pass, every few seconds, it counts the pending and running runs of the
   template's workflow in the store and applies the Deployment with
   `desired = clamp(ceil((pending + running) / runsPerReplica), minReplicas, maxReplicas)`.
3. **A pool never shrinks while any run is pending or running.** Kubernetes chooses which pod of a Deployment to stop, and
   it could be one in the middle of a run. Only a pool with nothing active, for `idleTimeoutSeconds`, goes down to its
   floor. (`lastActiveTime` is rewritten at most once a minute, so the timeout is exact to within that.)
4. **The first schema.** While no schema is known the floor is one pod: it starts, registers the workflow, and the
   controller copies the input schema from the live worker catalog into `status.inputSchema` (and refreshes it whenever a
   worker publishes a different one). From then on runs are validated against it with no worker alive.
5. Pods start, register their workflow and claim runs under leases. On scale-down Kubernetes sends `SIGTERM`, the worker
   calls `Engine::shutdown`, which releases its leases, and another pod resumes any run from its journal. Steps in flight
   at that moment are retried: **at-least-once**, as for any worker crash.

Workers run as a non-root user with a read-only root file system and no Kubernetes API token, and read `DATABASE_URL`
from the Secret that the chart passes to the server (`JACKDAW_WORKER_DATABASE_SECRET`).

**Limits of this version**

- **A waiting run keeps its pool up unless the workers park it.** A worker that does not set
  `EngineBuilder::park_idle_after` holds a run that sleeps on a timer or waits for a signal, so it counts as running and
  the pool does not reach zero. See [Scaling to zero](#scaling-to-zero).
- **One namespace.** The server serves the templates and runs of one namespace (`JACKDAW_NAMESPACE`), with a namespaced
  `Role`, never a `ClusterRole`. The database Secret is read from that namespace by the workers.
- **Cold start.** The first run after an idle period waits for a pod to start (scheduling plus image pull). Set
  `minReplicas: 1` where that matters.
- **`runsPerReplica` is a target, not a limit.** The engine does not cap how many runs a worker holds at once (its
  concurrency limits apply to tasks, not to runs), so a worker takes every run it can claim.
- **Rollouts.** A new image version while runs are in flight is not worked out: the Deployment rolls, workers hand their
  runs over through the lease, and the version in the workflow id (`shop/order` v1) separates code versions, but a pool
  serves one version.
- **`pool.binary`.** Naming a file of the dynamic registry instead of an image is not built.

**Other consequences**

- Autoscaling is in scope, in the simple queue-depth form above. KEDA and HPA are rejected (decision 13).
- **`WorkTask` is still needed** for tasks that want different resources from the pool's pods (a GPU step in an otherwise
  light workflow). It may be needed less.

### Scaling to zero

**Built** (2026-12-19), in `jackdaw` and in the pool controller. The engine parks a run (see below), the stores keep a parked
run as a lease with no owner that runs out at its wake time, and `Control::demand` tells the controller how many runs are
ready, held and parked and when the first timer is due. Differences from the first sketch: there is no `Waiting` run
status (a parked run is still `running`, as `Status` has it), and a signal wakes a parked run because **the store's
`post_message` makes it claimable**, not because the API marks it pending.

Scale to zero is a property of the pool controller. A pool is at zero when `minReplicas` is 0 and nothing needs a worker.
The controller owns `spec.replicas` of the Deployment (server-side apply, field manager `jackdaw-operator`) and nothing
else writes it. KEDA or an HPA is rejected: they choose which pod to stop on scale-down, and the controller must be the
one to decide that no pod holds a run.

**Run states and what each means for the pool.** The run's status stays `running` while it waits; what changes is
whether a worker holds it. The store tells the controller (`Control::demand`):

| What the store shows | Holds a lease | Needs a worker now | Counts toward demand and idleness |
|---|---|---|---|
| **ready**: submitted and unclaimed, yielded by a stopped worker, or its lease ran out | no | yes | yes (`pending`) |
| **held**: a worker executes it, or waits for it | yes | yes | yes (`running`) |
| **parked**: waits for a timer or a signal, and no worker holds it | no | no, not until it is due | **no** |
| ended | no | no | no |

A parked run holds no lease and no pod, so it is safe for the pool to be at zero while it exists. A worker has to ask
for this: `EngineBuilder::park_idle_after(idle)` makes an engine park the runs it claimed with `serve()` once they have
had no step working for `idle` and wait only for a timer (due later than `idle`) or a signal. Without it a worker holds
its waiting runs, which then count as held, as before. A run is never parked while a task or a child workflow runs; a
**child** workflow that sleeps keeps its parent busy, so the parent's pool stays up.

**How a run is parked.** The engine stops the run's task, writes its journal, and exchanges its lease for one that has no
owner and runs out at the wake time (the earliest durable timer; for a signal, never). Nothing else changes in the
store: the claim query only offers instances whose lease has run out, so a parked run is not offered before then.
`post_message` (every signal and cancel) makes the lease run out at once, and `park` does the same for a message that
arrived while the owner still held the lease, so a message cannot be stranded. Any worker that claims the run resumes it
from its journal, as after a crash.

**Going down.** Unchanged: never while a run is pending or held; after `idleTimeoutSeconds` with neither, to
`minReplicas`. The idle clock restarts whenever a run is active.

**Coming up.** Three things wake a pool at zero, and the controller treats each as demand:

1. **A run is created.** It is ready, so demand is at least 1 on the next pass (at most 5 seconds).
2. **A signal arrives for a parked run.** `post_message` makes the run ready, so this is case 1. No worker has to be
   alive to receive it: the signal waits in the store.
3. **A timer comes due.** Each pass the controller reads the earliest wake time of the template's parked runs
   (`RunDemand::next_wake`). From `startupLeadSeconds` (default 30) before that time it keeps one worker running, so the
   pod is ready when the timer fires. If the pod starts late the run is late, never lost: the timer is in the journal and
   fires when a worker claims the run. The controller polls every 5 seconds, so the lead is exact to within that.

**Status.** `status.nextWakeTime` shows the first timer of the parked runs, and `status.message` says why a pool is the
size it is: "scaled to zero: 3 runs wait; the next timer is due at ...", "scaled to zero: 2 runs wait for a signal",
"warm for the timer due at ...", "starting workers: 1 of 3 ready".

**Safety.** A pool reaches zero only when no run is held, so no step is interrupted by it. The remaining at-least-once
case is a pod that dies on its own, as before. If the wake-up fails (no capacity, image pull error), `readyReplicas` stays
below `desiredReplicas` and the template reports it in `status.message`.

**Limits.**

- A worker that does not set `park_idle_after` keeps its waiting runs, so the pool never reaches zero for them.
- Only runs a worker claimed with `serve()` are parked, not those started with `execute()`.
- A store has to support parking (in-memory, SQLite and PostgreSQL do). Others keep their waiting runs held.
- `Control::demand` counts runs by lease, over the offered instances of one workflow; it does not distinguish a run
  held while it waits from one held while it works.

## Task execution

Built (2026-12-20) in `jackdaw::api::remote` (the engine side) and `jackdaw_operator::worktask` (the operator side).

**What leaves the worker.** The items of a fan-out (`ctx.for_each`) run outside the worker's process by default, in a
worker that serves runs. `.local()` keeps a fan-out in the worker, and `.remote()` sends a single `ctx.call` out. Retries,
timeouts, the cache, the limits and the journal stay in the worker; only the call of the task's own code moves. The
`futures::join!` and `try_join!` branches are invisible to the engine, so they stay unless marked `.remote()`.

**Where it goes is decided by the context** (`RemoteMode`, from `EngineBuilder::remote_mode` or `JACKDAW_REMOTE`):

| Context | Where a remote task runs |
|---|---|
| `kubernetes` (the pool controller sets it on workers) | a Pod of its own, from a `WorkTask` |
| `subprocess` (a worker that serves, outside a cluster) | a child process of the same program |
| `in-process` (an engine that does not serve, tests) | the worker, as an ordinary task |

**In a cluster** a worker needs no Kubernetes permission, because the store is the channel:

1. The worker records a task attempt in the store (`task_attempts`: the input, the task, the run, the attempt number) and
   waits for its answer. The id is derived from run, step and attempt, so recording it again after a crash is harmless.
2. The operator reads the attempts and makes a `WorkTask` for each, and a Pod named after it, owned by it, with
   `restartPolicy: Never`. The Pod is the pool's image and entrypoint with `JACKDAW_TASK_ATTEMPT=<id>`; the program's
   `Engine::serve` (or `run_task_if_requested`) sees that, runs the one attempt and ends.
3. The Pod reads the input from the store, runs the task and writes the answer (**the first answer for an attempt
   wins**), a result or the task's own failure.
4. The worker sees the answer and continues. It removes the attempt; the operator sees that and removes the `WorkTask`,
   and garbage collection removes the Pod. A step that is cancelled or times out removes the attempt the same way.

A Pod that fails without an answer (OOM-killed, evicted, an image that cannot be pulled) is answered by the operator with
a **retryable** failure, so the step's retry policy decides what next. A Pod that is lost while its attempt is wanted is
made again. So a task runs **at least once**; side effects of a duplicate run are the task author's concern, as for any
retried task. An attempt that no template can run (no `WorkflowTemplate` for its workflow and version) is failed for good.

Consequences of a bare Pod instead of a Job:

- Retries are jackdaw's. The Job retry and TTL features are not needed.
- Every attempt pays for a Pod start (scheduling and the image pull), a few seconds. That suits heavy or isolated work and
  is the price of splitting a fan-out, which is why `.local()` exists.
- A Pod is as big as the pool's `resources`; there is no per-task size yet.
- Tasks in a stateful `#[tasks] impl` cannot be rebuilt in a fresh Pod. Today they would fail there as the task is not
  registered by the program that the Pod runs; they should be refused when the worker registers.

## Run configuration

A workflow's input is its configuration. `jackdaw::config` already reads that input from layered sources with
[figment](https://docs.rs/figment) (`Layers`): serde defaults, then files, then environment variables, then flags, and a
later source wins setting by setting. On Kubernetes the same idea applies, with a different set of layers, and the
**template's `config` is one of them**.

| Layer, lowest first | Source | In the CLI |
|---|---|---|
| 1. defaults | `#[serde(default)]` in the Rust input struct | same |
| 2. template `configFrom` | ConfigMaps, in the order listed | config files (`--config`) |
| 3. template `config` | `WorkflowTemplate.spec.config`, inline | (a config file) |
| 4. run input | `WorkflowRun.spec.input`, or `CronWorkflow.spec.input` | flags |

`configFrom` before inline `config` follows the Kubernetes convention (`envFrom` is overridden by `env`).

There is deliberately **no environment layer** on the server. The input is journaled, and "a workflow that reads the
environment itself hides an input from its journal and from replay" (the jackdaw config guide). A worker's own
environment must not leak into a run.

**How it is resolved.** At `create`, the control plane merges layers 2 to 4 with figment, deep-merging nested objects
(a run can override `limits.retries` and keep the template's other limits). **Arrays are replaced, not appended**: a
`tags: [a]` in a later layer yields `[a]`, whatever an earlier layer said. It does this **untyped**, because the control
plane does not have the workflow's Rust type. The existing API is enough:
`Layers::new().args(map_1).args(map_2)...load::<serde_json::Value>()`. Two small additions make it clearer:
`Layers::layer(value)` and `Layers::text(format, content)`, which parses a string by its format. The `config` feature
(which brings in figment) is a dependency of the operator crate.

**ConfigMap references.** A `configMapRef` names a ConfigMap in the template's own namespace (a reference cannot cross namespaces) and a `key`. The key's
extension (`.yaml`, `.yml`, `.json`, `.toml`) picks the parser, exactly as `Layers::file` does for files. The control
plane reads the ConfigMap **when the run is created** (each fire, for a `CronWorkflow`), and records its name, key and
`resourceVersion` in the run's snapshot. Changing the ConfigMap later does not affect runs in flight. A missing
ConfigMap or key is an error unless the reference says `optional: true`. The template's `Valid` condition reports it.
ConfigMap size limits (1 MiB) apply. Secrets are **not** supported here, for the reason below.

**Validation, synchronously at create, always.** `JsonSchema` is **required** on the input type of every workflow (see
below). Workers publish each schema to the registry (jackdaw already derives these with `schemars` for catalog
entries, `api/catalog.rs`). The control plane validates the merged value against it and returns a `422` that names the
field. There is no deferred check.

*How it is enforced (implemented in `jackdaw`).* The bound is on the trait itself, in every build, with no feature gate:

```rust
pub trait WorkflowDef: ... {
    type In: Serialize + Payload;
    fn input_schema() -> serde_json::Value { /* schema_for!(Self::In) */ }
    ...
}

/// DeserializeOwned + JsonSchema + Send + 'static, implemented for every type that has them.
pub trait Payload: DeserializeOwned + JsonSchema + Send + 'static {}
```

`SignalHandler::new` and `UpdateHandler::new` require `A: Payload` and keep the argument's schema (`handler.schema()`).
A workflow input, signal argument or update argument without `#[derive(JsonSchema)]` does not compile. The error points
at the parameter and names the missing `JsonSchema` (see `tests/rust/ui/misuse_unschematised_*.stderr`). The unconditional
bound avoids the problem of a feature-gated one: Cargo unifies features across a build, so a bound that appeared only
under `server` would break every workflow in the dependency tree, including third-party crates.

The signal, update and query subresources of the control plane validate their payloads against these schemas, so a bad
payload is a `422` at the API boundary and never reaches the workflow. Queries take no argument, so only signals and
updates are validated.

It is a **breaking change** for existing users of `jackdaw` and was made without a compatibility path: no feature flag, no
second registration method. The crate version is not bumped yet. `jackdaw` re-exports `schemars` (`jackdaw::schemars`) and
enables its `chrono04` and `uuid1` features, so `DateTime<Utc>` and `Uuid` fields work, and users need no extra
dependency (`#[schemars(crate = "jackdaw::schemars")]` points the derive at the re-export). The YAML path already
demanded the same schemas for Rust workflows called from YAML (`api/catalog.rs`). `Out` is not required for now. An output
schema could document `status.output` later.

A template's `Valid` condition checks the keys that `configFrom` and `config` set, against the same schema, without
requiring the keys a run will supply. A ConfigMap that is edited into an invalid state is caught at the next `create`.

**What is journaled.** When a worker claims the run it deserializes the merged value into the real input type, which
applies serde defaults and does the final type check. It journals that **materialized** input, which is what
`Program` already does with `--run-id`. The run also journals a **snapshot** of its resolution: template name,
generation and the image digests and profiles it resolved. Editing a template never changes a run in flight, and replay
sees the same configuration and task settings it saw the first time. A repeated `create` with the same name and a
different resolved input is refused, as `--run-id` refuses different input without `--restart`.

**Provenance (optional).** figment records which provider set each value. Keeping that map in the snapshot lets
`kubectl describe workflowrun` show "`limits.retries`: 5, from the template" or "from the run".

**Secrets do not belong in `config`.** The resolved input is journaled, returned by the API in `spec.input` and shown
in history. Put credentials in Kubernetes `Secret`s, mounted or injected into the worker and task pods, and put only the
secret's *name* in the config.

Precedence for task settings (profiles) is separate: defaults in code, then the template's `taskProfiles`, then per-call
overrides in code. Profiles are resolved at run start and snapshotted too.

## Checkpointing

- **Workflow level.** The journal is the checkpoint. A Rust future cannot be snapshotted, so replay re-runs the function
  against the journal. Long-lived runs use `continue_as_new`, which prunes older runs. The server should expose journal
  length per run and warn about long ones.
- **Task level.** `ctx.heartbeat(progress)` and `ctx.last_heartbeat()` exist, but progress is in memory only. For task
  pods it must be durable:
  - a `task_progress` table in Postgres, keyed by instance and step (not attempt), with coalesced writes
  - writes fenced by an epoch that a starting pod takes, so a zombie pod cannot overwrite newer progress
  - `heartbeat_timeout` reads a last-beat timestamp from the store instead of an in-process channel
  - a new `async fn checkpoint(state)` that returns after the write is durable
  - progress stays small (about 64 KB). Large partial output goes to object storage, and the checkpoint holds a pointer.
  - the task must be written so that work after a checkpoint is safe to repeat. `TaskContext` carries an
    `idempotency_key` for this.
- **Not planned:** CRIU. It is node-bound, privileged and fragile across hosts.

## The aggregated API

Built in `jackdaw-operator::api` on axum. The kube-apiserver proxies requests to the control plane over HTTPS.

Required:

- discovery for the group, the version and the resources
- get, list, create and delete with the API conventions (`Status` errors, full `ObjectMeta`, label selectors,
  `kubectl apply` annotations)
- `Table` output for `kubectl get`
- authentication through the front-proxy client certificate, authorization through `SubjectAccessReview`
- a serving certificate and the `caBundle` on the `APIService` (cert-manager or self-signed)
- watch, with a monotonic `resourceVersion` and no lost final states (done, see Implementation status)
- namespaces: runs are keyed by `(namespace, name)`
- optional later: OpenAPI, for `kubectl explain`

Risks:

- If the control plane is down, discovery degrades and namespace deletion hangs. Run several replicas.
- Garbage collection resolves owners through this API, so a wrong `404` for an existing run deletes its dependents.
  Uids are stable and errors are honest (`503` is safe, `404` is not).

## Verification with Anvil

Spike results are in [anvil-spike.md](anvil-spike.md). Summary:

- The reconciler's CR is `WorkTask`, because ESR requires the CR's spec to be immutable.
- Anvil models `Pod` but not `Job`. The Pod model lacks `restartPolicy`, so we add it.
- The proofs assume consistent `get` and `list`, `resource_version` conflicts, unique uids and owner-reference
  garbage collection. They do **not** assume watch.
- Assume a single reconciler replica.
- The verified code lives in its own workspace (Verus needs its own toolchain, and Anvil pins old `kube` and
  `k8s-openapi`). CI must run `cargo verus verify`, and the shipped binary is built with `--no-verify`.
- Proof cost is high (about ten lines of proof per line of code in the existing controllers).

Next step: vendor Anvil at a pinned commit, add `restartPolicy`, and write the model and exec reconciler for the create
path without proofs. Decide on the ESR proof after seeing the size.

## Changes needed in `jackdaw`

| Change | Needed by |
|---|---|
| `Pending` instance state, `Engine::submit`, and `Engine::serve()` (claim pending instances, adopt expired leases) | the control plane, workers. **Done** (see Implementation status). |
| Release leases on graceful shutdown | rolling updates. **Done.** |
| `server` feature: API handlers written against a `Control` trait, mountable `Router`s | embedding and standalone. **First slice done** (see Implementation status). |
| Worker registry (workflows, versions, tasks) with heartbeats | validation at create time, template `Valid` condition |
| `TaskTarget::Remote` and `.on(K8s::pod().profile(..))` | task pods |
| Task mode (`--run-task`, `--attempt`) and `run_task_if_requested()` | task pods |
| Persistent task progress, epoch fencing, store-based `heartbeat_timeout`, `ctx.checkpoint()` | checkpointing |
| Conditional journal append (expected sequence) | stores without leases (optional here) |
| `/healthz` and `/readyz` | Kubernetes |
| Require `JsonSchema` on workflow inputs and on signal, update and query argument types (unconditional, via the `Payload` trait). **Done.**, re-export `schemars`, and publish each schema to the registry | create-time and subresource validation. This is a breaking change (0.4.0). |
| `EngineBuilder::park_idle_after`, `PersistenceProvider::{park, claim_summary}` (parked runs are leases with no owner that run out at the wake time), `post_message` waking a parked run, and `Control::demand` | scaling to zero with waiting runs. **Done.** |
| `Layers::layer(value)` and `Layers::text(format, content)`, and use of the `config` feature in the server | template and ConfigMap config merging |

## Implementation status

Done, in `jackdaw` 0.4.0 (unreleased):

- `JsonSchema` required on workflow inputs and signal and update arguments.
- `Engine::submit(&WorkflowId, Option<&str>, input)`: records a `Pending` instance without running it. It is idempotent on
  the id, and a control plane need not register the workflow.
- `Status::Pending`. `Engine::recover` claims pending instances as well as resuming running ones (`Recovery::started`).
  A worker without the workflow leaves the instance alone, and the lease decides between workers that have it.
- `Engine::serve()` (needs a lease): a full read at start and every five minutes, and between them a store query for
  claimable instances (`offer`, `yield_lease`, `list_claimable` on `PersistenceProvider`; the lease table is the work
  queue, with a plaintext `workflow` column, because a `PayloadCodec` hides the journal). Done for the in-memory,
  SQLite and PostgreSQL stores. redb returns `None` and gets the full read at every tick.
- `Engine::shutdown` yields the engine's leases (the instances stay on offer).
- `WorkflowId::new`.

Known gaps in what is done:

- The claim query and the change feed are tested against a live PostgreSQL when `DATABASE_URL` is set. Instances an engine started on its own (`Engine::start`, YAML) and children are not offered; the five
  minute full read covers a crashed engine's `start`ed instances only if they were offered when launched, which root
  instances are when the engine has a lease.
- **Queries for a `Pending` instance** have nothing to answer them until a worker claims it. Signals and cancel are
  posted to the store and delivered after the claim (`Engine::signal_instance`, `cancel_instance`).
- **YAML instances** are not submitted or claimed this way. Whether shutdown releases their leases is untested (the YAML
  engine mirrors each run into a registered instance, so it probably does).

- `jackdaw::server` (feature `server`): `Control` (submit, get, list, signal, cancel), implemented by `Engine`, and
  `router(Arc<dyn Control>)`, a JSON API (`/v1/runs`, `/v1/runs/{id}`, `.../signals/{name}`, `.../cancel`).
  `Engine::signal_instance` and `cancel_instance` post to the store for instances another engine runs or will run,
  which closes the "untyped signal and cancel for Pending" gap. `Error::NotFound`.

- Worker registry: serving engines publish `WorkerInfo` (workflows with input, signal and update schemas) as a store
  record (`__jackdaw_worker__/<engine id>`), renewed every 10 s and live for 30 s. `Control::workflows`/`workers`.
  `submit` and `signal` validate against the registered schema (`jsonschema`, draft 2020-12); with no live worker the
  request is accepted unchecked, because a rollout can leave none for a moment. The MCP server adds one start tool per
  registered workflow. Not yet: version-capability queries ("does any live worker run version N?") beyond the catalog,
  a `Valid` condition for templates, queries on a workflow, and a notification when the tool list changes.
- `jackdaw::server::mcp` (feature `mcp-server`): the same `Control` as MCP tools (`submit_run`, `get_run`, `list_runs`,
  `signal_run`, `cancel_run`), at `/mcp` on the router and over stdio. Every new `Control` operation must get a tool.

- Change feed (`record_change`, `list_changes`, `current_revision`; `Control::changes`, `GET /v1/changes`, MCP
  `list_changes`). One counter row, updated in the same transaction as the run's row, makes revisions visible in commit
  order. It is bumped when a run appears or changes status, not per step, so the row is not a bottleneck for journal
  writes. Each run has one row (its latest change, or a tombstone), so there is no event log to compact. A run's lease is
  kept until its end is recorded, so a crash in between is repaired by the next claim.
- `jackdaw-operator::api`: discovery, get, list, watch, create, delete and `Table` for `WorkflowRun`, tried with
  `kubectl` 1.34 against PostgreSQL (with `--validate=false`: there is no OpenAPI document yet). A run is a resource when its id is `<namespace>.<name>`, or a valid name without a namespace, which is then a run of the namespace the server serves (so the runs the UI starts are visible too). `status.phase` is `Pending`, `Running`,
  `Succeeded`, `Failed` or `Cancelled`.

Known gaps in the watch and the API:

- A watch is level-based: states that come and go between two looks are not delivered.
- Every watcher polls the store (500 ms). `LISTEN`/`NOTIFY` and a shared watch cache are not written.
- Tombstones are never removed. A deleted name that is reused between two looks shows as `ADDED` without the `DELETED`.
- A `DELETED` object has no uid. No label selectors, bookmarks or `sendInitialEvents`.
- `limit` and `continue` page by id from the run index. A page is read from the store as it is then, not as it was at
  the first page (the watch from the first page's `resourceVersion` makes up the difference), and can hold fewer than
  `limit`.
- With leases off, or for a YAML run, a change whose recording fails is not retried.
- Create is a plain Kubernetes create: an existing name is `409 AlreadyExists`, whatever its spec. `spec.templateRef` is
  required and the workflow and version come from the template. `dryRun`, `ownerReferences` and `finalizers` are
  refused, so `CronWorkflow` ownership needs `ownerReferences` first.
- Delete removes an ended or unstarted run at once. A running one is cancelled, shows `deletionTimestamp` and the
  `runs.jackdaw.dev/cancel` finalizer, and is removed by the worker that ends it. With no worker for its workflow it
  stays terminating. A running YAML run cannot be deleted.
- Not yet: `update` and `patch` (so `spec.cancel`, relabelling, and applying a changed manifest do not work), label
  selectors, `Waiting` phase and `waitingOn`, `output` and `error` in status, subresources, authentication (the
  front-proxy client certificate, and `SubjectAccessReview`), and OpenAPI.
- Done: TLS (`jackdaw_operator::tls`, from `JACKDAW_TLS_CERT` and `JACKDAW_TLS_KEY`; the certificate is read once), and
  registration as an `APIService` by the chart (`tls.enabled` and `apiService.enabled`, with a Helm-generated or a
  cert-manager certificate). Registered without authentication, it is opt-in.

- Web UI (`web/`, `jackdaw::server::ui`) over the JSON API, with `Control::history` for each run's timeline.

Lists are paged (`after` and `next`) and counted from a run index that the in-memory, SQLite and PostgreSQL stores keep
beside the change feed; Redb reads every instance.

Gaps in the server so far: no authentication (put a layer in front), no queries or updates, and no event stream.

- `jackdaw-operator::{template, pool}`: the `WorkflowTemplate` CRD (`chart/crds/`, generated by `mise run crd` and checked
  by a test), the pool controller (`kube` 5) and create-from-template. The scaling rule and the Deployment it applies are
  unit-tested; the controller against a cluster is covered by the kind test (`mise run test-kind`) only.

Scale to zero with waiting runs is built: workers that set `park_idle_after` let go of runs that only wait, the
controller wakes the pool for a timer `startupLeadSeconds` ahead, and a signal wakes a parked run through the store
(unit-tested, and tested against the in-memory, SQLite and PostgreSQL stores; the pool against a cluster is not).

Not started in `jackdaw-operator`: `CronWorkflow`, `WorkTask` and its reconciler, and task pods.

## Operations

- **Health and shutdown:** readiness reflects store connectivity. SIGTERM calls `Engine::shutdown(grace)`, then releases
  leases so other pods adopt the runs immediately.
- **Metrics:** Prometheus through the existing `metrics` feature, plus OTLP through `otel`.
- **Rollouts:** the registry shows which workflow versions have capable workers. Removing a version that has live
  instances strands them, so run a worker of the old version until they finish. Automating this is out of scope.
- **Migrations:** several versions share one database during a rollout, so migrations must be backward compatible for
  one version.
- **RBAC:** the control plane needs `create`, `get`, `list` and `delete` on `WorkTask`s, `get` and `list` on
  templates and cron workflows, `get` on `ConfigMap`s **in tenant namespaces only**, through a namespaced `Role` and `RoleBinding`, never a `ClusterRole`, and `TokenReview` and `SubjectAccessReview`. The reconciler needs `create`, `get`
  and `delete` on Pods. Workers and task pods need no Kubernetes permissions beyond the Postgres secret.

## Crates

| Crate | Role |
|---|---|
| `jackdaw` | engine, `server` feature, adapters |
| `jackdaw-macros` | proc-macros |
| `jackdaw-cli` | `jackdaw`, including `jackdaw server` |
| `jackdaw-operator` | aggregated API, CRDs, cron controller, the control-plane binary for Kubernetes |
| verified reconciler (own workspace, **proposed** location `jackdaw-operator/verified/`) | `WorkTask` reconciler, built with Verus |

## Phasing

1. Server API, `Pending` state, `serve()`, lease release on shutdown.
2. Task mode and `WorkTask` creation. A plain, unverified reconciler first, then the Anvil spike follow-up.
3. Durable task progress and `ctx.checkpoint()`.
4. `WorkflowRun` aggregated API (without watch first), then watch.
5. `WorkflowTemplate` with config merging, resolution and snapshotting, then `CronWorkflow` with its controller.

Each phase delivers something usable without the later ones.

## Open questions

- API group names and the domain.
- Whether the control plane binary is `jackdaw-operator` embedding the server (proposed) or a separate server
  Deployment plus an operator.
- Authentication for non-Kubernetes clients of the server API (a static token at first).
- Whether stateful `#[tasks]` impls are rejected at compile time for remote use, or rebuilt from configuration.
- Whether a debug retention window for finished `WorkTask`s is worth the risk of a recreated Pod (it would re-run the
  task, since the spec still says it is wanted).
