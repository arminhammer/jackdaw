"""Types the Kubernetes and Helm values share, with the rules that the CRD schemas cannot state."""

import regex

# A DNS-1123 label: names of namespaces, templates, releases.
type DnsLabel = str
# `namespace/name`, as a workflow program registers it.
type WorkflowName = str
# A Kubernetes quantity such as `1Gi` or `500m`.
type Quantity = str
type PullPolicy = "Always" | "IfNotPresent" | "Never"
type ServiceType = "ClusterIP" | "NodePort" | "LoadBalancer"
type Port = int

is_dns_label = lambda text: str -> bool {
    len(text) <= 63 and regex.match(text, r"^[a-z0-9]([-a-z0-9]*[a-z0-9])?$")
}

is_workflow_name = lambda text: str -> bool {
    regex.match(text, r"^[a-z0-9][a-z0-9_-]*/[A-Za-z0-9][A-Za-z0-9_.-]*$")
}

is_quantity = lambda text: str -> bool {
    regex.match(text, r"^[0-9]+(\.[0-9]+)?(Ki|Mi|Gi|Ti|Pi|Ei|m|k|M|G|T|P|E)?$")
}

# An image reference that names a tag or a digest, so that the pool does not run whatever `latest` is today.
is_pinned_image = lambda image: str -> bool {
    regex.match(image, r"^[^\s:@/]+(:[0-9]+)?(/[^\s:@/]+)*(:[^\s:@/]+|@sha256:[0-9a-f]{64})$")
}
