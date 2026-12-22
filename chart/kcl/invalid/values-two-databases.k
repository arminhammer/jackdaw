# expect: set exactly one
import manifests
import values

manifests.yaml_stream([
    values.Values {
        image = {repository = "localhost/jackdaw-operator", tag = "latest", pullPolicy = "Never"}
        postgresql = {enabled = True}
        database = {url = "postgres://u:p@h/d"}
        service = {type = "ClusterIP", port = 8080}
        tls = {enabled = True}
        apiService = {enabled = True}
        logLevel = "info"
    }
])
