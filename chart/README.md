# jackdaw Helm chart

Installs the jackdaw server (`jackdaw-operator`: web UI, HTTP and MCP APIs, the `WorkflowRun` API and the controller that
runs your workers) over a Postgres database.

> **The server has no authentication.** Anyone who can reach its Service can start, signal, cancel and delete runs.
> Keep the Service cluster-internal, or put an authenticating proxy in front of it. Restrict who in the cluster can
> reach it with a NetworkPolicy. TLS is optional: see [`kubectl get workflowruns`](#kubectl-get-workflowruns).

## Install

The server image is not published yet, so build it and push it to a registry your cluster can pull from:

```sh
docker buildx build -f jackdaw-operator/Dockerfile -t registry.example.com/jackdaw-operator:0.4.0 --push .
```

With your own database:

```sh
kubectl create namespace jackdaw
kubectl -n jackdaw create secret generic jackdaw-database --from-literal=url='postgres://user:password@host:5432/jackdaw'
helm install jackdaw ./chart --namespace jackdaw --create-namespace \
  --set image.repository=registry.example.com/jackdaw-operator \
  --set database.existingSecret=jackdaw-database
```

To try it out, with a throwaway Postgres in the cluster:

```sh
helm install jackdaw ./chart --namespace jackdaw --create-namespace \
  --set image.repository=registry.example.com/jackdaw-operator \
  --set postgresql.enabled=true
```

Everything lives in the `jackdaw` namespace (`--namespace jackdaw`, and `-n jackdaw` for kubectl; the examples below leave it out of `helm` and
`kubectl` for brevity). Then `kubectl -n jackdaw port-forward service/jackdaw 8080:8080` and open <http://127.0.0.1:8080/>. `helm -n jackdaw test jackdaw` checks that
the server answers.

## Reaching the server through a gateway

With a Gateway API gateway (Istio's, for example), the chart attaches an `HTTPRoute` to it:

```sh
helm upgrade --install jackdaw ./chart ... \
  --set route.enabled=true --set route.hostname=jackdaw.example.com \
  --set route.gateway.name=main --set route.gateway.namespace=istio-ingress --set route.gateway.sectionName=https
```

The gateway, its listener and the DNS record for the host name are the cluster's. The route allows every method and
path, and the server has no authentication of its own: put access control in front of it. With `tls.enabled` the chart
also creates an Istio `DestinationRule`, so that the gateway talks TLS to the server (`route.istio.backendTls=false`
turns that off). The host name is added to the names `/mcp` accepts.

## `kubectl get workflowruns`

The `WorkflowRun` API is an aggregated API: the cluster's API server forwards `runs.jackdaw.dev` to the server, and
`kubectl` then sees runs like any other resource. The API server forwards over TLS only, so enable both:

```sh
helm install jackdaw ./chart ... --set tls.enabled=true --set apiService.enabled=true
kubectl get workflowruns -A
```

Helm generates a CA and a certificate for the Service's DNS names (`jackdaw.<namespace>.svc` and the shorter forms), keeps
them in the `<release>-tls` Secret and puts the CA in the `APIService`. An upgrade reuses the Secret. To renew, delete
the Secret, upgrade, and restart the server (`kubectl rollout restart deployment/jackdaw`): it reads the certificate
once. `tls.validityDays` sets the lifetime (10 years unless set).

To let [cert-manager](https://cert-manager.io) (which you install) issue the certificate instead, add
`--set tls.certManager.enabled=true`. The chart then creates a self-signed issuer, a CA and the serving certificate, and
cert-manager injects the CA into the `APIService`. It renews the certificate, but the server still has to be restarted
to load it. cert-manager cannot be used with Let's Encrypt here: the API server connects to a private `.svc` name.

What this does not do yet: **the server does not authenticate callers**. The API server authenticates and authorizes
the users of `kubectl` (RBAC) before it forwards, but the server does not check that a request came from it, so anyone
who can reach the Service directly is still not checked. Keep the NetworkPolicy advice above. The `APIService` is
cluster-scoped, so one release per cluster can register it. The web UI and the other APIs are served over HTTPS on the
same port when `tls.enabled` is set: `kubectl port-forward` and open `https://127.0.0.1:8080/`, and expect a warning
from the browser.

## Binary registry

`registry.enabled=true` also runs the [dynamic OCI registry](https://github.com/arminhammer/dynamic-oci-registry): a
read-only registry that serves every binary in a folder as a runnable image (a base image plus one layer holding
`/usr/local/bin/<name>`). There is nothing to build or push per binary: copy a static binary into the folder, and
`<registry>/<name>:latest` (or `:sha-<12 hex>`) can be pulled a few seconds later. The ELF architecture picks the matching
platform of the base image. It is the way to get a binary that a task should run into an image.

Its image is not published yet. Build it from a checkout of that repository and push it where your cluster can pull from
(for a local k3s, import it as described for the server image):

```sh
docker build -t registry.example.com/dynamic-oci-registry:0.1.0 --push .
helm upgrade --install jackdaw ./chart ... \
  --set registry.enabled=true \
  --set registry.image.repository=registry.example.com/dynamic-oci-registry --set registry.image.tag=0.1.0
```

Copy a binary in (`kubectl cp` needs `tar` in the image, which Alpine has):

```sh
pod=$(kubectl get pod -l app.kubernetes.io/instance=jackdaw,app.kubernetes.io/component=registry -o name | cut -d/ -f2)
kubectl cp ./my-tool "$pod":/data/bin/my-tool
kubectl port-forward service/jackdaw-registry 5000:5000 &
curl -s http://127.0.0.1:5000/v2/_catalog
```

The folder is a volume of `registry.binaries.persistence` (1Gi unless set), which is deleted with the release; bring your
own claim with `registry.binaries.persistence.existingClaim` to keep it. It runs as **one replica** that is replaced, not
rolled, because the volume can be attached to one node only.

**Pulling from the nodes.** The kubelet and the container runtime resolve names with the node's DNS, not the cluster's,
so `jackdaw-registry.default.svc:5000` cannot be pulled from. The registry also speaks plain HTTP and has no
authentication, which runtimes refuse by default except for loopback. A way that works on k3s: publish it on every node,

```sh
helm upgrade jackdaw ./chart ... --set registry.service.type=NodePort --set registry.service.nodePort=30500
```

tell the node's containerd that `localhost:30500` is a plain HTTP registry, in `/etc/rancher/k3s/registries.yaml`
(then `sudo systemctl restart k3s`),

```yaml
mirrors:
  "localhost:30500":
    endpoint:
      - "http://localhost:30500"
```

and name images `localhost:30500/my-tool:latest`. Other clusters need the equivalent for their runtime.

Such an image can be the `pool.image` of a `WorkflowTemplate`, so a worker binary you have copied into the registry
becomes a pool without a build.

**It has no authentication and no TLS.** Anyone who can reach it can pull every binary you put there, so keep secrets out
of the binaries and restrict who can reach the Service. It cannot be written to over the network: only whoever can write
the volume can add binaries.

## Workflows: templates, runs and worker pools

A workflow is Rust code in a program of yours, built into an image. You do not deploy that program yourself. A
`WorkflowTemplate` names the image and how big its pool may grow, and the server creates the pool, a Deployment of
workers, and scales it from the runs waiting for it, down to **zero** when nothing has run for a while.

```yaml
apiVersion: jackdaw.dev/v1alpha1
kind: WorkflowTemplate
metadata: { name: order, namespace: jackdaw }
spec:
  workflow: shop/order        # what the program registers: namespace/name
  version: "1"
  pool:
    image: registry.example.com/orders-worker:1.0.0
    minReplicas: 0            # 0 scales to zero when idle
    maxReplicas: 10
    runsPerReplica: 20        # runs one worker is expected to hold
    idleTimeoutSeconds: 300   # idle this long, then down to minReplicas
    startupLeadSeconds: 30    # start a worker this long before a parked run's timer is due
```

```sh
kubectl apply -f order-template.yaml
kubectl get workflowtemplates
```

The pool starts one worker to learn the workflow's input schema (`SCHEMA` turns true), keeps it for as long as runs are
active and for `idleTimeoutSeconds` after, and then stops. The schema stays in the template's status, so runs are
validated while the pool is at zero. A run is created from the template and waits as `Pending` until a worker is up:

```yaml
apiVersion: runs.jackdaw.dev/v1alpha1
kind: WorkflowRun
metadata: { name: order-1, namespace: jackdaw }
spec:
  templateRef: { name: order }
  input: 21
```

Until the schema is known, creating a run is refused with `503`: the first worker is starting.

The program is the one the repository's `order_worker` example shows: it connects to `DATABASE_URL`, registers its
workflow and serves until it is stopped.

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

`DATABASE_URL` comes from the Secret of this release. Workers run as a non-root user, with a read-only root file system
and no Kubernetes API token.

A longer example is `jackdaw-operator/examples/pipeline_worker`: `analytics/pipeline` plans shards, reads them in parallel
next to a reference lookup (a fork), merges, then renders a report while it indexes (a second fork), and publishes. With
its defaults it takes about ten seconds, and its `stage` query says where it is.

**Tasks in their own Pods.** The items of a `for_each` in a workflow do not run in the worker: the operator makes a
`WorkTask` for each and a Pod of it, from the template's image (`kubectl get worktasks -w`, `kubectl get pods -w`). The
Pod runs the same program, which sees `JACKDAW_TASK_ATTEMPT` and runs that one attempt (a program that calls
`engine.serve()` needs nothing else). A Pod that is killed or evicted is a retryable failure of the attempt; a task runs
at least once. Each attempt pays for a Pod start, so a fan-out of tiny items should say `.local()`. The Pods use the
template's `resources`, and the Role of the chart lets the server create `WorkTask`s and Pods in its namespace.

What to know:

- **A pool never shrinks while any run is pending or running.** Kubernetes chooses which pod of a Deployment to stop, and
  it could be one in the middle of a run.
- **Runs that sleep or wait for a signal let the pool reach zero only if the workers park them.** Build the worker with
  `Engine::builder().park_idle_after(Duration::from_secs(60))`: a run that has done nothing for that long and waits only
  for a timer or a signal is let go, so no pod holds it. A signal wakes it at once (the pool starts a worker for it), and
  a timer wakes it `startupLeadSeconds` (default 30) ahead of time. Without it, a sleeping run keeps its pool up.
- **The first run after an idle period waits for a pod to start** (scheduling and image pull). `minReplicas: 1` keeps one
  warm.
- **One namespace.** The server serves the `WorkflowTemplate`s and runs of the namespace it is installed in, and its Role
  covers that namespace only.
- **The CRD is installed by Helm from `crds/`**, which Helm does not upgrade. After a chart upgrade that changes it,
  `kubectl apply -f chart/crds/workflowtemplate.yaml`.

## Typed manifests and values (KCL)

[`kcl/`](kcl) is a [KCL](https://www.kcl-lang.io/) package for writing what you give the cluster, with the types checked
before anything is applied (not part of the packaged chart). Install KCL with `mise install`.

| Package | What it types |
|---|---|
| `models` | The `WorkflowTemplate` and `WorkTask` CRDs, **generated from `chart/crds`** (`mise run kcl:models` after `mise run crd`). A field the operator does not know, or one of the wrong type, is an error. |
| `schema` | `WorkflowTemplate` and `Values`, hand-written in `schema/`. `WorkflowTemplate` is the generated schema, with the rules the CRD cannot state. The name and namespace are DNS labels, `spec.workflow` is `namespace/name`, the image names a tag or a digest, and `minReplicas` is not above `maxReplicas`. `metadata` is the real `k8s` `ObjectMeta`. `Values` is the chart's `values.yaml`: enums for pull policy, Service type and log level, port ranges, quantities, the Kubernetes types for resources, tolerations, affinity, environment and security contexts, and the rules between keys (exactly one database source; `apiService` and `certManager` need `tls`; a node port needs a NodePort Service). |

Everything runs through mise, which puts KCL on the path:

```sh
mise run kcl:render order            # print the WorkflowTemplate as YAML (also: pipeline, values-k3s)
mise run podman-build-examples       # build both worker images and import into local k3s
mise run kcl:apply order             # ... and kubectl apply it
mise run kcl:install                 # helm upgrade --install with the typed values of examples/values-k3s.k
mise run kcl:test                    # the tests
mise run kcl:models                  # regenerate the models after `mise run crd`
```

Run `mise run podman-build-examples` on the local amd64 k3s node with Podman,
jq, the musl Rust target and the mise tools installed. It reads the exact image
tags from both KCL templates, builds static workers and imports one archive
with `sudo k3s ctr images import`. No registry is needed. This only loads the
local node, so for a remote cluster publish to a reachable registry and update
the templates. Run `mise run test-podman-examples` for a simulated import.

`examples/` holds a template for the `order` and `pipeline` workflows and a values file for a local k3s install; copy
one and change it. `invalid/` holds wrong inputs, each of which must be refused for the reason its first line gives:
`mise run kcl:test` renders the examples, runs those, and fails if the models no longer match the CRDs, so CI keeps the
types and the operator from drifting apart. `WorkflowRun` is served by the aggregated API and has no CRD, so it is not
modelled.

## Test

`mise run test-kind` builds the images, starts a one-node Kubernetes cluster (the `kindest/node` image, run with
testcontainers), installs the chart and uses it: a `WorkflowTemplate` whose pool starts from zero, a run it completes, the
pool scaling back to zero, the UI, MCP, `helm test`, an upgrade, and a second release over your own Secret. It needs
`helm` and a Docker or Podman API that runs privileged containers, and removes the cluster when it ends. The worker it
deploys, [`worker.rs`](../jackdaw-operator/tests/kind/worker.rs), is the program above with one workflow.

## Values

See [`values.yaml`](values.yaml); each is explained there.

## Not in the chart

- **The `WorkflowRun` Kubernetes API is not registered with the cluster unless you ask**: see
  [`kubectl get workflowruns`](#kubectl-get-workflowruns). It is off by default because the server does not
  authenticate callers yet.
- No Ingress, for the same reason.
- `CronWorkflow` and `WorkTask` are not implemented.
