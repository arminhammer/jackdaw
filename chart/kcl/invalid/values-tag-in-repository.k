# expect: must not hold a tag
import manifests
import values

manifests.yaml_stream([
    values.Values {
        image = {repository = "localhost/jackdaw-operator:1", tag = "latest", pullPolicy = "Never"}
        postgresql = {enabled = True, persistence = {size = "2Gi"}}
        service = {type = "ClusterIP", port = 8080}
        tls = {enabled = True}
        apiService = {enabled = True}
        logLevel = "info"
    }
])
