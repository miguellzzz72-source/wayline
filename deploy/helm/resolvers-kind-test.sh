#!/usr/bin/env bash
# REQ: OPS-002, OPS-003, CLU-009 (ADR-239, T35.1). `resolvers.kind` with `helm template` only;
# deploy/helm/scaled-e2e.sh runs the DaemonSet on kind.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail=0
ok() { echo "ok:   $*"; }
bad() { echo "FAIL: $*"; fail=1; }
# A Secret of the user's own: the generated join secret is random, so two renders would differ.
scaled=(--set mode=scaled --set cluster.bootstrapSecret.existingSecret=join)
ds=("${scaled[@]}" --set resolvers.kind=DaemonSet)
render() { helm template rk "$here/wayline" -n dns "$@"; }
resolvers() { render "$@" --show-only templates/resolvers.yaml; }
head_of() { sed '/^  template:$/,$d' "$1"; }
template_of() { sed -n '/^  template:$/,$p' "$1"; }
same() { # label file file
  if diff -u "$2" "$3" > "$tmp/diff"; then ok "$1"; else bad "$1"; head -40 "$tmp/diff"; fi
}

render > "$tmp/allinone.yaml"
grep -q '^# Source: wayline/templates/resolvers.yaml$' "$tmp/allinone.yaml" && bad "allInOne renders a resolver object" || ok "allInOne renders no resolver object"
render --set resolvers.kind=DaemonSet > "$tmp/allinone-ds.yaml"
same "allInOne ignores resolvers.kind" "$tmp/allinone.yaml" "$tmp/allinone-ds.yaml"

render "${scaled[@]}" > "$tmp/scaled.yaml"
render "${scaled[@]}" --set resolvers.kind=Deployment > "$tmp/scaled-deploy.yaml"
same "kind: Deployment is the default, byte for byte" "$tmp/scaled.yaml" "$tmp/scaled-deploy.yaml"
grep -q '^kind: DaemonSet$' "$tmp/scaled.yaml" && bad "the default renders a DaemonSet" || ok "the default renders no DaemonSet"
resolvers "${scaled[@]}" > "$tmp/deploy.yaml"
cat > "$tmp/deploy-head.want" <<'EOF'
---
# Source: wayline/templates/resolvers.yaml
# REQ: CLU-009 — resolver pods: they join the controller on start (ephemeral members), serve
# its configuration and lists, ship their query log to it, and turn ready only once synced.
apiVersion: apps/v1
kind: Deployment
metadata:
  name: rk-wayline-resolver
  labels:
    helm.sh/chart: CHART
    app.kubernetes.io/name: wayline
    app.kubernetes.io/instance: rk
    app.kubernetes.io/component: all
    app.kubernetes.io/version: VERSION
    app.kubernetes.io/managed-by: Helm
spec:
  replicas: 2
  selector:
    matchLabels:
      app.kubernetes.io/name: wayline
      app.kubernetes.io/instance: rk
      app.kubernetes.io/component: resolver
  strategy:
    type: RollingUpdate
    rollingUpdate: { maxUnavailable: 0, maxSurge: 1 }
EOF
# The chart's and the image's versions move with releases: those two lines are not compared.
head_of "$tmp/deploy.yaml" | sed -E -e 's|^(    helm.sh/chart: ).*|\1CHART|' \
  -e 's|^(    app.kubernetes.io/version: ).*|\1VERSION|' > "$tmp/deploy-head.got"
same "the Deployment above its pod template: replicas, selector and strategy" "$tmp/deploy-head.want" "$tmp/deploy-head.got"

resolvers "${ds[@]}" > "$tmp/ds.yaml"
grep -q '^kind: DaemonSet$' "$tmp/ds.yaml" && ! grep -q '^kind: Deployment$' "$tmp/ds.yaml" \
  && ok "kind: DaemonSet renders a DaemonSet and no Deployment" || bad "kind: $(grep '^kind:' "$tmp/ds.yaml")"
grep -q '^  name: rk-wayline-resolver$' "$tmp/ds.yaml" && ok "named like the Deployment" || bad "name: $(grep -m1 '^  name:' "$tmp/ds.yaml")"
grep -Eq '^  (replicas|strategy):' "$tmp/ds.yaml" && bad "the DaemonSet has replicas or a Deployment strategy" || ok "no replicas and no Deployment strategy"
head_of "$tmp/ds.yaml" | sed -n '/^  updateStrategy:$/,$p' > "$tmp/us.got"
printf '%s\n' '  updateStrategy:' '    type: RollingUpdate' '    rollingUpdate: { maxUnavailable: 0, maxSurge: 1 }' > "$tmp/us.want"
same "updateStrategy: the new pod first, one node at a time" "$tmp/us.want" "$tmp/us.got"
template_of "$tmp/deploy.yaml" > "$tmp/deploy-template.yaml"
template_of "$tmp/ds.yaml" > "$tmp/ds-template.yaml"
[ "$(wc -l < "$tmp/ds-template.yaml")" -gt 100 ] || bad "the pod template wasn't found in the render"
same "the DaemonSet's pod template is the Deployment's" "$tmp/deploy-template.yaml" "$tmp/ds-template.yaml"

resolvers "${ds[@]}" --set resolvers.replicas=7 > "$tmp/ds-replicas.yaml"
same "resolvers.replicas is not used with a DaemonSet" "$tmp/ds.yaml" "$tmp/ds-replicas.yaml"

cat > "$tmp/sched.yaml" <<'EOF'
resolvers:
  nodeSelector: { wayline.io/site: paris }
  tolerations:
    - { key: node-role.kubernetes.io/control-plane, operator: Exists, effect: NoSchedule }
  affinity:
    nodeAffinity:
      requiredDuringSchedulingIgnoredDuringExecution:
        nodeSelectorTerms:
          - matchExpressions:
              - { key: kubernetes.io/arch, operator: In, values: [arm64] }
EOF
resolvers "${scaled[@]}" -f "$tmp/sched.yaml" | template_of /dev/stdin > "$tmp/deploy-sched.yaml"
resolvers "${ds[@]}" -f "$tmp/sched.yaml" | template_of /dev/stdin > "$tmp/ds-sched.yaml"
same "nodeSelector, tolerations and affinity are the same in both kinds" "$tmp/deploy-sched.yaml" "$tmp/ds-sched.yaml"
grep -q 'wayline.io/site: paris' "$tmp/ds-sched.yaml" && grep -q 'node-role.kubernetes.io/control-plane' "$tmp/ds-sched.yaml" \
  && grep -q 'kubernetes.io/arch' "$tmp/ds-sched.yaml" && ok "the DaemonSet carries them" || bad "scheduling values missing from the DaemonSet"

# Every other object selects the pods by label, so none may change with the kind.
all=(--set networkPolicy.enabled=true --set serviceMonitor.enabled=true --set prometheusRule.enabled=true
  --set grafanaDashboard.enabled=true --set upgradeHook.enabled=true --set upgradeHook.tokenSecret.name=tt-upgrade
  --set kubernetes.enabled=true --set kubernetes.clusterDns=10.96.0.10)
render "${scaled[@]}" "${all[@]}" > "$tmp/rest-deploy.yaml"
render "${ds[@]}" "${all[@]}" > "$tmp/rest-ds.yaml"
rest() { awk '/^# Source: /{skip = ($3 == "wayline/templates/resolvers.yaml")} !skip' "$1"; }
rest "$tmp/rest-deploy.yaml" > "$tmp/rest-deploy.cut"
rest "$tmp/rest-ds.yaml" > "$tmp/rest-ds.cut"
grep -q '^kind: PrometheusRule$' "$tmp/rest-ds.cut" && grep -q '^kind: NetworkPolicy$' "$tmp/rest-ds.cut" \
  && ! grep -q '^kind: DaemonSet$' "$tmp/rest-ds.cut" || bad "the comparison doesn't cover what it should"
same "every other object is the same with either kind" "$tmp/rest-deploy.cut" "$tmp/rest-ds.cut"

for k in StatefulSet daemonset ""; do
  if out=$(render "${scaled[@]}" --set "resolvers.kind=$k" 2>&1); then
    bad "resolvers.kind='$k' renders"
  elif grep -q 'schema' <<<"$out" && grep -Eq "resolvers[./]kind" <<<"$out"; then
    ok "resolvers.kind='$k' is refused by the values schema"
  else
    bad "resolvers.kind='$k': unexpected error: $out"
  fi
done
for kind in Deployment DaemonSet; do
  if out=$(render "${scaled[@]}" --set "resolvers.kind=$kind" --set hostNetwork=true 2>&1); then
    bad "mode: scaled with hostNetwork renders ($kind)"
  elif grep -q "mode: scaled with hostNetwork isn't supported yet" <<<"$out"; then
    ok "mode: scaled with hostNetwork is refused ($kind)"
  else
    bad "hostNetwork ($kind): unexpected error: $out"
  fi
done

exit "$fail"
