//! Installs the Helm chart (`chart/`) in a real Kubernetes cluster and uses it. The cluster is one `kindest/node`
//! container run with testcontainers and bootstrapped as `kind create cluster` does it, so it is removed with the test.
//!
//! Ignored by default: it needs a Docker or Podman API that runs privileged containers, `helm` on the `PATH` (or in
//! `HELM`), the network (to pull images) and several minutes.
//!
//! ```text
//! mise run test-kind
//! ```
//!
//! The images are built with `docker`, or with `podman` when `DOCKER_HOST` points at Podman (`CONTAINER_CLI` to
//! choose).
// The checks read JSON the server sent, where a missing field should fail the test.
#![allow(clippy::indexing_slicing)]

use futures::FutureExt;
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use testcontainers::core::{CgroupnsMode, ExecCommand, IntoContainerPort, Mount};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

/// The node image of kind 0.31, which is Kubernetes 1.35.
const NODE_TAG: &str =
    "v1.35.0@sha256:452d707d4862f52530247495d180205e029056831160e22870e37e3f6c1ac31f";
const NODE_NAME: &str = "jackdaw-kind";
const SERVER_IMAGE: &str = "localhost/jackdaw-operator:kind-test";
const BUILDER_IMAGE: &str = "localhost/jackdaw-builder:kind-test";
const WORKER_IMAGE: &str = "localhost/jackdaw-worker:kind-test";
const POD_SUBNET: &str = "10.244.0.0/16";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// Runs a program in the repository and returns what it printed; an error with all of it if it fails.
fn host(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(repository())
        .output()
        .map_err(|e| format!("could not run {program}: {e}"))?;
    if !output.status.success() {
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let end: Vec<&str> = said.lines().rev().take(40).collect();
        return Err(format!(
            "{program} {} failed:\n{}",
            args.join(" "),
            end.into_iter().rev().collect::<Vec<_>>().join("\n")
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn container_cli() -> String {
    std::env::var("CONTAINER_CLI").unwrap_or_else(|_| {
        let podman = std::env::var("DOCKER_HOST").is_ok_and(|host| host.contains("podman"));
        if podman { "podman" } else { "docker" }.to_string()
    })
}

/// Builds the server's and the worker's images and saves each to a file in `directory`.
fn build_images(directory: &Path) -> Result<[PathBuf; 2]> {
    let cli = container_cli();
    let build = |tag: &str, dockerfile: &str, context: &str, more: &[&str]| {
        let mut args = vec!["build", "-f", dockerfile, "-t", tag];
        // Podman does not look for `<Dockerfile>.dockerignore` by itself.
        let ignore = format!("{dockerfile}.dockerignore");
        if cli == "podman" && repository().join(&ignore).exists() {
            args.extend(["--ignorefile", &ignore]);
        }
        args.extend(more);
        args.push(context);
        println!("building {tag}");
        host(&cli, &args)
    };
    let server = "jackdaw-operator/Dockerfile";
    build(SERVER_IMAGE, server, ".", &[])?;
    build(BUILDER_IMAGE, server, ".", &["--target", "builder"])?;
    build(
        WORKER_IMAGE,
        "jackdaw-operator/tests/kind/worker.Dockerfile",
        "jackdaw-operator/tests/kind",
        &[],
    )?;
    let save = |image: &str, name: &str| -> Result<PathBuf> {
        let file = directory.join(name);
        let path = file.to_str().ok_or("a path that is not UTF-8")?;
        host(&cli, &["save", "-o", path, image])?;
        Ok(file)
    };
    Ok([
        save(SERVER_IMAGE, "server.tar")?,
        save(WORKER_IMAGE, "worker.tar")?,
    ])
}

/// A one-node cluster in a container.
struct Cluster {
    node: ContainerAsync<GenericImage>,
}

impl Cluster {
    /// Runs a shell script in the node and returns what it printed; an error with all of it if it fails.
    async fn sh(&self, script: &str) -> Result<String> {
        let mut result = self
            .node
            .exec(ExecCommand::new(["bash", "-ec", script]))
            .await?;
        let stdout = String::from_utf8_lossy(&result.stdout_to_vec().await?).into_owned();
        let stderr = String::from_utf8_lossy(&result.stderr_to_vec().await?).into_owned();
        // The streams are closed, but the exit code can take a moment to be there.
        let code = loop {
            if let Some(code) = result.exit_code().await? {
                break code;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        if code != 0 {
            return Err(format!("`{script}` exited with {code}:\n{stdout}{stderr}").into());
        }
        Ok(stdout)
    }

    /// Tries a script until it succeeds.
    async fn until(&self, what: &str, script: &str) -> Result<String> {
        let started = Instant::now();
        loop {
            match self.sh(script).await {
                Ok(output) => return Ok(output),
                Err(error) if started.elapsed() > Duration::from_secs(180) => {
                    return Err(format!("timed out waiting for {what}: {error}").into());
                }
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        }
    }

    /// Starts the node with the image files in it, makes it a cluster and imports the images.
    async fn start(images: &[PathBuf]) -> Result<Self> {
        let mut request = GenericImage::new("docker.io/kindest/node", NODE_TAG)
            .with_exposed_port(6443.tcp())
            .with_privileged(true)
            .with_cgroupns_mode(CgroupnsMode::Private)
            .with_hostname(NODE_NAME)
            .with_mount(Mount::tmpfs_mount("/run"))
            .with_mount(Mount::tmpfs_mount("/tmp"))
            // An unnamed volume: containerd cannot keep its files on the container's own filesystem.
            .with_mount(Mount::volume_mount("", "/var"))
            .with_env_var("KUBECONFIG", "/etc/kubernetes/admin.conf")
            .with_startup_timeout(Duration::from_secs(300));
        for kernel in ["/lib/modules", "/dev/mapper"] {
            if Path::new(kernel).exists() {
                request = request.with_mount(Mount::bind_mount(kernel, kernel));
            }
        }
        for image in images {
            let name = image
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("an image file without a name")?;
            request = request.with_copy_to(format!("/kind-images/{name}"), image.clone());
        }
        // The Docker API gives a container an `oom_score_adj` of 0, which rootless Podman may not set when it runs a
        // command in the container. The caller's own value is one it may.
        if container_cli() == "podman" {
            let own = std::fs::read_to_string("/proc/self/oom_score_adj")?
                .trim()
                .parse::<i64>()?;
            request = request.with_host_config_modifier(move |config| {
                config.oom_score_adj = Some(own);
            });
        }
        println!("starting the node");
        let cluster = Self {
            node: request.start().await?,
        };
        cluster
            .until("containerd", "systemctl is-active containerd")
            .await?;

        println!("creating the cluster");
        let address = cluster.sh("hostname -i | awk '{print $1}'").await?;
        let config = kubeadm_config(address.trim());
        cluster
            .sh(&format!(
                "cat > /kind/kubeadm.conf <<'EOF'\n{config}EOF\nkubeadm init --config /kind/kubeadm.conf"
            ))
            .await?;
        cluster
            .sh(&format!(
                "sed 's|{{{{ .PodSubnet }}}}|{POD_SUBNET}|' /kind/manifests/default-cni.yaml | kubectl apply -f -
                 kubectl apply -f /kind/manifests/default-storage.yaml
                 kubectl taint nodes --all node-role.kubernetes.io/control-plane-
                 kubectl wait --for=condition=Ready node --all --timeout=180s"
            ))
            .await?;
        println!("importing the images");
        cluster
            .sh("for image in /kind-images/*.tar; do
                   ctr --namespace=k8s.io images import --all-platforms --digests \"$image\"
                 done")
            .await?;
        Ok(cluster)
    }

    /// A kubeconfig with which the host reaches the API server.
    async fn kubeconfig(&self) -> Result<String> {
        let port = self.node.get_host_port_ipv4(6443.tcp()).await?;
        let inside = self.sh("cat /etc/kubernetes/admin.conf").await?;
        Ok(inside.replace(
            &format!("https://{NODE_NAME}:6443"),
            &format!("https://127.0.0.1:{port}"),
        ))
    }

    /// What helps to tell why something failed.
    async fn describe(&self) -> String {
        self.sh("kubectl get pods -A -o wide
                 kubectl get events -A --sort-by=.lastTimestamp | tail -30
                 for pod in $(kubectl get pods -o name); do
                   echo \"== $pod\"; kubectl logs $pod --all-containers --tail=20 || true
                 done")
            .await
            .unwrap_or_else(|error| format!("nothing could be read from the node: {error}"))
    }
}

/// The configuration `kind` writes for a single node. `KubeletInUserNamespace` and the `conntrack` settings are what
/// lets it work under rootless Docker and Podman.
fn kubeadm_config(address: &str) -> String {
    format!(
        r#"apiVersion: kubeadm.k8s.io/v1beta3
kind: ClusterConfiguration
clusterName: {NODE_NAME}
controlPlaneEndpoint: {NODE_NAME}:6443
apiServer:
  certSANs: [localhost, 127.0.0.1]
  extraArgs:
    feature-gates: KubeletInUserNamespace=true
controllerManager:
  extraArgs:
    enable-hostpath-provisioner: "true"
    feature-gates: KubeletInUserNamespace=true
scheduler:
  extraArgs:
    feature-gates: KubeletInUserNamespace=true
networking:
  podSubnet: {POD_SUBNET}
  serviceSubnet: 10.96.0.0/16
---
apiVersion: kubeadm.k8s.io/v1beta3
kind: InitConfiguration
localAPIEndpoint:
  advertiseAddress: {address}
  bindPort: 6443
nodeRegistration:
  criSocket: unix:///run/containerd/containerd.sock
  kubeletExtraArgs:
    node-ip: {address}
skipPhases: [preflight]
---
apiVersion: kubelet.config.k8s.io/v1beta1
kind: KubeletConfiguration
cgroupDriver: systemd
cgroupRoot: /kubelet
failSwapOn: false
imageGCHighThresholdPercent: 100
evictionHard:
  imagefs.available: "0%"
  nodefs.available: "0%"
  nodefs.inodesFree: "0%"
featureGates:
  KubeletInUserNamespace: true
---
apiVersion: kubeproxy.config.k8s.io/v1alpha1
kind: KubeProxyConfiguration
mode: iptables
conntrack:
  maxPerCore: 0
  tcpEstablishedTimeout: 0s
  tcpCloseWaitTimeout: 0s
featureGates:
  KubeletInUserNamespace: true
"#
    )
}

struct Helm {
    program: String,
    kubeconfig: String,
}

impl Helm {
    fn run(&self, args: &[&str]) -> Result<String> {
        let mut all = vec!["--kubeconfig", &self.kubeconfig];
        all.extend(args);
        host(&self.program, &all)
    }
}

/// The server of the release in the `default` namespace, reached from the node through its Service.
struct Server<'a> {
    cluster: &'a Cluster,
    address: String,
}

impl Server<'_> {
    async fn get(&self, path: &str) -> Result<String> {
        let address = &self.address;
        self.cluster
            .sh(&format!("curl -sSf 'http://{address}{path}'"))
            .await
    }

    async fn json(&self, path: &str) -> Result<Value> {
        Ok(serde_json::from_str(&self.get(path).await?)?)
    }

    /// The status the MCP endpoint answers with when asked for under the name `host`.
    async fn mcp_status(&self, host: &str) -> Result<String> {
        let address = &self.address;
        let initialize = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                       "clientInfo": {"name": "kind-test", "version": "1"}}
        });
        self.cluster
            .sh(&format!(
                "curl -s -o /dev/null -w '%{{http_code}}' http://{address}/mcp -H 'Host: {host}' \
                 -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' \
                 -d '{initialize}'"
            ))
            .await
    }
}

/// What the test checks, once there is a cluster.
async fn use_the_chart(cluster: &Cluster, helm: &Helm) -> Result<()> {
    println!("installing the chart");
    let image = format!(
        "image.repository={}",
        SERVER_IMAGE.trim_end_matches(":kind-test")
    );
    helm.run(&[
        "install",
        "jackdaw",
        "chart",
        "--set",
        &image,
        "--set",
        "image.tag=kind-test",
        "--set",
        "postgresql.enabled=true",
        "--wait",
        "--timeout",
        "6m",
    ])?;
    helm.run(&["test", "jackdaw"])?;

    let address = cluster
        .sh("kubectl get service jackdaw -o jsonpath='{.spec.clusterIP}:{.spec.ports[0].port}'")
        .await?;
    let server = Server { cluster, address };

    // The pool starts with one worker, to learn the workflow's input schema, and then scales down to zero.
    println!("creating a template");
    cluster
        .sh(&"kubectl apply -f - <<'EOF'
apiVersion: jackdaw.dev/v1alpha1
kind: WorkflowTemplate
metadata: { name: order }
spec:
  workflow: shop/order
  version: \"1\"
  pool:
    image: IMAGE
    minReplicas: 0
    maxReplicas: 2
    runsPerReplica: 1
    idleTimeoutSeconds: 15
EOF"
        .replace("IMAGE", WORKER_IMAGE))
        .await?;
    cluster
        .until(
            "the template to learn the input schema",
            "test \"$(kubectl get workflowtemplate order -o jsonpath='{.status.schemaKnown}')\" = true",
        )
        .await?;
    cluster
        .until(
            "the idle pool to scale to zero",
            "test \"$(kubectl get deployment order-pool -o jsonpath='{.spec.replicas}')\" = 0",
        )
        .await?;

    println!("running a workflow from a pool of zero workers");
    let run = json!({
        "apiVersion": "runs.jackdaw.dev/v1alpha1", "kind": "WorkflowRun",
        "metadata": {"name": "one"},
        "spec": {"templateRef": {"name": "order"}, "input": 21}
    });
    cluster
        .sh(&format!(
            "curl -sSf http://{}/apis/runs.jackdaw.dev/v1alpha1/namespaces/default/workflowruns \
             -H 'content-type: application/json' -d '{run}'",
            server.address
        ))
        .await?;
    cluster
        .until(
            "the run to complete",
            &format!(
                "curl -sSf http://{}/v1/runs/default.one | grep -q '\"status\":\"completed\"'",
                server.address
            ),
        )
        .await?;
    let history = server.json("/v1/runs/default.one/history").await?;
    let end = history["items"]
        .as_array()
        .and_then(|items| items.last())
        .ok_or("the run has no history")?;
    assert_eq!(end["data"], 42, "{history}");

    println!("checking the UI and MCP");
    let page = server.get("/").await?;
    assert!(page.contains("<title>jackdaw</title>"), "{page}");
    assert!(!page.contains("not built"), "the image has no web UI");
    server.get("/_app/version.json").await?;
    assert_eq!(server.mcp_status("jackdaw.default.svc:8080").await?, "200");
    assert_eq!(server.mcp_status("elsewhere.example.com").await?, "403");

    println!("upgrading");
    let password = "kubectl get secret jackdaw-database -o jsonpath='{.data.password}'";
    let before = cluster.sh(password).await?;
    helm.run(&[
        "upgrade",
        "jackdaw",
        "chart",
        "--reuse-values",
        "--set",
        "replicaCount=2",
        "--wait",
        "--timeout",
        "4m",
    ])?;
    assert_eq!(
        cluster.sh(password).await?,
        before,
        "the password changed on upgrade"
    );
    assert_eq!(
        server.json("/v1/runs/default.one").await?["status"],
        "completed"
    );

    // A server or worker that ignored SIGTERM would take the whole grace period of 30 seconds.
    println!("stopping pods");
    let started = Instant::now();
    cluster
        .sh(
            "kubectl delete $(kubectl get pods -l app.kubernetes.io/component=server -o name | head -1)",
        )
        .await?;
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(20),
        "a server pod took {took:?} to stop"
    );
    // The run has ended and the pool is idle, so the controller scales it back to zero and the worker is stopped.
    cluster
        .until(
            "the idle pool to scale to zero again",
            "test \"$(kubectl get deployment order-pool -o jsonpath='{.spec.replicas}')\" = 0",
        )
        .await?;
    let started = Instant::now();
    cluster
        .until(
            "the worker pods to stop",
            "test -z \"$(kubectl get pods -l jackdaw.dev/template=order -o name)\"",
        )
        .await?;
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(20),
        "the worker pods took {took:?} to stop"
    );

    println!("installing a second release over a Secret");
    cluster
        .sh("kubectl create namespace own
             password=$(kubectl get secret jackdaw-database -o jsonpath='{.data.password}' | base64 -d)
             kubectl -n own create secret generic mine \
               --from-literal=dsn=\"postgres://jackdaw:$password@jackdaw-postgresql.default:5432/jackdaw\"")
        .await?;
    helm.run(&[
        "install",
        "second",
        "chart",
        "--namespace",
        "own",
        "--set",
        &image,
        "--set",
        "image.tag=kind-test",
        "--set",
        "database.existingSecret=mine",
        "--set",
        "database.secretKey=dsn",
        "--wait",
        "--timeout",
        "4m",
    ])?;
    helm.run(&["test", "second", "--namespace", "own"])?;
    // The same database, so the same runs.
    cluster
        .sh(
            "address=$(kubectl -n own get service second-jackdaw -o jsonpath='{.spec.clusterIP}')
             curl -sSf http://$address:8080/v1/runs/default.one | grep -q '\"status\":\"completed\"'",
        )
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs privileged containers, helm and several minutes: `mise run test-kind`"]
async fn the_helm_chart_installs_and_runs_workflows() -> Result<()> {
    let program = std::env::var("HELM").unwrap_or_else(|_| "helm".to_string());
    // Before the minutes of building.
    host(&program, &["version"])?;
    let files = tempfile::tempdir()?;
    let images = build_images(files.path())?;
    let cluster = Cluster::start(&images).await?;
    let kubeconfig = files.path().join("kubeconfig");
    std::fs::write(&kubeconfig, cluster.kubeconfig().await?)?;
    let helm = Helm {
        program,
        kubeconfig: kubeconfig
            .to_str()
            .ok_or("a path that is not UTF-8")?
            .to_string(),
    };

    // A failed assertion is caught too, to say what the cluster looked like before it is removed.
    let outcome = AssertUnwindSafe(use_the_chart(&cluster, &helm))
        .catch_unwind()
        .await;
    if !matches!(outcome, Ok(Ok(()))) {
        println!("{}", cluster.describe().await);
    }
    match outcome {
        Ok(result) => result,
        Err(panic) => resume_unwind(panic),
    }
}
