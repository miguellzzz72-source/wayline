#!/usr/bin/env bash
# REQ: CLU-009, FLT-005 (ADR-233, ADR-234) — `resolvers.site` on kind with this build's binary:
# three workers, two in zone `home1` and one without the label (Kubernetes 1.35+ copies a node's
# zone label onto its pods).
#
#   deploy/helm/site-e2e.sh [path/to/wayline]   (default: target/debug/wayline)
#   KEEP=1 ...   leave the kind cluster running
#   KIND_IMAGE=kindest/node:<tag> ...   the node image (Kubernetes 1.35 or later; default: kind's)
# Needs docker, kind, kubectl, helm, python3.
set -euo pipefail
cd "$(dirname "$0")/../.."
B=${1:-target/debug/wayline}
B=$(cd "$(dirname "$B")" && pwd)/$(basename "$B")
name=wayline-site
ns=dns
image=wayline:site-e2e
E=$(mktemp -d)
export KUBECONFIG="$E/kubeconfig"
PIDS=()
cleanup() {
  for p in "${PIDS[@]}"; do pkill -P "$p" 2>/dev/null || true; kill "$p" 2>/dev/null || true; done
  [[ "${KEEP:-}" == 1 ]] && { echo "kept: KUBECONFIG=$KUBECONFIG, files in $E"; return; }
  kind delete cluster --name "$name" >/dev/null 2>&1 || true
  rm -rf "$E"
}
trap cleanup EXIT
fail() {
  echo "FAIL: $*"
  [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error title=$(basename "$0")::FAIL: $*"
  kubectl -n "$ns" get pods -o wide || true
  for p in $(kubectl -n "$ns" get pods -o name 2>/dev/null); do echo "--- $p"; kubectl -n "$ns" logs "$p" --tail=20 || true; done
  exit 1
}
k() { kubectl -n "$ns" "$@"; }
next_port=20000
FPORT=""
forward() { # target remote-port: sets FPORT to the local port, kept running for the whole test
  FPORT=$((next_port++))
  ( while true; do kubectl -n "$ns" port-forward "$1" "$FPORT:$2" >/dev/null 2>&1; sleep 0.5; done ) &
  PIDS+=($!)
  for _ in $(seq 40); do
    python3 -c "import socket,sys; socket.create_connection(('127.0.0.1', int(sys.argv[1])), 1)" "$FPORT" 2>/dev/null && return 0
    sleep 0.5
  done
  fail "the port-forward to $1:$2 never came up"
}
metric() { # url name [label-filter] -> value
  { curl -s --max-time 3 "$1/metrics" || true; } | awk -v n="$2" -v f="${3:-}" 'index($1, n) == 1 && (f == "" || index($1, f)) {print $2; exit}'
}
ask() { # local-port name -> "RCODE first-A-or-empty" over TCP
  python3 - "$1" "$2" <<'PY'
import socket, struct, sys
port, name = int(sys.argv[1]), sys.argv[2]
q = struct.pack('>HHHHHH', 7, 0x0100, 1, 0, 0, 0) + b''.join(bytes([len(l)]) + l.encode() for l in name.split('.')) + b'\0' + struct.pack('>HH', 1, 1)
s = socket.create_connection(('127.0.0.1', port), 15); s.settimeout(15); s.sendall(struct.pack('>H', len(q)) + q)
n = struct.unpack('>H', s.recv(2))[0]; r = b''
while len(r) < n: r += s.recv(n - len(r))
rcode = r[3] & 0xF
an = struct.unpack('>H', r[6:8])[0]
print(rcode, '.'.join(str(b) for b in r[-4:]) if an else '')
PY
}
pods_on() { # node -> resolver pod names on it
  k get pods -l app.kubernetes.io/component=resolver --field-selector "spec.nodeName=$1,status.phase=Running" -o jsonpath='{.items[*].metadata.name}'
}

echo "== image and cluster"
mkdir -p "$E/ctx" && cp "$B" "$E/ctx/wayline"
printf '%s\n' 'FROM ubuntu:24.04' 'COPY wayline /usr/local/bin/wayline' \
  'ENTRYPOINT ["/usr/local/bin/wayline"]' 'CMD ["run"]' > "$E/ctx/Dockerfile"
docker build -q -t "$image" "$E/ctx" >/dev/null
printf '%s\n' 'kind: Cluster' 'apiVersion: kind.x-k8s.io/v1alpha4' 'nodes:' \
  '- role: control-plane' '- role: worker' '- role: worker' '- role: worker' > "$E/kind.yaml"
kind create cluster --name "$name" --config "$E/kind.yaml" ${KIND_IMAGE:+--image "$KIND_IMAGE"} --wait 180s >/dev/null
kind load docker-image "$image" --name "$name" >/dev/null
minor=$(kubectl version -o json | python3 -c 'import json,re,sys; print(int(re.sub(r"\D", "", json.load(sys.stdin)["serverVersion"]["minor"])))')
echo "kubernetes 1.$minor"
(( minor >= 35 )) || fail "Kubernetes 1.$minor: needs 1.35 or later (PodTopologyLabelsAdmission); set KIND_IMAGE"
mapfile -t workers < <(kubectl get nodes -l '!node-role.kubernetes.io/control-plane' -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}')
[[ ${#workers[@]} == 3 ]] || fail "expected 3 workers, got ${#workers[@]}"
kubectl label node "${workers[0]}" "${workers[1]}" topology.kubernetes.io/zone=home1 >/dev/null
bare=${workers[2]}
echo "zone home1: ${workers[0]} ${workers[1]}; no zone: $bare"

values() { # required
  cat <<EOF
mode: scaled
image: { repository: wayline, tag: site-e2e, pullPolicy: Never }
persistence: { enabled: false }
service: { dns: { type: ClusterIP } }
cluster: { site: hq }
resolvers:
  replicas: 3
  ephemeralTtlSeconds: 60
  site:
    value: nozone
    valueFrom:
      fieldRef: { fieldPath: "metadata.labels['topology.kubernetes.io/zone']" }
    required: $1
  # One pod on each worker.
  affinity:
    podAntiAffinity:
      requiredDuringSchedulingIgnoredDuringExecution:
        - labelSelector: { matchLabels: { app.kubernetes.io/component: resolver } }
          topologyKey: kubernetes.io/hostname
config: |
  [[upstream]]
  name = "nowhere"
  url = "udp://127.0.0.1:9"
  [[upstream_group]]
  name = "default"
  members = ["nowhere"]
  # The default of site home1: what reaches a home1 pod from a device nothing else places.
  # (A local record answers before quick rules, so the name has none.)
  [[group]]
  name = "home1"
  nodes = ["site:home1"]
  [[rule]]
  id = "home1-only"
  action = "block"
  domain = "site.e2e.test"
  groups = ["home1"]
EOF
}

echo "== 1. install: resolver pods take their site from their node's zone"
values false > "$E/values.yaml"
helm install t deploy/helm/wayline -n "$ns" --create-namespace -f "$E/values.yaml" --wait --timeout 300s >/dev/null \
  || fail "helm install --wait"
k wait --for=condition=Ready pod -l app.kubernetes.io/component=resolver --timeout 180s >/dev/null \
  || fail "resolver pods never became ready"
forward svc/t-wayline-metrics 9153; ctl=$FPORT
for w in "${workers[@]}"; do
  pod=$(pods_on "$w"); [[ -n "$pod" ]] || fail "no resolver pod on $w"
  zone=$(k get pod "$pod" -o jsonpath="{.metadata.labels['topology\.kubernetes\.io/zone']}")
  want=home1; [[ "$w" == "$bare" ]] && want=nozone
  if [[ "$w" == "$bare" ]]; then
    [[ -z "$zone" ]] || fail "pod $pod on the unlabeled node has zone label '$zone'"
  else
    [[ "$zone" == home1 ]] || fail "pod $pod on $w has zone label '$zone': the admission plugin didn't copy it"
  fi
  info=""
  for _ in $(seq 30); do
    info=$({ curl -s --max-time 3 "http://127.0.0.1:$ctl/metrics" || true; } | grep "^wayline_cluster_peer_info{.*pod=\"$pod\"" || true)
    [[ -n "$info" ]] && break; sleep 1
  done
  grep -q "site=\"$want\"" <<<"$info" || fail "the controller sees pod $pod on $w with: $info (want site $want)"
  echo "ok ($pod on $w: zone label '${zone}', site $want)"
done

echo "== 2. the pod on the unlabeled node falls back, says so, and serves"
pod=$(pods_on "$bare")
k logs "$pod" | grep -q 'WAYLINE_CLUSTER_SITE is empty' || fail "no warning in the log of $pod"
for w in "${workers[@]}"; do
  p=$(pods_on "$w"); forward "pod/$p" 9153; port=$FPORT
  want=0; [[ "$w" == "$bare" ]] && want=1
  [[ "$(metric "http://127.0.0.1:$port" wayline_cluster_site_empty)" == "$want" ]] \
    || fail "wayline_cluster_site_empty of $p is '$(metric "http://127.0.0.1:$port" wayline_cluster_site_empty)', want $want"
done
echo "ok (warning logged; wayline_cluster_site_empty 1 on $pod only)"

echo "== 3. the home1 group applies through the zoned pods only"
for w in "${workers[@]}"; do
  p=$(pods_on "$w"); forward "pod/$p" 5353; port=$FPORT
  # Blocked: 0.0.0.0. Not blocked: forwarded to the upstream that isn't there, SERVFAIL.
  got=$(ask "$port" x.site.e2e.test)
  if [[ "$w" == "$bare" ]]; then
    [[ "$got" == "2 " ]] || fail "through $p (site nozone) x.site.e2e.test is '$got', want SERVFAIL (not blocked)"
  else
    [[ "$got" == "0 0.0.0.0" ]] || fail "through $p (site home1) x.site.e2e.test is '$got', want blocked"
  fi
  echo "ok ($p: '$got')"
done

echo "== 4. required: the pod on the unlabeled node runs but isn't ready, and isn't restarted"
helm uninstall t -n "$ns" --wait >/dev/null
k wait --for=delete pod -l app.kubernetes.io/name=wayline --timeout 120s >/dev/null 2>&1 || true
values true > "$E/values.yaml"
helm install t deploy/helm/wayline -n "$ns" -f "$E/values.yaml" >/dev/null || fail "helm install (required)"
k rollout status sts/t-wayline --timeout 180s >/dev/null || fail "the controller never became ready"
for w in "${workers[0]}" "${workers[1]}"; do
  for _ in $(seq 60); do [[ -n "$(pods_on "$w")" ]] && break; sleep 1; done
  k wait --for=condition=Ready "pod/$(pods_on "$w")" --timeout 180s >/dev/null || fail "the resolver pod on zoned $w never became ready"
done
for _ in $(seq 60); do [[ -n "$(pods_on "$bare")" ]] && break; sleep 1; done
pod=$(pods_on "$bare"); [[ -n "$pod" ]] || fail "no resolver pod on $bare"
started=""
for _ in $(seq 90); do
  started=$(k get pod "$pod" -o jsonpath='{.status.containerStatuses[0].started}')
  [[ "$started" == true ]] && break; sleep 1
done
[[ "$started" == true ]] || fail "pod $pod never passed its startup probe"
sleep 20
ready=$(k get pod "$pod" -o jsonpath='{.status.containerStatuses[0].ready}')
restarts=$(k get pod "$pod" -o jsonpath='{.status.containerStatuses[0].restartCount}')
[[ "$ready" == false ]] || fail "pod $pod is ready without a site"
[[ "$restarts" == 0 ]] || fail "pod $pod was restarted $restarts time(s)"
forward "pod/$pod" 9153; port=$FPORT
body=$(curl -s --max-time 3 "http://127.0.0.1:$port/readyz" || true)
code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 3 "http://127.0.0.1:$port/readyz" || true)
[[ "$code" == 503 ]] && grep -q '"reason":"site_missing"' <<<"$body" || fail "/readyz of $pod: $code $body"
[[ "$(curl -s -o /dev/null -w '%{http_code}' --max-time 3 "http://127.0.0.1:$port/readyz?startup=1")" == 200 ]] \
  || fail "the startup view of $pod isn't 200"
[[ "$(metric "http://127.0.0.1:$port" wayline_cluster_site_empty)" == 1 ]] || fail "wayline_cluster_site_empty of $pod isn't 1"
k logs "$pod" | grep -q 'WAYLINE_CLUSTER_SITE_REQUIRED is on' || fail "no required warning in the log of $pod"
echo "ok ($pod: started, not ready for 20 s, 0 restarts, /readyz $code site_missing)"

echo "PASS"
