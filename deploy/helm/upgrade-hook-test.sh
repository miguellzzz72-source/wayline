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
# except the NetworkPolicy rule written for it, and its `app.kubernetes.io/name` is a valid label
# value other than the chart's name. In `mode: scaled` the DNS Service selects every pod of the
# release by the chart's name and the instance: a hook pod with both was a ready endpoint of it
# while it ran, without any of its ports, so with externalTrafficPolicy Local a load balancer could
# announce the DNS address (and with alsoServe.cluster the cluster port) from the hook pod's node.
# The rendered objects are read with Helm's own YAML parser (a throwaway chart turns each document
# into one line of JSON), so the check sees selectors and labels as Kubernetes would. python3 then
# walks every object for selectors (any `selector`, `podSelector`, `labelSelector` or
# `namespaceSelector` key, and any object with `matchLabels` or `matchExpressions`: workloads,
# Services, pod-template affinity and topology spread, policy ingress and egress peers, monitors)
# and lists the pods of the chart each one picks. SHOW=1 prints that table.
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
import json, re, sys
docs = [json.loads(l) for l in sys.stdin if l.strip()]
def get(d, *path):
    for p in path:
        d = d.get(p) if isinstance(d, dict) else None
    return d
def name(d):
    return d["kind"] + "/" + d["metadata"]["name"]
def pod_templates(node):
    # Any object with spec.containers is a pod (a template, or a Pod itself), at any depth.
    if isinstance(node, dict):
        if isinstance(get(node, "spec", "containers"), list):
            yield get(node, "metadata", "labels") or {}
            return
        for v in node.values():
            yield from pod_templates(v)
    elif isinstance(node, list):
        for v in node:
            yield from pod_templates(v)
pods, hooks = {}, []
for d in docs:
    for i, labels in enumerate(pod_templates(d)):
        key = name(d) + ("#%d" % i if i else "")
        pods[key] = labels
        if "helm.sh/hook" in (get(d, "metadata", "annotations") or {}):
            hooks.append(key)
if len(hooks) != 1:
    sys.exit("expected one hook pod, found %s" % hooks)
hook = hooks[0]
hl = pods[hook].get("app.kubernetes.io/name")
chart = [l.get("app.kubernetes.io/name") for p, l in pods.items() if p.startswith("StatefulSet/")]
valid = isinstance(hl, str) and len(hl) <= 63 and re.fullmatch(r"[A-Za-z0-9]([-A-Za-z0-9_.]*[A-Za-z0-9])?", hl) is not None
print("hook-pod %s %s" % (hook, json.dumps(pods[hook], sort_keys=True)))
print("hook-name value=%s chart=%s valid=%s" % (hl, chart[0] if chart else None, "yes" if valid else "no"))
SEL_KEYS = ("selector", "podSelector", "labelSelector", "namespaceSelector")
def walk(node, path):
    # Every selector in an object, wherever it is: an object with matchLabels or
    # matchExpressions, or the value of a selector key.
    if isinstance(node, dict):
        if "matchLabels" in node or "matchExpressions" in node:
            yield path, node
            return
        for k, v in node.items():
            if k in SEL_KEYS and isinstance(v, dict):
                yield path + [k], v
            else:
                yield from walk(v, path + [k])
    elif isinstance(node, list):
        for i, v in enumerate(node):
            yield from walk(v, path[:-1] + ["%s[%d]" % (path[-1], i)] if path else ["[%d]" % i])
class Unsupported(Exception):
    pass
def picks(sel, plain, labels):
    if plain:
        return all(labels.get(k) == v for k, v in sel.items())
    if any(labels.get(k) != v for k, v in (sel.get("matchLabels") or {}).items()):
        return False
    for e in sel.get("matchExpressions") or []:
        op, key, vals = e.get("operator"), e.get("key"), e.get("values") or []
        if op == "In":
            hit = key in labels and labels[key] in vals
        elif op == "NotIn":
            hit = labels.get(key) not in vals
        elif op == "Exists":
            hit = key in labels
        elif op == "DoesNotExist":
            hit = key not in labels
        else:
            raise Unsupported(op)
        if not hit:
            return False
    return True
def compact(v):
    return json.dumps(v, sort_keys=True, separators=(",", ":"))
def row(what, where, sel, plain):
    try:
        chosen = [p for p in pods if picks(sel, plain, pods[p])]
    except Unsupported as e:
        print("%s %s UNSUPPORTED operator %s" % (what, where, e))
        return
    others = ",".join(p for p in chosen if p != hook) or "-"
    print("%s %s %s hook=%s pods=%s" % (what, where, compact(sel), "yes" if hook in chosen else "no", others))
services = [d for d in docs if d["kind"] == "Service"]
for d in docs:
    n = name(d)
    for path, sel in walk(d, []):
        where = ".".join(path)
        last = re.sub(r"\[\d+\]$", "", path[-1]) if path else ""
        plain = bool(sel) and "matchLabels" not in sel and "matchExpressions" not in sel
        m = re.match(r"(ingress|egress)\[(\d+)\]$", path[1]) if d["kind"] == "NetworkPolicy" and len(path) > 1 else None
        if m:
            rule = d["spec"][m.group(1)][int(m.group(2))]
            where += ":" + ",".join("%s/%s" % (p.get("port"), p.get("protocol", "TCP")) for p in rule.get("ports") or [])
        if last == "namespaceSelector":
            print("%s %s %s hook=n/a pods=namespaces" % (n, where, compact(sel)))
        elif d["kind"] == "Service" and where == "spec.selector":
            if sel:
                row(n, where, sel, True)
        elif d["kind"] == "ServiceMonitor" and where == "spec.selector":
            # It selects Services, and scrapes the pods behind them.
            row(n, where + "(as-pod-labels)", sel, plain)
            for s in services:
                try:
                    hit = picks(sel, plain, get(s, "metadata", "labels") or {})
                except Unsupported as e:
                    print("%s %s UNSUPPORTED operator %s" % (n, where, e))
                    break
                if hit and get(s, "spec", "selector"):
                    row(n, where + "->endpoints-of:" + name(s), get(s, "spec", "selector"), True)
        else:
            row(n, where, sel, plain)
'
}
sel_on=("${on[@]}" --set service.dns.alsoServe.api=true --set service.dns.alsoServe.cluster=true
  --set networkPolicy.enabled=true --set 'networkPolicy.apiFrom={192.168.1.0/24}' --set serviceMonitor.enabled=true)
# Names that test the hook's name label value (valid: at most 63 characters, an alphanumeric at
# both ends; and never the chart's name): a nameOverride of 63 characters (the most wayline.name
# keeps) with a dash at the 49th; 62 and 61 characters ending in `-upgrade-hook` (cut to 49 and
# suffixed, they give the name itself back); `-` (empty once trimmed); and a fullnameOverride.
long=$(printf 'n%.0s' $(seq 48))-$(printf 'x%.0s' $(seq 14))
[ "${#long}" -eq 63 ] || bad "ops_014 the long nameOverride has ${#long} characters, not 63"
hook62=$(printf 'f%.0s' $(seq 49))-upgrade-hook
hook61=$(printf 'f%.0s' $(seq 48))-upgrade-hook
[ "${#hook62}" -eq 62 ] && [ "${#hook61}" -eq 61 ] || bad "ops_014 the -upgrade-hook names have ${#hook62} and ${#hook61} characters"
# The resolver pods' anti-affinity, with matchExpressions on purpose: the walk must find a
# pod-template selector and evaluate its expressions.
spread='{"podAntiAffinity":{"preferredDuringSchedulingIgnoredDuringExecution":[{"weight":100,"podAffinityTerm":{"topologyKey":"kubernetes.io/hostname","labelSelector":{"matchExpressions":[{"key":"app.kubernetes.io/component","operator":"In","values":["resolver"]}]}}}]}}'
# The rule that lets the hook into a limited API (release "up"), the one selector meant to pick it.
hookrule='^NetworkPolicy/[^ ]+ spec\.ingress\[[0-9]+\]\.from\[[0-9]+\]\.podSelector:api/TCP \{"matchLabels":\{"app\.kubernetes\.io/component":"upgrade-hook","app\.kubernetes\.io/instance":"up"\}\} '
# Every mode values.schema.json allows: allInOne (the default) and scaled; then scaled (where the
# DNS Service selects by name and instance) with each of the names above.
for cfg in allInOne scaled scaled-long-name scaled-name-ends-in-hook-62 scaled-name-ends-in-hook-61 scaled-name-dash scaled-fullname; do
  case $cfg in
    allInOne) args=(--set mode=allInOne) ;;
    scaled) args=(--set mode=scaled --set-json "resolvers.affinity=$spread") ;;
    scaled-long-name) args=(--set mode=scaled --set "nameOverride=$long") ;;
    scaled-name-ends-in-hook-62) args=(--set mode=scaled --set "nameOverride=$hook62") ;;
    scaled-name-ends-in-hook-61) args=(--set mode=scaled --set "nameOverride=$hook61") ;;
    scaled-name-dash) args=(--set mode=scaled --set nameOverride=-) ;;
    scaled-fullname) args=(--set mode=scaled --set fullnameOverride=tt-dns) ;;
  esac
  if ! sel=$(selections "${sel_on[@]}" "${args[@]}" 2>&1); then
    bad "ops_014 selectors ($cfg): $sel"
    continue
  fi
  [ "${SHOW:-}" = 1 ] && sed "s/^/  [$cfg] /" <<<"$sel"
  grep -q 'UNSUPPORTED' <<<"$sel" && bad "ops_014 a selector the check can't read ($cfg): $(grep UNSUPPORTED <<<"$sel")"
  # The recommended name key stays, with a valid value that is never the chart's name.
  hn=$(grep '^hook-name ' <<<"$sel" || true)
  if grep -Eq '^hook-name value=[^ ]+ chart=[^ ]+ valid=yes$' <<<"$hn" && ! grep -Eq '^hook-name value=([^ ]+) chart=\1 ' <<<"$hn"; then
    ok "ops_014 the hook pod's name label is a valid value other than the chart's name ($cfg: ${hn#hook-name })"
  else
    bad "ops_014 the hook pod's name label is a valid value other than the chart's name ($cfg): ${hn:-none}"
  fi
  svc=$(grep '^Service/' <<<"$sel" || true)
  if [ -z "$svc" ] || grep -q ' hook=yes ' <<<"$svc" || grep -q ' pods=-$' <<<"$svc"; then
    bad "ops_014 the hook pod is no endpoint of any Service ($cfg; each Service must still pick a pod of the chart): ${svc:-no Service}"
  else
    ok "ops_014 the hook pod is no endpoint of any Service ($cfg)"
  fi
  grep -Eq "${hookrule}hook=yes pods=-\$" <<<"$sel" \
    && ok "ops_014 the NetworkPolicy still lets the hook in ($cfg)" \
    || bad "ops_014 the NetworkPolicy still lets the hook in ($cfg): $(grep '^NetworkPolicy/' <<<"$sel" || true)"
  grep -Eq '^NetworkPolicy/[^ ]+ spec\.podSelector [^ ]+ hook=no pods=[^-]' <<<"$sel" \
    && ok "ops_014 the NetworkPolicy for the DNS pods does not apply to the hook pod ($cfg)" \
    || bad "ops_014 the NetworkPolicy for the DNS pods does not apply to the hook pod ($cfg): $(grep '^NetworkPolicy/[^ ]* spec\.podSelector ' <<<"$sel" || true)"
  # Every other selector found: workloads, the ServiceMonitor (and the Services it scrapes),
  # affinity, policy peers.
  other=$(grep -E '^[A-Za-z]+/' <<<"$sel" | grep -Ev '^Service/[^ ]+ spec\.selector |^NetworkPolicy/[^ ]+ spec\.podSelector ' \
    | grep -Ev "$hookrule" || true)
  kinds=$(cut -d/ -f1 <<<"$other" | sort -u | paste -sd, -)
  if [ -n "$other" ] && grep -q '^StatefulSet/' <<<"$other" && grep -q '^ServiceMonitor/' <<<"$other" \
    && { [ "$cfg" != scaled ] || grep -q 'affinity\..*labelSelector ' <<<"$other"; } && ! grep -q ' hook=yes ' <<<"$other"; then
    ok "ops_014 no other selector of the chart picks the hook pod ($cfg: $(grep -c . <<<"$other") more, in $kinds)"
  else
    bad "ops_014 no other selector of the chart picks the hook pod ($cfg): ${other:-none found}"
  fi
done

exit "$fail"
