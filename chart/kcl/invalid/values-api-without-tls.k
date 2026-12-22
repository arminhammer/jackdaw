# expect: needs tls.enabled
import manifests
import values

manifests.yaml_stream([
    values.Values {
        image = {repository = "localhost/jackdaw-operator", tag = "latest", pullPolicy = "Never"}
        postgresql = {enabled = True, persistence = {size = "2Gi"}}
        service = {type = "ClusterIP", port = 8080}
        tls = {enabled = False}
        apiService = {enabled = True}
        logLevel = "info"
    }
])
