# expect: 
import manifests
import schema

manifests.yaml_stream([
    schema.WorkflowTemplate {
        metadata = {name = "order", namespace = "jackdaw"}
        spec = {
            workflow = "shop/order"
            version = "1"
            pool = {
                image = "localhost/order-worker:1.0.0"
                minReplicas = 0
                maxReplicas = "ten"
                runsPerReplica = 20
                idleTimeoutSeconds = 300
                startupLeadSeconds = 30
            }
        }
    }
])
