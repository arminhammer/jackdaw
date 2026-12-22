import manifests
import workflows

manifests.yaml_stream([
    workflows.WorkflowTemplate {
        metadata = {name = "pipeline", namespace = "jackdaw"}
        spec = {
            workflow = "analytics/pipeline"
            version = "1"
            pool = {
                image = "registry.example.com/pipeline-worker:1.0.0"
                minReplicas = 0
                maxReplicas = 4
                runsPerReplica = 1
                resources = {
                    requests = {cpu = "250m", memory = "256Mi"}
                    limits = {memory = "512Mi"}
                }
            }
        }
    }
])
