# jackdaw Helm chart

Installs the jackdaw server (`jackdaw-operator`: web UI, HTTP and MCP APIs) and, optionally, your workers, over a shared
Postgres database.

> **The server has no authentication and no TLS.** Anyone who can reach its Service can start, signal, cancel and delete
> runs. Keep the Service cluster-internal, or put an authenticating proxy in front of it. Restrict who in the cluster
> can reach it with a NetworkPolicy.

## Install

The server image is not published yet, so build it and push it to a registry your cluster can pull from:

```sh
docker buildx build -f jackdaw-operator/Dockerfile -t registry.example.com/jackdaw-operator:0.4.0 --push .
```

With your own database:

```sh
kubectl create secret generic jackdaw-database --from-literal=url='postgres://user:password@host:5432/jackdaw'
helm install jackdaw ./chart \
  --set image.repository=registry.example.com/jackdaw-operator \
  --set database.existingSecret=jackdaw-database
```

To try it out, with a throwaway Postgres in the cluster:

```sh
helm install jackdaw ./chart \
  --set image.repository=registry.example.com/jackdaw-operator \
  --set postgresql.enabled=true
```

Then `kubectl port-forward service/jackdaw 8080:8080` and open <http://127.0.0.1:8080/>. `helm test jackdaw` checks that
the server answers.

## Workers

Workflows are Rust code in your own program; the chart runs the images you list under `workers`, with `DATABASE_URL`
set. The program connects to that database, registers its workflows and serves:

```rust
let engine = Engine::builder()
    .store(Postgres::connect(&std::env::var("DATABASE_URL")?).await?)
    .lease(Duration::from_secs(30))
    .workflow::<Order>()
    .build()?;
// Kubernetes stops a pod with SIGTERM.
let mut terminate = signal(SignalKind::terminate())?;
tokio::select! {
    served = engine.serve() => served?,
    _ = terminate.recv() => {}
}
// Give up the leases, so that another worker takes the runs over at once.
engine.shutdown(Duration::from_secs(20)).await;
```

```yaml
workers:
  - name: orders
    image: registry.example.com/orders-worker:1.0.0
    replicas: 2
```

`podSecurityContext` and `securityContext` apply to the server only. Give a worker its own `securityContext`.

## Test

`mise run test-kind` builds the images, starts a one-node Kubernetes cluster (the `kindest/node` image, run with
testcontainers), installs the chart and uses it: a run completed by two workers, the UI, MCP, `helm test`, an upgrade,
pods stopping, and a second release over your own Secret. It needs `helm` and a Docker or Podman API that runs
privileged containers, and removes the cluster when it ends. The worker it deploys,
[`worker.rs`](../jackdaw-operator/tests/kind/worker.rs), is the program above with one workflow.

## Values

See [`values.yaml`](values.yaml); each is explained there.

## Not in the chart

- **The `WorkflowRun` Kubernetes API is not registered with the cluster** (no `APIService`), so `kubectl get
  workflowruns` does not work against your cluster. The API server only forwards to an aggregated API over TLS, and the
  server has neither TLS nor authentication yet.
- No Ingress, for the same reason.
- No CRDs: `WorkflowTemplate` and `CronWorkflow` are not implemented.
