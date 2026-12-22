# expect: needs a tag
import manifests
import workflows

manifests.yaml_stream([
    workflows.WorkflowTemplate {
        metadata = {name = "order", namespace = "jackdaw"}
        spec = {
            workflow = "shop/order"
            version = "1"
            pool = {
                image = "localhost/order-worker"
                minReplicas = 0
                maxReplicas = 10
                runsPerReplica = 20
                idleTimeoutSeconds = 300
                startupLeadSeconds = 30
            }
        }
    }
])
