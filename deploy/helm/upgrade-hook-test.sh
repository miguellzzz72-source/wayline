#!/usr/bin/env bash
# REQ: OPS-014 (ADR-182) — the chart's upgrade hook: off by default; on, a pre-upgrade Job that
# runs `ctl upgrade --to-self` from the same image as the controller, with the token from the
# named Secret; it refuses to render without one; a NetworkPolicy that limits the API lets the
# hook in; and no other selector of the chart (a Service's above all) picks the hook's pod.
# Needs helm and python3 (standard library only).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
fail=0
ok() { echo "ok:   $*"; }
bad() { echo "FAIL: $*"; fail=1; }
render() { helm template up "$here/wayline" "$@"; }
on=(--set upgradeHook.enabled=true --set upgradeHook.tokenSecret.name=tt-upgrade)

if render | grep -q 'helm.sh/hook'; then bad "a hook renders by default"; else ok "no hook by default"; fi

if out=$(render --set upgradeHook.enabled=true 2>&1); then
  bad "renders without upgradeHook.tokenSecret.name"
elif grep -q 'needs upgradeHook.tokenSecret.name' <<<"$out"; then
  ok "refuses to render without a token Secret"
else
  bad "unexpected error: $out"
fi

job=$(render "${on[@]}" --set image.tag=sha-abc1234 --show-only templates/upgrade-hook.yaml)
sts=$(render "${on[@]}" --set image.tag=sha-abc1234 --show-only templates/statefulset.yaml)
grep -q '"helm.sh/hook": pre-upgrade' <<<"$job" && ok "a pre-upgrade hook" || bad "not a pre-upgrade hook"
grep -q -- '- --to-self' <<<"$job" && grep -q -- '- --skip-if-unreachable' <<<"$job" \
  && ok "ctl upgrade --to-self --skip-if-unreachable" || bad "args: $job"
# REQ: OPS-014 (ADR-182) — optional: a missing Secret starts the pod, and ctl fails at once
# ("set WAYLINE_TOKEN") instead of the pod waiting for it until activeDeadlineSeconds.
grep -q 'secretKeyRef: { name: tt-upgrade, key: token, optional: true }' <<<"$job" \
  && ok "the token from the Secret (optional: a missing one fails fast)" || bad "token"
# The Job (and its log, with any skip warning) stays until the next run's hook replaces it.
grep -q '"helm.sh/hook-delete-policy": before-hook-creation$' <<<"$job" \
  && ok "the Job's log is kept after a run that succeeded" || bad "delete policy: $(grep delete-policy <<<"$job")"
# REQ: OPS-014 (ADR-182) — caSecret: the API's certificate for an https:// url, as --ca-file.
grep -q -- '--ca-file' <<<"$job" && bad "--ca-file without caSecret" || ok "no CA by default"
# REQ: OPS-014 (ADR-182) — the Job's deadline covers two native nodes at the per-node timeout
# (15m), plus the pre-flight and the pod's start.
grep -q 'activeDeadlineSeconds: 2700$' <<<"$job" && grep -A1 -- '- --timeout' <<<"$job" | grep -q '"15m"' \
  && ok "activeDeadlineSeconds 2700 by default, 15m per node" || bad "deadline: $(grep -E 'activeDeadlineSeconds|timeout' <<<"$job")"
ca=$(render "${on[@]}" --set upgradeHook.url=https://tt.example:8053 --set upgradeHook.caSecret.name=tt-api-ca \
  --show-only templates/upgrade-hook.yaml)
grep -A1 -- '- --ca-file' <<<"$ca" | grep -q -- '- /etc/wayline-hook-ca/ca.crt' \
  && grep -q 'secretName: tt-api-ca' <<<"$ca" && grep -q 'mountPath: /etc/wayline-hook-ca' <<<"$ca" \
  && ok "caSecret mounts the certificate and passes --ca-file" || bad "caSecret: $ca"
ca=$(render "${on[@]}" --set upgradeHook.caSecret.name=tt-api-ca --set upgradeHook.caSecret.key=api.pem \
  --show-only templates/upgrade-hook.yaml)
grep -q -- '- /etc/wayline-hook-ca/api.pem' <<<"$ca" && grep -q 'key: api.pem' <<<"$ca" \
  && ok "caSecret.key names the file" || bad "caSecret.key"
grep -q '"http://up-wayline-api.default.svc:8053"' <<<"$job" && ok "the release's API Service" || bad "url"
img_job=$(grep -m1 'image:' <<<"$job" | awk '{print $2}')
img_sts=$(grep -m1 'image:' <<<"$sts" | awk '{print $2}')
[ "$img_job" = "$img_sts" ] && ok "the controller's image ($img_job)" || bad "image $img_job vs $img_sts"
grep -q -- '--skip-down' <<<"$job" && bad "--skip-down by default" || ok "no --skip-down by default"
render "${on[@]}" --set upgradeHook.skipDown=true --show-only templates/upgrade-hook.yaml | grep -q -- '- --skip-down' \
  && ok "skipDown passes --skip-down" || bad "skipDown"

# REQ: OPS-014 (ADR-182) — whenUnavailable: `fail` (the default) keeps a sync blocked while a
# native node can't fetch the image's edge build; `skip` passes --skip-unavailable; nothing else.
grep -q -- '--skip-unavailable' <<<"$job" && bad "--skip-unavailable by default" || ok "whenUnavailable: fail by default"
render "${on[@]}" --set upgradeHook.whenUnavailable=skip --show-only templates/upgrade-hook.yaml | grep -q -- '- --skip-unavailable' \
  && ok "whenUnavailable: skip passes --skip-unavailable" || bad "whenUnavailable: skip"
if render "${on[@]}" --set upgradeHook.whenUnavailable=maybe >/dev/null 2>&1; then
  bad "whenUnavailable takes any value"
else
  ok "whenUnavailable is fail or skip (values.schema.json)"
fi

np=(--set networkPolicy.enabled=true)
render "${on[@]}" "${np[@]}" --set 'networkPolicy.apiFrom={192.168.1.0/24}' --show-only templates/networkpolicy.yaml \
  | grep -q 'app.kubernetes.io/component: upgrade-hook' && ok "a limited API lets the hook in" || bad "networkpolicy"
render "${on[@]}" "${np[@]}" --show-only templates/networkpolicy.yaml | grep -q 'upgrade-hook' \
  && bad "an extra rule for an open API" || ok "no extra rule when the API is open"
# Off (the default): no hook Job, and a limited API gets no rule for one.
render "${np[@]}" --set 'networkPolicy.apiFrom={192.168.1.0/24}' --show-only templates/networkpolicy.yaml | grep -q 'upgrade-hook' \
  && bad "a NetworkPolicy rule for a hook that is off" || ok "no NetworkPolicy rule while the hook is off"
render --set upgradeHook.tokenSecret.name=tt-upgrade | grep -q 'name: up-wayline-upgrade$' \
  && bad "a Job without upgradeHook.enabled" || ok "a token Secret alone renders no Job"

# REQ: OPS-014 (ADR-182, GitHub issue #128) — the hook's pod is picked by no selector of the chart
# except the NetworkPolicy rule written for it. In `mode: scaled` the DNS Service selects every pod
# of the release by name and instance: a hook pod with both labels was a ready endpoint of it while
# it ran, without any of its ports, so with externalTrafficPolicy Local a load balancer could
# announce the DNS address (and with alsoServe.cluster the cluster port) from the hook pod's node.
# The rendered objects are read with Helm's own YAML parser (a throwaway chart turns each document
# into one line of JSON), so the check sees the selectors and labels as Kubernetes would; python3
# then lists, for every selector, the pods of the chart it picks. SHOW=1 prints that table.
y2j=$(mktemp -d)
trap 'rm -rf "$y2j"' EXIT
mkdir -p "$y2j/chart/templates"
printf 'apiVersion: v2\nname: y2j\nversion: 0.0.0\n' > "$y2j/chart/Chart.yaml"
cat > "$y2j/chart/templates/json.yaml" <<'EOF'
apiVersion: v1
kind: ConfigMap
metadata:
  name: y2j
data:
  json: |
{{- range splitList "\n---" (.Files.Get "in.yaml") }}
{{- $d := fromYaml . }}
{{- if $d.Error }}{{ fail (printf "unreadable document: %s" $d.Error) }}{{ end }}
{{- if $d.kind }}
    J {{ toJson $d }}
{{- end }}
{{- end }}
EOF
selections() {
  render "$@" > "$y2j/chart/in.yaml"
  helm template y2j "$y2j/chart" | sed -n 's/^    J //p' | python3 -c '
import json, sys
docs = [json.loads(l) for l in sys.stdin if l.strip()]
def get(d, *path):
    for p in path:
        d = d.get(p) if isinstance(d, dict) else None
    return d
def name(d):
    return d["kind"] + "/" + d["metadata"]["name"]
WORKLOADS = ("StatefulSet", "Deployment", "DaemonSet", "ReplicaSet", "Job")
pods, hooks = {}, []
for d in docs:
    if d["kind"] in WORKLOADS and get(d, "spec", "template") is not None:
        pods[name(d)] = get(d, "spec", "template", "metadata", "labels") or {}
        if "helm.sh/hook" in (get(d, "metadata", "annotations") or {}):
            hooks.append(name(d))
    elif d["kind"] == "Pod":
        pods[name(d)] = get(d, "metadata", "labels") or {}
if len(hooks) != 1:
    sys.exit("expected one hook pod, found %s" % hooks)
hook = hooks[0]
print("hook-pod %s %s" % (hook, json.dumps(pods[hook], sort_keys=True)))
def label_selector(s):
    if s is None:
        return None
    return "UNSUPPORTED" if s.get("matchExpressions") else (s.get("matchLabels") or {})
def picks(sel, labels):
    return all(labels.get(k) == v for k, v in sel.items())
def row(what, where, sel):
    if sel is None or sel == "UNSUPPORTED":
        print("%s %s UNSUPPORTED %s" % (what, where, sel))
        return
    chosen = [p for p in pods if picks(sel, pods[p])]
    others = ",".join(p for p in chosen if p != hook) or "-"
    print("%s %s %s hook=%s pods=%s" % (what, where, json.dumps(sel, sort_keys=True, separators=(",", ":")),
                                         "yes" if hook in chosen else "no", others))
services = [d for d in docs if d["kind"] == "Service"]
for d in docs:
    k, n = d["kind"], name(d)
    if k == "Service":
        if get(d, "spec", "selector"):
            row(n, "endpoints", get(d, "spec", "selector"))
    elif k in ("StatefulSet", "Deployment", "DaemonSet", "ReplicaSet", "PodDisruptionBudget", "PodMonitor"):
        row(n, "selector", label_selector(get(d, "spec", "selector")))
    elif k == "NetworkPolicy":
        row(n, "applies-to", label_selector(get(d, "spec", "podSelector")))
        for i, rule in enumerate(get(d, "spec", "ingress") or []):
            ports = ",".join("%s/%s" % (p.get("port"), p.get("protocol", "TCP")) for p in rule.get("ports") or [])
            for peer in rule.get("from") or []:
                if "podSelector" in peer:
                    row(n, "lets-in[%d]:%s" % (i, ports), label_selector(peer["podSelector"]))
    elif k == "ServiceMonitor":
        sel = label_selector(get(d, "spec", "selector"))
        row(n, "selector-as-pod-labels", sel)
        for s in services:
            if sel not in (None, "UNSUPPORTED") and picks(sel, get(s, "metadata", "labels") or {}):
                row(n, "scrapes-endpoints-of:" + name(s), get(s, "spec", "selector"))
'
}
sel_on=("${on[@]}" --set service.dns.alsoServe.api=true --set service.dns.alsoServe.cluster=true
  --set networkPolicy.enabled=true --set 'networkPolicy.apiFrom={192.168.1.0/24}' --set serviceMonitor.enabled=true)
# Every mode values.schema.json allows: allInOne (the default) and scaled.
for mode in allInOne scaled; do
  if ! sel=$(selections "${sel_on[@]}" --set mode="$mode" 2>&1); then
    bad "ops_014 selectors ($mode): $sel"
    continue
  fi
  [ "${SHOW:-}" = 1 ] && sed "s/^/  [$mode] /" <<<"$sel"
  grep -q 'UNSUPPORTED' <<<"$sel" && bad "ops_014 a selector the check can't read ($mode): $(grep UNSUPPORTED <<<"$sel")"
  svc=$(grep '^Service/' <<<"$sel" || true)
  if [ -z "$svc" ] || grep -q ' hook=yes ' <<<"$svc" || grep -q ' pods=-$' <<<"$svc"; then
    bad "ops_014 the hook pod is no endpoint of any Service ($mode; each Service must still pick a pod of the chart): ${svc:-no Service}"
  else
    ok "ops_014 the hook pod is no endpoint of any Service ($mode)"
  fi
  grep -Eq '^NetworkPolicy/[^ ]+ lets-in\[[0-9]+\]:api/TCP [^ ]+ hook=yes pods=-$' <<<"$sel" \
    && ok "ops_014 the NetworkPolicy still lets the hook in ($mode)" \
    || bad "ops_014 the NetworkPolicy still lets the hook in ($mode): $(grep '^NetworkPolicy/' <<<"$sel" || true)"
  grep -Eq '^NetworkPolicy/[^ ]+ applies-to [^ ]+ hook=no pods=[^-]' <<<"$sel" \
    && ok "ops_014 the NetworkPolicy for the DNS pods does not apply to the hook pod ($mode)" \
    || bad "ops_014 the NetworkPolicy for the DNS pods does not apply to the hook pod ($mode): $(grep ' applies-to ' <<<"$sel" || true)"
  wl=$(grep -E '^(StatefulSet|Deployment|DaemonSet|ReplicaSet|PodDisruptionBudget|PodMonitor|ServiceMonitor)/' <<<"$sel" || true)
  if grep -q '^ServiceMonitor/' <<<"$wl" && grep -q '^StatefulSet/' <<<"$wl" && ! grep -q ' hook=yes ' <<<"$wl"; then
    ok "ops_014 the hook pod is not selected by the ServiceMonitor/StatefulSet/PDB selectors ($mode)"
  else
    bad "ops_014 the hook pod is not selected by the ServiceMonitor/StatefulSet/PDB selectors ($mode): ${wl:-none rendered}"
  fi
done

exit "$fail"
