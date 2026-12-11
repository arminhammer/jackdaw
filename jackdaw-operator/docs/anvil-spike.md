# Spike: verifying the WorkTask reconciler with Anvil

Date: 2026-12-09. Anvil at `0dc597c` (2026-11-24). Verus built from its `main` by Anvil's `tools/setup-verus.sh`.
Everything below was measured or read in the Anvil source; the one exception is marked as an estimate.

## Question 1: is `Job` modelled? (superseded: we now manage Pods, see the decision below)

No. The model's `Kind` enum is closed: `ConfigMap`, `CustomResource(name)`, `DaemonSet`, `PersistentVolumeClaim`, `Pod`,
`Role`, `RoleBinding`, `StatefulSet`, `Service`, `ServiceAccount`, `Secret`.

Adding `Job` means a new view type, an exec wrapper, and a branch in each `Kind` match of the API-server model. Using
`DaemonSet` as the yardstick: 16 files and about 140 mentions, 191 lines in its two dedicated files, plus unit tests and
one lemma file on the proof side (`kubernetes_cluster/proof/objects_in_store.rs`). Mechanical, but not trivial.

We do not need the built-in Job controller's behaviour. ESR only asks that a Job object exists with the desired spec.

## Question 2: can an aggregated API resource be the desired-state source?

At the wire level, yes. The reconciler's input is a `CustomResourceView`, defined with `kube-derive`, and the API-server
model treats all kinds uniformly. What the proofs assume of the API server:

- `get` and `list` read the consistent datastore. The shim does quorum reads.
- **Watch is not modelled.** The model says so explicitly. Reconciles are triggered by requeue, not by a watch stream.
  (This corrects my earlier claim that watch correctness would become a proof assumption. It does not. Watch only
  affects latency.)
- Unique uids, `resource_version` preconditions on update (conflict on mismatch), deletion timestamps, and the
  `GetThen*` request forms.
- Owner-reference garbage collection, which is modelled as a built-in controller.

**Hard constraint: the desired state must be in `spec`, and the spec must not change.** ESR is defined as
`always(desired_state_is(cr)) ~> always(current_state_matches(cr))`, and `desired_state_is` requires the CR to exist with
the same uid and the same spec. Only `status` may change. A `WorkflowRun` whose task requests appear over time does not
meet this, so the reconciler's CR cannot be the run.

## Question 3: is a single replica enough?

The model has one controller and models crash and restart (`restart_controller`). I found no model of several replicas
or of leader election. Treat it as a single replica.

## Question 4: can create, adopt and delete be verified?

Not attempted: that is the actual proof work. For scale, the existing controllers (lines of code):

| Controller | exec | model | trusted | proof | total |
|---|---|---|---|---|---|
| ReplicaSet | 467 | 330 | 692 | 8,638 | about 10.1k |
| Deployment | | | | | about 12.9k |

That is roughly ten lines of proof per line of code. **Estimate, not measured:** a Pod reconciler with deterministic
names (no counting, no generated names) is simpler than ReplicaSet, so expect proof in the low thousands of lines.

## Toolchain and cost, measured

- Verus builds in about 2 minutes on this machine (20 cores). Its own standard library verified: 2369 items, 0 errors.
- Anvil's full library: **940 items verified, 0 errors, 6 min 55 s, 3.4 GB peak memory** (`cargo verus verify --lib --
  --rlimit 100`).
- `build.md` is out of date against Verus `main`: `--verify-only-module` is rejected with "Partial verification must use
  `cargo verus focus`". With `focus` I got "0 verified" for `vreplicaset_controller` and did not resolve it. Full
  verification works.
- The setup script clones Verus `main` with no pin, and rewrites `rust-toolchain.toml` to whatever Verus uses (1.98.0 in
  the repo, 1.100.1 after setup). It is not reproducible as shipped. We would pin a Verus commit.
- Dependencies are old: `kube` 0.91 and `k8s-openapi` 0.22 (v1_30). The verified controller cannot share a workspace
  or lockfile with the operator crate. It must be its own workspace, and talk to the rest of the operator only through
  the Kubernetes API.
- Anvil is one package (`verifiable-controllers`), not a library. We would vendor or fork the framework at a pinned
  commit.
- The shipped binary is built with `--no-verify`. CI has to run the verification, or the binary is not the proven code.

## Consequences for the design

Decision (2026-12-09): the reconciler's CR is a **`WorkTask`**, and it manages a bare **Pod**, not a Job.

1. **`WorkTask` has an immutable spec**, one per attempt: run, step, attempt, profile, image digest, arguments. ESR
   applies to it directly. Pods are owned by the `WorkTask`, and the `WorkTask` by the run.
2. **A `WorkTask` exists exactly while its attempt is wanted.** When the attempt finishes (the task pod has written its
   result to the store) or is cancelled or times out, the engine deletes the `WorkTask`, and garbage collection removes
   the Pod. Completion is therefore never part of the desired state, which would otherwise put `status` into it and
   break the spec-only premise.
3. **Dropping Job is easier.** `Pod` is already in Anvil's model, with the fields we need: containers (image, args,
   command, env, resources, volume mounts), tolerations, node selector, service account, image pull secrets, affinity.
   The reconciler only needs `Get`, `Create` and `GetThenDelete`, with deterministic Pod names. There are no updates,
   because Pod specs are effectively immutable.
4. **Two small gaps in the Pod model:** `restartPolicy` is missing (the API default is `Always`, which is wrong for a
   task, so we must set `Never` and add the field so the proof can state it), and Pod status is an empty type. The
   verified reconciler does not need the status, since "the Pod exists with this spec" is the whole desired state.
5. **What we give up from Job, and why it is acceptable.** Job's retries are replaced by jackdaw's retry policy, and
   its TTL cleanup by deleting the `WorkTask`. Node loss: a bare Pod on a lost node is evicted and deleted, then the
   reconciler recreates it. This works as rescheduling, with **at-least-once** execution, as with any crash in a durable
   engine. The first result written to the store for an attempt wins, which keeps the journal consistent, but side
   effects of a duplicate run are the task author's concern, as for any retried task.
6. The engine needs no RBAC to create Pods or Jobs. It creates and deletes `WorkTask`s through the Kubernetes API.
7. The aggregated API needs consistent `get` and `list`, `resource_version` conflicts and honest `404`s (garbage
   collection). It does not need a correct watch to satisfy the proofs.

## Recommendation

Feasible, with the changes above, and not cheap. Next time-boxed step: write the model reconciler and the exec version
for the create-only path (no proofs), against a vendored Anvil with `restartPolicy` added to the Pod model. That shows the real shape and size
before committing to the proofs. Decide on the full ESR proof after that.

## Reproduce

```sh
git clone https://github.com/anvil-verifier/anvil && cd anvil
./tools/setup-verus.sh                                  # about 2 min
export PATH="$PWD/.verus/source/target-verus/release:$PATH"
cargo verus verify --lib -- --rlimit 100                # about 7 min
```
