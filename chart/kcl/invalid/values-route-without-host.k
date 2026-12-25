# expect: route.hostname is required
import manifests
import schema

manifests.yaml_stream([
    schema.Values {
        postgresql = {enabled = True}
        route = {enabled = True, gateway = {name = "main"}}
    }
])
