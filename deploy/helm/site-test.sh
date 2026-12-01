#!/usr/bin/env bash
# REQ: FLT-005, CLU-009 (ADR-220) — `resolvers.siteFromNode`: each resolver pod's site is its Kubernetes
# node's name (WAYLINE_CLUSTER_SITE from spec.nodeName), so groups with `nodes = ["site:<node>"]`
# follow the node a pod runs on. Off by default; on, only the resolver Deployment gets it: the
# controller StatefulSet keeps `cluster.site`, and so does a chart that isn't scaled.
# Needs helm.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
fail=0
ok() { echo "ok:   $*"; }
bad() { echo "FAIL: $*"; fail=1; }
render() { helm template site "$here/wayline" "$@"; }
scaled=(--set mode=scaled)
env_of() { # the WAYLINE_CLUSTER_SITE entry (the line and the two after it) of a document
  grep -A2 -- 'name: WAYLINE_CLUSTER_SITE' <<<"$1" || true
}

res=$(render "${scaled[@]}" --show-only templates/resolvers.yaml)
sts=$(render "${scaled[@]}" --show-only templates/statefulset.yaml)
[ -z "$(env_of "$res")" ] && ok "off by default: a resolver pod's site is cluster.site" || bad "the resolver Deployment sets a site by default"
[ -z "$(env_of "$sts")" ] && ok "off by default: the controller's too" || bad "the controller sets a site by default"

res=$(render "${scaled[@]}" --set resolvers.siteFromNode=true --show-only templates/resolvers.yaml)
sts=$(render "${scaled[@]}" --set resolvers.siteFromNode=true --show-only templates/statefulset.yaml)
e=$(env_of "$res")
if grep -q 'fieldRef: { fieldPath: spec.nodeName }' <<<"$e"; then
  ok "siteFromNode: the resolver pods' site is their Kubernetes node's name"
else
  bad "the resolver Deployment doesn't take its site from spec.nodeName: $e"
fi
[ "$(grep -c 'name: WAYLINE_CLUSTER_SITE' <<<"$res")" = 1 ] && ok "one entry, in the resolver Deployment" || bad "the entry isn't there exactly once"
[ -z "$(env_of "$sts")" ] && ok "siteFromNode never reaches the controller: its site stays cluster.site" || bad "the controller got the site from its node: $(env_of "$sts")"
# The controller's file still says the site; so do the pods' (the environment overrides the file).
cm=$(render "${scaled[@]}" --set resolvers.siteFromNode=true --set cluster.site=hq --show-only templates/configmap.yaml)
[ "$(grep -c 'site = "hq"' <<<"$cm")" -ge 2 ] && ok "cluster.site stays the setting of both files" || bad "cluster.site: $(grep 'site =' <<<"$cm")"

# Not scaled: there are no resolver pods; nothing renders a site from a node.
if all=$(render --set resolvers.siteFromNode=true) && ! grep -q 'name: WAYLINE_CLUSTER_SITE' <<<"$all"; then
  ok "an all-in-one chart ignores it"
else
  bad "an all-in-one chart sets a site from a node"
fi
# extraEnv still goes to both, as before: a site set there is the operator's own choice.
both=$(render "${scaled[@]}" --set 'extraEnv[0].name=WAYLINE_CLUSTER_SITE' --set 'extraEnv[0].value=x')
[ "$(grep -c 'name: WAYLINE_CLUSTER_SITE' <<<"$both")" = 2 ] && ok "extraEnv reaches both (documented)" || bad "extraEnv: $(grep -c 'name: WAYLINE_CLUSTER_SITE' <<<"$both")"
# A site in extraEnv and siteFromNode together: the pod has one entry of that name (a client that applies
# server-side refuses two), and it is the one in extraEnv.
set_both=(--set resolvers.siteFromNode=true --set 'extraEnv[0].name=WAYLINE_CLUSTER_SITE' --set 'extraEnv[0].value=hq')
res=$(render "${scaled[@]}" "${set_both[@]}" --show-only templates/resolvers.yaml)
sts=$(render "${scaled[@]}" "${set_both[@]}" --show-only templates/statefulset.yaml)
[ "$(grep -c 'name: WAYLINE_CLUSTER_SITE' <<<"$res")" = 1 ] && ok "siteFromNode with an extraEnv site: one entry in the resolver pods" || bad "the resolver Deployment has $(grep -c 'name: WAYLINE_CLUSTER_SITE' <<<"$res") entries of the name"
e=$(env_of "$res")
if grep -q 'value: hq' <<<"$e" && ! grep -q 'fieldPath: spec.nodeName' <<<"$e"; then
  ok "the extraEnv site wins, as documented"
else
  bad "the extraEnv site doesn't win: $e"
fi
[ "$(grep -c 'name: WAYLINE_CLUSTER_SITE' <<<"$sts")" = 1 ] && ok "the controller has its one extraEnv entry, as before" || bad "the controller has $(grep -c 'name: WAYLINE_CLUSTER_SITE' <<<"$sts") entries of the name"
# Another extraEnv entry doesn't hide siteFromNode.
other=$(render "${scaled[@]}" --set resolvers.siteFromNode=true --set 'extraEnv[0].name=SOMETHING_ELSE' --set 'extraEnv[0].value=1' --show-only templates/resolvers.yaml)
{ [ "$(grep -c 'name: WAYLINE_CLUSTER_SITE' <<<"$other")" = 1 ] && grep -q 'fieldRef: { fieldPath: spec.nodeName }' <<<"$(env_of "$other")"; } && ok "an unrelated extraEnv entry leaves siteFromNode on" || bad "an unrelated extraEnv entry changed the site: $(env_of "$other")"

exit "$fail"
