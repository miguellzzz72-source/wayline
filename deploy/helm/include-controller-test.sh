#!/usr/bin/env bash
# REQ: OPS-002, OPS-003, CLU-009 (ADR-241, T35.2). `service.dns.includeController` with
# `helm template` only.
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
render() { helm template ic "$here/wayline" -n dns "$@"; }
services() { render "$@" --show-only templates/services.yaml; }
same() { # label file file
  if diff -u "$2" "$3" > "$tmp/diff"; then ok "$1"; else bad "$1"; head -40 "$tmp/diff"; fi
}
# Extract the selector block of the first Service (the DNS Service) from services.yaml.
dns_selector() {
  awk '
    /^---$/ && seen { exit }
    /^kind: Service$/ { seen = 1 }
    seen && /^  selector:$/ { in_sel = 1; next }
    in_sel && /^  [a-zA-Z]/ { exit }
    in_sel { print }
  ' "$1"
}
# Everything in services.yaml after the DNS Service document.
other_services() {
  awk '
    /^---$/ && doc >= 1 { show = 1 }
    /^kind: Service$/ { doc++ }
    show { print }
  ' "$1"
}

# 1. allInOne: includeController has no effect (single pod).
render > "$tmp/allinone.yaml"
render --set service.dns.includeController=true > "$tmp/allinone-true.yaml"
render --set service.dns.includeController=false > "$tmp/allinone-false.yaml"
same "allInOne: includeController=true is the default, byte for byte" "$tmp/allinone.yaml" "$tmp/allinone-true.yaml"
same "allInOne ignores includeController=false" "$tmp/allinone.yaml" "$tmp/allinone-false.yaml"
render --set service.dns.alsoServe.api=true --set service.dns.alsoServe.cluster=true --set resolvers.replicas=0 \
  > "$tmp/allinone-extra-true.yaml"
render --set service.dns.includeController=false --set service.dns.alsoServe.api=true --set service.dns.alsoServe.cluster=true --set resolvers.replicas=0 \
  > "$tmp/allinone-extra-false.yaml"
same "allInOne ignores includeController=false even with alsoServe and replicas=0" \
  "$tmp/allinone-extra-true.yaml" "$tmp/allinone-extra-false.yaml"

# 2. scaled (Deployment and DaemonSet): includeController=true is the default, byte for byte.
render "${scaled[@]}" > "$tmp/scaled.yaml"
render "${scaled[@]}" --set service.dns.includeController=true > "$tmp/scaled-true.yaml"
same "scaled (Deployment): includeController=true is the default, byte for byte" "$tmp/scaled.yaml" "$tmp/scaled-true.yaml"

render "${ds[@]}" > "$tmp/ds.yaml"
render "${ds[@]}" --set service.dns.includeController=true > "$tmp/ds-true.yaml"
same "scaled (DaemonSet): includeController=true is the default, byte for byte" "$tmp/ds.yaml" "$tmp/ds-true.yaml"

# 3. DNS Service selector in scaled mode.
printf '%s\n' \
  '    app.kubernetes.io/name: wayline' \
  '    app.kubernetes.io/instance: ic' > "$tmp/sel-all.want"
printf '%s\n' \
  '    app.kubernetes.io/name: wayline' \
  '    app.kubernetes.io/instance: ic' \
  '    app.kubernetes.io/component: resolver' > "$tmp/sel-resolver.want"

services "${scaled[@]}" > "$tmp/svc-scaled.yaml"
dns_selector "$tmp/svc-scaled.yaml" > "$tmp/sel-scaled.got"
same "scaled default DNS Service selects controller and resolver pods" "$tmp/sel-all.want" "$tmp/sel-scaled.got"

services "${scaled[@]}" --set service.dns.includeController=false > "$tmp/svc-scaled-false.yaml"
dns_selector "$tmp/svc-scaled-false.yaml" > "$tmp/sel-scaled-false.got"
same "scaled (Deployment) includeController=false selects resolver pods only" "$tmp/sel-resolver.want" "$tmp/sel-scaled-false.got"

services "${ds[@]}" --set service.dns.includeController=false > "$tmp/svc-ds-false.yaml"
dns_selector "$tmp/svc-ds-false.yaml" > "$tmp/sel-ds-false.got"
same "scaled (DaemonSet) includeController=false selects resolver pods only" "$tmp/sel-resolver.want" "$tmp/sel-ds-false.got"

# Allowed with DaemonSet + replicas: 0.
services "${ds[@]}" --set resolvers.replicas=0 --set service.dns.includeController=false > "$tmp/svc-ds-zero.yaml"
dns_selector "$tmp/svc-ds-zero.yaml" > "$tmp/sel-ds-zero.got"
same "scaled (DaemonSet) + replicas=0 + includeController=false is allowed and selects resolver pods only" \
  "$tmp/sel-resolver.want" "$tmp/sel-ds-zero.got"

# 4. Every other Service and every other chart object is unchanged.
other_services "$tmp/svc-scaled.yaml" > "$tmp/other-svc-true.yaml"
other_services "$tmp/svc-scaled-false.yaml" > "$tmp/other-svc-false.yaml"
grep -q 'name: ic-wayline-api' "$tmp/other-svc-false.yaml" \
  && grep -q 'name: ic-wayline-cluster' "$tmp/other-svc-false.yaml" \
  && grep -q 'name: ic-wayline-resolver-metrics' "$tmp/other-svc-false.yaml" \
  || bad "other Services comparison is missing expected Services"
same "all other Services are unchanged when includeController=false" "$tmp/other-svc-true.yaml" "$tmp/other-svc-false.yaml"

all=(--set networkPolicy.enabled=true --set serviceMonitor.enabled=true --set prometheusRule.enabled=true
  --set grafanaDashboard.enabled=true --set upgradeHook.enabled=true --set upgradeHook.tokenSecret.name=tt-upgrade
  --set kubernetes.enabled=true --set kubernetes.clusterDns=10.96.0.10)
render "${scaled[@]}" "${all[@]}" > "$tmp/rest-true.yaml"
render "${scaled[@]}" "${all[@]}" --set service.dns.includeController=false > "$tmp/rest-false.yaml"
rest() { awk '/^# Source: /{skip = ($3 == "wayline/templates/services.yaml")} !skip' "$1"; }
rest "$tmp/rest-true.yaml" > "$tmp/rest-true.cut"
rest "$tmp/rest-false.yaml" > "$tmp/rest-false.cut"
grep -q '^kind: PrometheusRule$' "$tmp/rest-false.cut" && grep -q '^kind: NetworkPolicy$' "$tmp/rest-false.cut" \
  && ! grep -q '^kind: Service$' "$tmp/rest-false.cut" || bad "non-Service comparison doesn't cover what it should"
same "every non-Service object is unchanged when includeController=false" "$tmp/rest-true.cut" "$tmp/rest-false.cut"

# 5. Refusals in mode: scaled with includeController=false.
expect_fail() { # label needle <helm args...>
  local label=$1 needle=$2 out
  shift 2
  if out=$(render "$@" 2>&1); then
    bad "$label: rendered instead of failing"
  elif grep -qF -- "$needle" <<<"$out"; then
    ok "$label"
  else
    bad "$label: unexpected error: $out"
  fi
}

for kind in Deployment DaemonSet; do
  expect_fail "refuses includeController=false with alsoServe.api ($kind)" \
    "service.dns.alsoServe" \
    "${scaled[@]}" --set "resolvers.kind=$kind" --set service.dns.includeController=false --set service.dns.alsoServe.api=true
  expect_fail "refuses includeController=false with alsoServe.cluster ($kind)" \
    "service.dns.alsoServe" \
    "${scaled[@]}" --set "resolvers.kind=$kind" --set service.dns.includeController=false --set service.dns.alsoServe.cluster=true
  expect_fail "refuses includeController=false with both alsoServe ports ($kind)" \
    "service.dns.alsoServe" \
    "${scaled[@]}" --set "resolvers.kind=$kind" --set service.dns.includeController=false --set service.dns.alsoServe.api=true --set service.dns.alsoServe.cluster=true
done

expect_fail "refuses includeController=false with default Deployment and replicas=0" \
  "resolvers.replicas >= 1" \
  "${scaled[@]}" --set service.dns.includeController=false --set resolvers.replicas=0
expect_fail "refuses includeController=false with explicit Deployment and replicas=0" \
  "resolvers.replicas >= 1" \
  "${scaled[@]}" --set resolvers.kind=Deployment --set service.dns.includeController=false --set resolvers.replicas=0

# 6. Values schema refuses non-boolean includeController.
for badval in yes false 1 ""; do
  if out=$(render "${scaled[@]}" --set-string "service.dns.includeController=$badval" 2>&1); then
    bad "service.dns.includeController='$badval' (string) rendered"
  elif grep -q 'schema' <<<"$out" && grep -Eq 'includeController' <<<"$out"; then
    ok "service.dns.includeController='$badval' (string) is refused by the values schema"
  else
    bad "service.dns.includeController='$badval': unexpected error: $out"
  fi
done

# 7. NOTES.txt assertions (wrapped in a temporary chart copy, same pattern as notes-test.sh).
cp -r "$here/wayline" "$tmp/chart"
{
  echo '{{- define "zz.notes" -}}'
  cat "$tmp/chart/templates/NOTES.txt"
  echo '{{- end -}}'
  cat <<'EOF'
apiVersion: v1
kind: ConfigMap
metadata:
  name: zz-notes
data:
  notes: |
{{ include "zz.notes" . | indent 4 }}
EOF
} > "$tmp/chart/templates/zz-notes.yaml"
rm "$tmp/chart/templates/NOTES.txt"

notes_text() {
  local want=$1 label=$2 needle=$3 out got
  shift 3
  out=$(helm template ic "$tmp/chart" --show-only templates/zz-notes.yaml "$@" 2>&1) \
    || { bad "$label: helm failed: $(tail -5 <<<"$out")"; return; }
  if grep -qF -- "$needle" <<<"$out"; then got=present; else got=absent; fi
  if [ "$got" = "$want" ]; then ok "$label"; else bad "$label: '$needle' is $got"; fi
}

notes_text present "NOTES: scaled includeController=false notes resolver-only DNS" \
  "exclusively" "${scaled[@]}" --set service.dns.includeController=false
notes_text present "NOTES: scaled includeController=false notes controller role" \
  "controller stays dedicated to the web UI, API, filter lists, and" "${scaled[@]}" --set service.dns.includeController=false
notes_text present "NOTES: scaled includeController=false notes resolvers.kind gap" \
  "without endpoints while the new resolver pods start and join" "${scaled[@]}" --set service.dns.includeController=false
notes_text present "NOTES: DaemonSet includeController=false notes resolvers.kind gap" \
  "without endpoints while the new resolver pods start and join" "${ds[@]}" --set service.dns.includeController=false
notes_text absent  "NOTES: scaled default omits includeController=false paragraph" \
  "service.dns.includeController: false" "${scaled[@]}"
notes_text absent  "NOTES: allInOne omits includeController=false paragraph" \
  "service.dns.includeController: false" --set service.dns.includeController=false

exit "$fail"
