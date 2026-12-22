"""A `WorkflowTemplate`, typed from the CRD and checked beyond what the CRD can say.

`models` is generated from `chart/crds` (`mise run kcl:models`), so a field the operator does not know, or one of the
wrong type, is an error before anything reaches the cluster. This schema adds the rules the CRD's OpenAPI cannot state.
"""
import models.v1alpha1 as v
import k8s.apimachinery.pkg.apis.meta.v1 as metav1
import types

schema WorkflowTemplate(v.WorkflowTemplateV1alpha1):
    """
    A pool of workers for one workflow.

    name: the template's name, a DNS label.
    namespace: where the server is installed (`helm install --namespace`).
    """
    metadata: metav1.ObjectMeta

    check:
        metadata.name, "metadata.name is required"
        types.is_dns_label(metadata.name), "metadata.name must be a DNS label: ${metadata.name}"
        metadata.namespace, "metadata.namespace is required: the server serves the namespace it is installed in"
        types.is_dns_label(metadata.namespace), "metadata.namespace must be a DNS label: ${metadata.namespace}"
        types.is_workflow_name(spec.workflow), "spec.workflow must be namespace/name, as the program registers it: ${spec.workflow}"
        spec.version, "spec.version is required: there is no discovery"
        types.is_pinned_image(spec.pool.image), "spec.pool.image needs a tag or a digest: ${spec.pool.image}"
        spec.pool.minReplicas <= spec.pool.maxReplicas, "spec.pool.minReplicas (${spec.pool.minReplicas}) is more than maxReplicas (${spec.pool.maxReplicas})"
        spec.pool.maxReplicas >= 1, "spec.pool.maxReplicas must be at least 1, or the pool can never run anything"
        spec.pool.runsPerReplica >= 1, "spec.pool.runsPerReplica must be at least 1"
