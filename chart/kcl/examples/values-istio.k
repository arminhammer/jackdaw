import manifests
import schema

# Behind an Istio ingress gateway that terminates TLS, as in `istio-ingress/main`. The server's own TLS stays on, so the
# chart adds a DestinationRule for the gateway-to-server hop.
manifests.yaml_stream([
    schema.Values {
        image = {repository = "localhost/jackdaw-operator", tag = "latest", pullPolicy = "Never"}
        postgresql = {enabled = True, persistence = {size = "1Gi"}}
        tls = {enabled = True}
        apiService = {enabled = True}
        route = {
            enabled = True
            hostname = "jackdaw.example.com"
            gateway = {name = "main", namespace = "istio-ingress", sectionName = "https"}
        }
    }
])
