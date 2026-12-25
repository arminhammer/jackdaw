# expect: persistance
import manifests
import schema

manifests.yaml_stream([
    schema.Values {
        postgresql = {enabled = True, persistance = {size = "1Gi"}}
    }
])
