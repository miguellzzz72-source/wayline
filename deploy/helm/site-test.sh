#!/usr/bin/env bash
# REQ: FLT-005, CLU-009 (ADR-234) — how `resolvers.site` renders. Needs helm.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
fail=0
ok() { echo "ok:   $*"; }
bad() { echo "FAIL: $*"; fail=1; }
render() { helm template site "$here/wayline" "$@"; }
scaled=(--set mode=scaled)
env_of() { # the WAYLINE_CLUSTER_SITE entry (the line and the three after it) of a document
  grep -A3 -- 'name: WAYLINE_CLUSTER_SITE$' <<<"$1" || true
}
count() { grep -c -- 'name: WAYLINE_CLUSTER_SITE$' <<<"$1" || true; }
# The `site = ` value of one of the configmap's files.
file_site() { awk -v f="$2" '$0 ~ "^  "f": \\|" {on=1; next} /^  [^ ]/ {on=0} on && /^    site = / {print $3; exit}' <<<"$1"; }
node=(--set-json 'resolvers.site.valueFrom={"fieldRef":{"fieldPath":"spec.nodeName"}}')
zone=(--set-json "resolvers.site.valueFrom={\"fieldRef\":{\"fieldPath\":\"metadata.labels['topology.kubernetes.io/zone']\"}}")

res=$(render "${scaled[@]}" --show-only templates/resolvers.yaml)
sts=$(render "${scaled[@]}" --show-only templates/statefulset.yaml)
cm=$(render "${scaled[@]}" --set cluster.site=hq --show-only templates/configmap.yaml)
[ -z "$(env_of "$res")" ] && ok "unset by default: no variable in the resolver pods" || bad "the resolver Deployment sets a site by default"
[ -z "$(env_of "$sts")" ] && ok "unset by default: none in the controller" || bad "the controller sets a site by default"
[ "$(file_site "$cm" 20-resolver.toml)" = '"hq"' ] && ok "unset: the resolver pods' file says cluster.site" || bad "20-resolver.toml: $(file_site "$cm" 20-resolver.toml)"
! grep -q 'WAYLINE_CLUSTER_SITE_REQUIRED' <<<"$res" && ok "not required by default" || bad "required by default"

cm=$(render "${scaled[@]}" --set cluster.site=hq --set resolvers.site.value=edge --show-only templates/configmap.yaml)
res=$(render "${scaled[@]}" --set resolvers.site.value=edge --show-only templates/resolvers.yaml)
[ "$(file_site "$cm" 20-resolver.toml)" = '"edge"' ] && ok "value: the resolver pods' site" || bad "value: 20-resolver.toml says $(file_site "$cm" 20-resolver.toml)"
[ "$(file_site "$cm" 20-controller.toml)" = '"hq"' ] && ok "value never reaches the controller" || bad "value: 20-controller.toml says $(file_site "$cm" 20-controller.toml)"
[ -z "$(env_of "$res")" ] && ok "value alone sets no variable (an extraEnv site still wins over the file)" || bad "value set a variable: $(env_of "$res")"

res=$(render "${scaled[@]}" "${node[@]}" --show-only templates/resolvers.yaml)
sts=$(render "${scaled[@]}" "${node[@]}" --show-only templates/statefulset.yaml)
e=$(env_of "$res")
grep -q 'fieldPath: spec.nodeName' <<<"$e" && ok "valueFrom spec.nodeName: each node is its own site" || bad "spec.nodeName not copied: $e"
[ "$(count "$res")" = 1 ] && ok "one entry, in the resolver Deployment" || bad "the entry isn't there exactly once"
[ -z "$(env_of "$sts")" ] && ok "valueFrom never reaches the controller: its site stays cluster.site" || bad "the controller got the pods' site: $(env_of "$sts")"
res=$(render "${scaled[@]}" "${zone[@]}" --show-only templates/resolvers.yaml)
grep -qF "fieldPath: metadata.labels['topology.kubernetes.io/zone']" <<<"$(env_of "$res")" && ok "valueFrom the zone label: every node of a zone shares its site" || bad "zone label not copied: $(env_of "$res")"
cm=$(render "${scaled[@]}" "${zone[@]}" --set resolvers.site.value=edge --set cluster.site=hq --show-only templates/configmap.yaml)
res=$(render "${scaled[@]}" "${zone[@]}" --set resolvers.site.value=edge --show-only templates/resolvers.yaml)
{ [ "$(file_site "$cm" 20-resolver.toml)" = '"edge"' ] && [ "$(count "$res")" = 1 ] && grep -q 'valueFrom:' <<<"$(env_of "$res")"; } && ok "valueFrom wins; value is the fallback in the file" || bad "valueFrom with value: $(env_of "$res") / $(file_site "$cm" 20-resolver.toml)"
cm=$(render "${scaled[@]}" "${zone[@]}" --set cluster.site=hq --show-only templates/configmap.yaml)
[ "$(file_site "$cm" 20-resolver.toml)" = '"hq"' ] && ok "valueFrom alone: cluster.site is the fallback" || bad "valueFrom alone: 20-resolver.toml says $(file_site "$cm" 20-resolver.toml)"

res=$(render "${scaled[@]}" "${zone[@]}" --set resolvers.site.required=true --show-only templates/resolvers.yaml)
sts=$(render "${scaled[@]}" "${zone[@]}" --set resolvers.site.required=true --show-only templates/statefulset.yaml)
grep -A1 'name: WAYLINE_CLUSTER_SITE_REQUIRED' <<<"$res" | grep -q 'value: "true"' && ok "required: the resolver pods get WAYLINE_CLUSTER_SITE_REQUIRED" || bad "required not set on the resolver pods"
! grep -q 'WAYLINE_CLUSTER_SITE_REQUIRED' <<<"$sts" && ok "required never reaches the controller" || bad "the controller got the required flag"
for mode in scaled allInOne; do
  if out=$(render --set "mode=$mode" --set resolvers.site.required=true 2>&1); then
    bad "required without valueFrom rendered ($mode)"
  else
    grep -q 'resolvers.site.required needs resolvers.site.valueFrom' <<<"$out" && ok "required without valueFrom is refused ($mode)" || bad "required without valueFrom ($mode): $out"
  fi
  if out=$(render --set "mode=$mode" --set resolvers.siteFromNode=true 2>&1); then
    bad "resolvers.siteFromNode rendered ($mode)"
  else
    grep -q 'resolvers.siteFromNode is gone' <<<"$out" && ok "resolvers.siteFromNode is refused, naming its replacement ($mode)" || bad "siteFromNode ($mode): $out"
  fi
done
env_zone=(--set 'extraEnv[0].name=WAYLINE_CLUSTER_SITE' --set-json "extraEnv[0].valueFrom={\"fieldRef\":{\"fieldPath\":\"metadata.labels['topology.kubernetes.io/zone']\"}}")
if res=$(render "${scaled[@]}" "${env_zone[@]}" --set resolvers.site.required=true --show-only templates/resolvers.yaml 2>&1) && grep -q 'name: WAYLINE_CLUSTER_SITE_REQUIRED' <<<"$res"; then
  ok "required with an extraEnv site is accepted"
else
  bad "required with an extraEnv site: $res"
fi
if out=$(render "${scaled[@]}" --set resolvers.site.valuefrom=x 2>&1); then
  bad "an unknown key of resolvers.site rendered"
else
  ok "an unknown key of resolvers.site is refused"
fi

if all=$(render "${zone[@]}" --set resolvers.site.value=nowhere --set resolvers.site.required=true) && ! grep -q "name: WAYLINE_CLUSTER_SITE" <<<"$all" && ! grep -q nowhere <<<"$all"; then
  ok "an all-in-one chart ignores it"
else
  bad "an all-in-one chart sets a resolver site"
fi
# extraEnv reaches both: a site set there is the operator's own choice.
both=$(render "${scaled[@]}" --set 'extraEnv[0].name=WAYLINE_CLUSTER_SITE' --set 'extraEnv[0].value=x')
[ "$(count "$both")" = 2 ] && ok "extraEnv reaches both (documented)" || bad "extraEnv: $(count "$both")"
# One entry of the name: server-side apply refuses two.
set_both=("${node[@]}" --set 'extraEnv[0].name=WAYLINE_CLUSTER_SITE' --set 'extraEnv[0].value=hq')
res=$(render "${scaled[@]}" "${set_both[@]}" --show-only templates/resolvers.yaml)
sts=$(render "${scaled[@]}" "${set_both[@]}" --show-only templates/statefulset.yaml)
[ "$(count "$res")" = 1 ] && ok "valueFrom with an extraEnv site: one entry in the resolver pods" || bad "the resolver Deployment has $(count "$res") entries of the name"
e=$(env_of "$res")
if grep -q 'value: hq' <<<"$e" && ! grep -q 'fieldPath: spec.nodeName' <<<"$e"; then
  ok "the extraEnv site wins, as documented"
else
  bad "the extraEnv site doesn't win: $e"
fi
[ "$(count "$sts")" = 1 ] && ok "the controller has its one extraEnv entry, as before" || bad "the controller has $(count "$sts") entries of the name"
other=$(render "${scaled[@]}" "${node[@]}" --set 'extraEnv[0].name=SOMETHING_ELSE' --set 'extraEnv[0].value=1' --show-only templates/resolvers.yaml)
{ [ "$(count "$other")" = 1 ] && grep -q 'fieldPath: spec.nodeName' <<<"$(env_of "$other")"; } && ok "an unrelated extraEnv entry leaves valueFrom on" || bad "an unrelated extraEnv entry changed the site: $(env_of "$other")"

# An extraEnv entry of the same name as the required flag is the operator's own: the chart adds none beside it.
req_env=("${node[@]}" --set resolvers.site.required=true --set 'extraEnv[0].name=WAYLINE_CLUSTER_SITE_REQUIRED' --set 'extraEnv[0].value=false')
res=$(render "${scaled[@]}" "${req_env[@]}" --show-only templates/resolvers.yaml)
reqn=$(grep -c -- 'name: WAYLINE_CLUSTER_SITE_REQUIRED$' <<<"$res" || true)
[ "$reqn" = 1 ] && ok "required with an extraEnv entry of the same name: one entry" || bad "required with an extraEnv entry of the same name: $reqn entries"

exit "$fail"
