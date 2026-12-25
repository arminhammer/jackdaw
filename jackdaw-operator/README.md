# jackdaw-operator

Everything in jackdaw that is specific to Kubernetes. `jackdaw` stays portable; this crate holds the Kubernetes work.

Status: early. The `WorkflowRun` API supports get, list (with `limit` and `continue`), watch, create and delete. The
`WorkflowTemplate` CRD and the pool controller scale a Deployment of workers per template. There is **no authentication**,
and TLS is optional (`JACKDAW_TLS_CERT`, `JACKDAW_TLS_KEY`).

```sh
cargo run -p jackdaw-operator -- postgres://user:password@localhost/jackdaw 127.0.0.1:8080
KUBECONFIG=/dev/null kubectl --server=http://127.0.0.1:8080 get workflowruns -A --watch
```

The web UI is at `http://127.0.0.1:8080/` (build it first: see [`web/`](../web/README.md)).

A run shows up when its id is `<namespace>.<name>`, for example `default.order-1`. A run with a generated id, such as one started from the web UI, shows up under that id in the namespace the server serves (`JACKDAW_NAMESPACE`). A run names a `WorkflowTemplate`
(see the [chart](../chart/README.md)), which fixes the workflow and the pool of workers that runs it:

```yaml
apiVersion: runs.jackdaw.dev/v1alpha1
kind: WorkflowRun
metadata: { name: order-1, namespace: jackdaw }
spec:
  templateRef: { name: order }
  input: { orderId: 8841 }
```

`kubectl ... apply --validate=false -f run.yaml` (there is no OpenAPI document yet). `kubectl delete` cancels a running
run and removes it.

Outside a cluster there are no templates, so no run can be created through this API; run the server in a cluster, where it
reads `WorkflowTemplate`s and scales their worker pools.

To run it in Kubernetes, see the Helm chart in [`chart/`](../chart/README.md).

See [`docs/design.md`](docs/design.md) for the full design.

## Planned scope

| Piece | What it is | Storage |
|---|---|---|
| `WorkflowRun` | One run of a Rust workflow, served as an aggregated API extension (`APIService`) | Postgres (the jackdaw store), not etcd |
| `WorkflowTemplate` | Binds a Rust workflow to the **pool of workers** that runs it (scaled from zero by the runs waiting). Defaults, retries and task profiles to come | CRD (etcd) |
| `CronWorkflow` | A schedule that creates `WorkflowRun`s from a template | CRD (etcd) |
| `WorkTask` | One requested task attempt, with an immutable spec. It exists exactly while the attempt is wanted | CRD (etcd), one per attempt |
| WorkTask reconciler | Converges one Pod per `WorkTask`, from the same image, with `restartPolicy: Never`. The candidate for Anvil verification | Kubernetes Pods |

The workflow itself is never defined in YAML. It is Rust code in a worker. A template only configures it.

## Spike: verify the WorkTask reconciler with Anvil

See [`docs/anvil-spike.md`](docs/anvil-spike.md) for the question list, the findings and the recommendation. Verus needs
its own toolchain, so any verified code lives outside the main workspace.

## Not planned

- **Container-level checkpointing (CRIU).** It is node-bound, privileged and fragile across hosts. Long tasks checkpoint
  at the application level instead: a small, durable progress record in the jackdaw store, resumed by the next pod.
