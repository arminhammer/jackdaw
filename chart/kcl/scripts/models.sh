#!/usr/bin/env bash
# Generates models/ from the CRDs in ../crds: one KCL schema per field of WorkflowTemplate and WorkTask. The `k8s` types
# the generator also writes are left out: the `k8s` package of kcl.mod provides them, and one copy keeps ObjectMeta a
# single type.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
out="${1:-$here/models}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
(cd "$work" && kcl import -m crd -s "$here"/../crds/workflowtemplate.yaml "$here"/../crds/worktask.yaml >"$work/log" 2>&1) || {
  cat "$work/log" >&2
  exit 1
}
rm -rf "$out"
mkdir -p "$out"
cp -r "$work/models/v1alpha1" "$out/v1alpha1"
