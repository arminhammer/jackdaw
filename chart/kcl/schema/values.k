"""The chart's `values.yaml`, typed.

Every key of `chart/values.yaml` is here, with the types Helm cannot check: enums, port ranges, quantities, the
Kubernetes types of resources, tolerations and security contexts, and the rules between keys (exactly one database
source, TLS for the API service, a node port only for a NodePort Service). Keys are optional and have no defaults
here: what you leave out takes the chart's own default. Render with `kcl run`, and pass the result to `helm -f`.
"""

import regex
import k8s.api.core.v1 as corev1

schema Image:
    repository?: str
    tag?: str
    pullPolicy?: PullPolicy

    check:
        regex.match(repository, r"^[^\s:@/]+(:[0-9]+)?(/[^\s:@/]+)*$") if repository, "image.repository must not hold a tag: ${repository}"
        regex.match(tag, r"^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$") if tag, "image.tag is not a tag: ${tag}"

schema Database:
    """Set exactly one of `url`, `existingSecret` and `postgresql.enabled` (checked in `Values`)."""
    url?: str
    existingSecret?: str
    secretKey?: str

    check:
        regex.match(url, r"^postgres(ql)?://") if url, "database.url must start with postgres:// or postgresql://"

schema Persistence:
    enabled?: bool
    size?: Quantity
    storageClass?: str
    existingClaim?: str

    check:
        is_quantity(size) if size, "size must be a quantity such as 1Gi: ${size}"

schema Postgresql:
    enabled?: bool
    image?: str
    password?: str
    persistence?: Persistence
    resources?: corev1.ResourceRequirements

    check:
        regex.match(password, r"^[A-Za-z0-9]+$") if password, "postgresql.password may hold letters and digits only: it is part of the URL"

schema Service:
    type?: ServiceType
    port?: Port

    check:
        1 <= port <= 65535 if port, "service.port must be 1-65535"

schema CertManager:
    enabled?: bool

schema Tls:
    enabled?: bool
    validityDays?: int
    certManager?: CertManager

    check:
        validityDays > 0 if validityDays, "tls.validityDays must be positive"

schema ApiService:
    enabled?: bool

schema Mcp:
    extraAllowedHosts?: [str]

schema RegistryImage:
    repository?: str
    tag?: str
    pullPolicy?: PullPolicy

schema RegistryBase:
    image?: str
    existingSecret?: str

schema RegistryBinaries:
    persistence?: Persistence

schema RegistryCache:
    persistence?: Persistence

schema RegistryService:
    type?: ServiceType
    port?: Port
    nodePort?: int

    check:
        1 <= port <= 65535 if port, "registry.service.port must be 1-65535"
        30000 <= nodePort <= 32767 if nodePort, "registry.service.nodePort must be in the node port range 30000-32767"
        type == "NodePort" if nodePort, "registry.service.nodePort only applies to a NodePort Service"

schema Registry:
    enabled?: bool
    image?: RegistryImage
    base?: RegistryBase
    binaries?: RegistryBinaries
    cache?: RegistryCache
    service?: RegistryService
    env?: [corev1.EnvVar]
    resources?: corev1.ResourceRequirements
    podAnnotations?: {str:str}
    nodeSelector?: {str:str}
    tolerations?: [corev1.Toleration]
    podSecurityContext?: corev1.PodSecurityContext
    securityContext?: corev1.SecurityContext

schema RouteGateway:
    """The Gateway API gateway a route attaches to."""
    name?: str
    namespace?: str
    sectionName?: str

    check:
        is_dns_label(name) if name, "route.gateway.name must be a DNS label: ${name}"
        is_dns_label(namespace) if namespace, "route.gateway.namespace must be a DNS label: ${namespace}"

schema RouteIstio:
    backendTls?: bool

schema Route:
    """An `HTTPRoute` to the server, and with Istio the `DestinationRule` for TLS to it."""
    enabled?: bool
    hostname?: str
    gateway?: RouteGateway
    istio?: RouteIstio

    check:
        regex.match(hostname, r"^[a-z0-9]([-a-z0-9]*[a-z0-9])?(\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*$") if hostname, "route.hostname must be a lower-case host name: ${hostname}"
        hostname if enabled, "route.hostname is required when the route is enabled"
        gateway?.name if enabled, "route.gateway.name is required when the route is enabled"

schema ServiceAccount:
    create?: bool
    name?: str
    annotations?: {str:str}

schema Values:
    """What `helm install -f` takes."""
    image?: Image
    imagePullSecrets?: [corev1.LocalObjectReference]
    replicaCount?: int
    database?: Database
    postgresql?: Postgresql
    service?: Service
    tls?: Tls
    apiService?: ApiService
    mcp?: Mcp
    route?: Route
    registry?: Registry
    logLevel?: "trace" | "debug" | "info" | "warn" | "error"
    env?: [corev1.EnvVar]
    serviceAccount?: ServiceAccount
    podAnnotations?: {str:str}
    podLabels?: {str:str}
    resources?: corev1.ResourceRequirements
    nodeSelector?: {str:str}
    tolerations?: [corev1.Toleration]
    affinity?: corev1.Affinity
    podSecurityContext?: corev1.PodSecurityContext
    securityContext?: corev1.SecurityContext

    check:
        replicaCount >= 1 if replicaCount, "replicaCount must be at least 1"
        # A run needs a database, and only one place to get it from.
        len([source for source in [
            database?.url
            database?.existingSecret
            "postgresql" if postgresql?.enabled else None
        ] if source]) == 1, "set exactly one of database.url, database.existingSecret and postgresql.enabled"
        tls?.enabled if apiService?.enabled, "apiService.enabled needs tls.enabled: the API server only talks to it over TLS"
        tls?.enabled if tls?.certManager?.enabled, "tls.certManager.enabled needs tls.enabled"
