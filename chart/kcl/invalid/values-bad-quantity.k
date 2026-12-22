# expect: quantity
import manifests
import values

manifests.yaml_stream([
    values.Values {
        image = {repository = "localhost/jackdaw-operator", tag = "latest", pullPolicy = "Never"}
        postgresql = {enabled = True, persistence = {size = "two gigs"}}
        service = {type = "ClusterIP", port = 8080}
        tls = {enabled = True}
        apiService = {enabled = True}
        logLevel = "info"
    }
])
