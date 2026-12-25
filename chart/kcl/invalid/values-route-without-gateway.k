# expect: route.gateway.name is required
import manifests
import schema

manifests.yaml_stream([
    schema.Values {
        postgresql = {enabled = True}
        route = {enabled = True, hostname = "jackdaw.example.com"}
    }
])
