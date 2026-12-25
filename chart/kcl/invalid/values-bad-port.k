# expect: service.port
import manifests
import schema

manifests.yaml_stream([
    schema.Values {
        image = {repository = "localhost/jackdaw-operator", tag = "latest", pullPolicy = "Never"}
        postgresql = {enabled = True, persistence = {size = "2Gi"}}
        service = {type = "ClusterIP", port = 70000}
        tls = {enabled = True}
        apiService = {enabled = True}
        logLevel = "info"
    }
])
