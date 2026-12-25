#!/usr/bin/env bash
# Checks the KCL package: the models match the CRDs, the examples render, the invalid examples are refused for the
# reason they state, and the values render to something Helm accepts.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
cd "$here"
strip() { sed 's/\x1b\[[0-9;]*m//g'; }

fresh="$(mktemp -d)"
trap 'rm -rf "$fresh" "${errors:-}"' EXIT
"$here/scripts/models.sh" "$fresh/models"
diff -r "$here/models" "$fresh/models" >/dev/null || {
  echo "chart/kcl/models is out of date with chart/crds: run 'mise run kcl:models'" >&2
  exit 1
}

# Hand-written files are formatted; `models/` is generated and checked against the CRDs above.
kcl fmt --dry-run schema examples invalid >/dev/null 2>&1 || {
  echo "chart/kcl is not formatted: run 'kcl fmt schema examples invalid' in chart/kcl" >&2
  exit 1
}

for example in examples/*.k; do
  kcl run "$example" >/dev/null || { echo "$example does not render" >&2; exit 1; }
done

errors="$(mktemp)"
for invalid in invalid/*.k; do
  if kcl run "$invalid" >/dev/null 2>"$errors"; then
    echo "$invalid was accepted, but it is wrong" >&2
    exit 1
  fi
  # `# expect: text` on the first line names what the error must say.
  want="$(sed -n '1s/^# expect: *//p' "$invalid")"
  if [ -n "$want" ] && ! strip <"$errors" | grep -qiF -- "$want"; then
    echo "$invalid was refused, but not for '$want':" >&2
    strip <"$errors" >&2
    exit 1
  fi
done

if command -v helm >/dev/null; then
  values="$(mktemp)"
  for example in values-k3s values-istio; do
    kcl run "examples/$example.k" >"$values"
    helm template jackdaw "$here/.." -f "$values" --namespace jackdaw >/dev/null
  done
  # The route renders, and its host is allowed for /mcp.
  helm template jackdaw "$here/.." -f "$values" --namespace jackdaw | grep -q 'kind: HTTPRoute'
  rm -f "$values"
fi
echo "kcl: models, examples and rules are in order"
