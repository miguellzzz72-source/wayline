#!/usr/bin/env bash
# REQ: CLU-009 — T5.10 acceptance on kind with this build's binary: `mode: scaled`.
#   1. the controller creates the cluster; resolver pods join it with the generated Secret and
#      turn ready only once synced (so `helm install --wait` passing proves join + sync);
#   2. DNS answers through a resolver pod;
#   3. a node outside Kubernetes (like a Pi) joins through the cluster port with a token from
#      the controller, and both sides see each other;
#   4. a deleted resolver pod is replaced by a new member, and the old one leaves at once.
#   6. staged rollouts (CLU-013): with nothing set, a change reaches the outside node at once;
#      after `canaries = ["ephemeral"]` through the settings API, the pods are the canaries and
#      the outside node gets the next change only after the bake.
# REQ: OPS-002, OPS-003 (ADR-239, T35.1 AC 4). `KIND=DaemonSet`: the same with a resolver pod
# on each of three nodes, plus a rollout (5) and switching the kind both ways (7, 8).
#
#   deploy/helm/scaled-e2e.sh [path/to/wayline]   (default: target/debug/wayline)
#   KIND=DaemonSet ...   the resolver pods as a DaemonSet, on three nodes
#   KEEP=1 ...   leave the kind cluster running
# Needs docker, kind, kubectl, helm, python3.
set -euo pipefail
cd "$(dirname "$0")/../.."
B=${1:-target/debug/wayline}
B=$(cd "$(dirname "$B")" && pwd)/$(basename "$B")
KIND=${KIND:-Deployment}
case "$KIND" in
  Deployment) name=wayline-scaled; obj=deploy/t-wayline-resolver ;;
  DaemonSet) name=wayline-scaled-ds; obj=ds/t-wayline-resolver ;;
  *) echo "KIND: Deployment or DaemonSet, not '$KIND'"; exit 2 ;;
esac
ns=dns
image=wayline:scaled-e2e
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
  # Annotations are readable without a token (job logs aren't).
  [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error title=$(basename "$0")::FAIL: $*"
  kubectl -n "$ns" get pods -o wide || true
  for p in $(kubectl -n "$ns" get pods -o name 2>/dev/null); do echo "--- $p"; kubectl -n "$ns" logs "$p" --tail=20 || true; done
  [[ -f "$E/pi.log" ]] && { echo "--- outside node"; tail -20 "$E/pi.log"; }
  exit 1
}
k() { kubectl -n "$ns" "$@"; }
# kubectl port-forward exits on some connection errors (a reset forwarded connection, a
# restarted pod): keep each one running for the whole test.
forward() { # target ports
  ( while true; do kubectl -n "$ns" port-forward "$1" "$2" >/dev/null 2>&1; sleep 0.5; done ) &
  FWD=$!
  PIDS+=("$FWD")
}
unforward() { pkill -P "$1" 2>/dev/null || true; kill "$1" 2>/dev/null || true; } # a forward's $FWD
wait_port() { # local port: until a forward accepts connections (at most 20 s)
  for _ in $(seq 40); do
    python3 -c "import socket,sys; socket.create_connection(('127.0.0.1', int(sys.argv[1])), 1)" "$1" 2>/dev/null && return 0
    sleep 0.5
  done
  return 1
}
tcp_q() { # local port, name -> the first A record a pod answers over TCP ('' for none)
  python3 - "$1" "$2" <<'PY'
import socket, struct, sys
q = struct.pack('>HHHHHH', 7, 0x0100, 1, 0, 0, 0) + b''.join(bytes([len(l)]) + l.encode() for l in sys.argv[2].split('.')) + b'\0' + struct.pack('>HH', 1, 1)
s = socket.create_connection(('127.0.0.1', int(sys.argv[1])), 3); s.sendall(struct.pack('>H', len(q)) + q)
n = struct.unpack('>H', s.recv(2))[0]; r = b''
while len(r) < n: r += s.recv(n - len(r))
print('.'.join(str(b) for b in r[-4:]) if struct.unpack('>H', r[6:8])[0] else '')
PY
}
field() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
CSRF=""
login() { # the first admin, once: its session in $E/jar and $CSRF
  [[ -n "$CSRF" ]] && return 0
  forward svc/t-wayline-api 18053:8053
  wait_port 18053 || fail "the port-forward to the API never came up"
  local st
  st=$(k exec sts/t-wayline -- cat /var/lib/wayline/setup-token)
  CSRF=$(curl -sf -c "$E/jar" -H 'content-type: application/json' \
    -d "{\"setupToken\":\"$st\",\"username\":\"admin\",\"password\":\"e2e-password-123\"}" \
    http://127.0.0.1:18053/api/v1/auth/setup | field 'd["csrfToken"]') || fail "couldn't set up the admin"
}
api() { # method path [json] -> HTTP status; the body in out.json
  curl -s -o "$E/out.json" -w '%{http_code}' --max-time 20 -b "$E/jar" -X "$1" -H "x-csrf-token: $CSRF" \
    -H 'content-type: application/json' ${3:+-d "$3"} "http://127.0.0.1:18053/api/v1$2"
}
resolver_pods() { # "pod node" per line, without the pods that are being deleted
  k get pods -l app.kubernetes.io/component=resolver \
    -o jsonpath='{range .items[*]}{.metadata.name} {.spec.nodeName} {.metadata.deletionTimestamp}{"\n"}{end}' \
    | awk 'NF == 2'
}
# REQ: OPS-002, CLU-008 (ADR-239).
api_names_every_pod() {
  local nodes
  nodes=$(kubectl get nodes -o name | wc -l)
  for _ in $(seq 60); do
    resolver_pods > "$E/pods.txt"
    [[ "$(api GET /cluster)" == 200 ]] && python3 - "$E/out.json" "$E/pods.txt" "$nodes" <<'PY' && return 0
import json, sys
members = {n.get('pod'): n.get('kubeNode') for n in json.load(open(sys.argv[1]))['nodes'] if n.get('ephemeral') and n.get('up')}
pods = dict(l.split() for l in open(sys.argv[2]) if l.strip())
one_per_node = len(pods) == int(sys.argv[3]) == len(set(pods.values()))
sys.exit(0 if one_per_node and members == pods else 1)
PY
    sleep 1
  done
  return 1
}
ready_nodes() { # how many Kubernetes nodes have a ready resolver pod (fails when kubectl does)
  k get pods -l app.kubernetes.io/component=resolver \
    -o jsonpath='{range .items[*]}{.spec.nodeName} {.status.conditions[?(@.type=="Ready")].status}{"\n"}{end}' 2>/dev/null \
    | awk '$2 == "True" {print $1}' | sort -u | wc -l
}
metric() { # url name [label-filter] -> value
  { curl -s --max-time 3 "$1/metrics" || true; } | awk -v n="$2" -v f="${3:-}" 'index($1, n) == 1 && (f == "" || index($1, f)) {print $2; exit}'
}

echo "== image and cluster"
mkdir -p "$E/ctx" && cp "$B" "$E/ctx/wayline"
printf '%s\n' 'FROM ubuntu:24.04' 'COPY wayline /usr/local/bin/wayline' \
  'ENTRYPOINT ["/usr/local/bin/wayline"]' 'CMD ["run"]' > "$E/ctx/Dockerfile"
docker build -q -t "$image" "$E/ctx" >/dev/null
if [[ "$KIND" == DaemonSet ]]; then
  printf '%s\n' 'kind: Cluster' 'apiVersion: kind.x-k8s.io/v1alpha4' 'nodes:' \
    '  - role: control-plane' '  - role: worker' '  - role: worker' > "$E/kind.yaml"
  kind create cluster --name "$name" --config "$E/kind.yaml" --wait 180s >/dev/null
else
  kind create cluster --name "$name" --wait 120s >/dev/null
fi
kind load docker-image "$image" --name "$name" >/dev/null

echo "== 1. helm install mode=scaled (waits for every pod to be ready, i.e. joined and synced)"
cat > "$E/values.yaml" <<'EOF'
mode: scaled
image: { repository: wayline, tag: scaled-e2e, pullPolicy: Never }
persistence: { enabled: false }
service: { dns: { type: ClusterIP } }
# How the outside node reaches the controller (a LoadBalancer URL in real life).
cluster: { advertise: ["https://127.0.0.1:19443"] }
config: |
  [[upstream]]
  name = "nowhere"
  url = "udp://127.0.0.1:9"
  [[upstream_group]]
  name = "default"
  members = ["nowhere"]
  [[record]]
  name = "scaled.e2e.test"
  type = "A"
  value = "10.9.8.7"
EOF
if [[ "$KIND" == DaemonSet ]]; then
  # The toleration puts a pod on the control-plane node too: every node of the cluster.
  printf '%s\n' 'resolvers:' '  kind: DaemonSet' '  ephemeralTtlSeconds: 60' '  tolerations:' \
    '    - { key: node-role.kubernetes.io/control-plane, operator: Exists, effect: NoSchedule }' > "$E/resolvers.yaml"
  n=$(kubectl get nodes -o name | wc -l)
else
  echo 'resolvers: { replicas: 2, ephemeralTtlSeconds: 60 }' > "$E/resolvers.yaml"
  n=2
fi
helm install t deploy/helm/wayline -n "$ns" --create-namespace -f "$E/values.yaml" -f "$E/resolvers.yaml" --wait --timeout 300s >/dev/null \
  || fail "helm install --wait"
# Resolver pods are ready only once they applied the controller's configuration.
k wait --for=condition=Ready pod -l app.kubernetes.io/component=resolver --timeout 180s >/dev/null \
  || fail "resolver pods never became ready (joined and synced)"
forward svc/t-wayline-metrics 19153:9153
forward svc/t-wayline-cluster 19443:9443
sleep 2
up=""
for _ in $(seq 30); do up=$(metric http://127.0.0.1:19153 wayline_cluster_peers 'state="up"'); [[ "$up" == "$n" ]] && break; sleep 1; done
[[ "$up" == "$n" ]] || fail "the controller sees $up resolver pods up, not $n"
if [[ "$KIND" == DaemonSet ]]; then
  [[ "$(resolver_pods | wc -l)" == "$n" && "$(resolver_pods | awk '{print $2}' | sort -u | wc -l)" == "$n" ]] \
    || fail "not one resolver pod on each of the $n nodes: $(resolver_pods | tr '\n' ';')"
  [[ "$(k get "$obj" -o jsonpath='{.spec.replicas}/{.spec.updateStrategy.rollingUpdate.maxUnavailable}/{.spec.updateStrategy.rollingUpdate.maxSurge}')" == /0/1 ]] \
    || fail "the DaemonSet has a replica count, or not the new-pod-first update strategy"
  echo "ok ($n resolver pods joined, one on each node)"
else
  echo "ok (2 resolver pods joined)"
fi

echo "== 2. DNS through a resolver pod"
pod=$(k get pods -l app.kubernetes.io/component=resolver -o jsonpath='{.items[0].metadata.name}')
forward "pod/$pod" 15353:5353
pod_fwd=$FWD
wait_port 15353 || fail "the port-forward to $pod never came up"
ans=$(tcp_q 15353 scaled.e2e.test) || ans=""
[[ "$ans" == 10.9.8.7 ]] || fail "resolver pod answered '$ans'"
echo "ok"

if [[ "$KIND" == DaemonSet ]]; then
  echo "== 2a. every node's resolver pod answers DNS"
  port=15353
  resolver_pods > "$E/pods.txt" || fail "couldn't list the resolver pods"
  checked=0
  while read -r p node <&3; do
    [[ "$p" == "$pod" ]] && continue
    port=$((port + 1))
    forward "pod/$p" "$port:5353"
    wait_port "$port" || fail "the port-forward to $p never came up"
    ans=$(tcp_q "$port" scaled.e2e.test) || ans=""
    [[ "$ans" == 10.9.8.7 ]] || fail "resolver pod $p on $node answered '$ans'"
    unforward "$FWD"
    checked=$((checked + 1))
  done 3< "$E/pods.txt"
  [[ "$checked" == $((n - 1)) ]] || fail "checked $checked other resolver pods, not $((n - 1))"
  echo "ok ($n pods)"
fi

echo "== 2b. the controller knows each pod's name, Kubernetes node, and load (T6.14)"
# REQ: CLU-008 — 150 more queries to that pod: over 2 q/s for the last minute.
python3 - <<'PY'
import socket, struct
q = struct.pack('>HHHHHH', 8, 0x0100, 1, 0, 0, 0) + b''.join(bytes([len(l)]) + l.encode() for l in 'scaled.e2e.test'.split('.')) + b'\0' + struct.pack('>HH', 1, 1)
s = socket.create_connection(('127.0.0.1', 15353), 3)
for _ in range(150):
    s.sendall(struct.pack('>H', len(q)) + q)
    n = struct.unpack('>H', s.recv(2))[0]; r = b''
    while len(r) < n: r += s.recv(n - len(r))
PY
knode=$(k get pod "$pod" -o jsonpath='{.spec.nodeName}')
info=""
for _ in $(seq 30); do
  info=$({ curl -s --max-time 3 http://127.0.0.1:19153/metrics || true; } | grep '^wayline_cluster_peer_info{' || true)
  grep -q "pod=\"$pod\"" <<<"$info" && break; sleep 1
done
grep -q "pod=\"$pod\"" <<<"$info" || fail "the controller doesn't report pod $pod: $info"
grep "pod=\"$pod\"" <<<"$info" | grep -q "kube_node=\"$knode\"" || fail "pod $pod isn't on Kubernetes node $knode: $info"
id=$(grep "pod=\"$pod\"" <<<"$info" | sed -n 's/.*{node="\([^"]*\)".*/\1/p' | head -1)
# The rate has two decimals (a whole number before 0.5.0-edge.243).
at_least_2() { awk -v v="${1:-0}" 'BEGIN { exit !(v + 0 >= 2) }'; }
qps=0
for _ in $(seq 30); do
  qps=$(metric http://127.0.0.1:19153 wayline_cluster_peer_queries_per_second "node=\"$id\"")
  at_least_2 "$qps" && break; sleep 1
done
at_least_2 "$qps" || fail "the controller sees ${qps:-0} q/s from pod $pod, not 2 or more"
echo "ok ($pod on $knode, $qps q/s)"
# The pod is deleted below: a forward to it would only fail from then on.
unforward "$pod_fwd"

if [[ "$KIND" == DaemonSet ]]; then
  echo "== 2c. the cluster API names each pod's Kubernetes node"
  login
  api_names_every_pod || fail "the cluster API doesn't place each pod on its node: pods $(tr '\n' ';' < "$E/pods.txt") API $(cat "$E/out.json")"
  echo "ok"
fi

echo "== 3. a node outside Kubernetes joins through the cluster port"
args=(-c /etc/wayline/00-chart.toml -c /etc/wayline/10-values.toml -c /etc/wayline/20-controller.toml)
T=$(k exec sts/t-wayline -- wayline cluster token create --ttl 10m --url https://127.0.0.1:19443 "${args[@]}" 2>/dev/null)
mkdir -p "$E/pi"
cat > "$E/pi.toml" <<EOF
[node]
data_dir = "$E/pi"
[[listen]]
proto = "udp"
addr = "127.0.0.1:25599"
[telemetry.metrics]
listen = "127.0.0.1:29599"
# Every port its own: on a CI runner the default API port (8053) can still be taken by an
# earlier step, and then this node exits at start.
[api]
listen = "127.0.0.1:27599"
[cluster]
listen = "127.0.0.1:28599"
EOF
"$B" cluster join "$T" --site pi -c "$E/pi.toml" >/dev/null || fail "the outside node couldn't join"
# Cluster-link errors are debug-level: keep them for the failure message (WAYLINE_LOG is
# a single level).
WAYLINE_LOG=debug "$B" run -c "$E/pi.toml" > "$E/pi.log" 2>&1 & PIDS+=($!)
seen=""
for _ in $(seq 120); do seen=$(metric http://127.0.0.1:29599 wayline_cluster_peer_up 'site="k8s"'); [[ "$seen" == 1 ]] && break; sleep 0.5; done
if [[ "$seen" != 1 ]]; then
  # Job logs need a token; annotations don't. Log lines carry no module target, so pick the
  # cluster-related ones by content, one annotation each.
  if [ -n "${GITHUB_ACTIONS:-}" ]; then
    grep -viE 'upstream|setup token|list (updated|fetcher)|serving|listening' "$E/pi.log" \
      | grep -iE 'cluster|peer|primary|stream|join|tls|cert|connect|refused|error|warn' \
      | tail -8 | cut -c1-300 | while IFS= read -r l; do echo "::warning title=outside node log::$l"; done
    echo "::warning title=outside node cluster.json::$(tr -d '\n ' < "$E/pi/cluster/cluster.json" | grep -o '"primary_urls":\[[^]]*\]')"
    echo "::warning title=outside node metrics::$({ curl -s --max-time 3 http://127.0.0.1:29599/metrics || true; } | grep '^wayline_cluster' | tr '\n' ' ' | cut -c1-400)"
  fi
  fail "the outside node doesn't see the controller"
fi
for _ in $(seq 30); do up=$(metric http://127.0.0.1:19153 wayline_cluster_peers 'state="up"'); [[ "$up" == $((n + 1)) ]] && break; sleep 1; done
[[ "$up" == $((n + 1)) ]] || fail "the controller sees $up peers up, not $((n + 1))"
# It applies the controller's configuration: blobs come over the URL it connected with, not an
# in-cluster name it can't resolve.
for _ in $(seq 60); do [[ "$(metric http://127.0.0.1:29599 wayline_cluster_sync_error)" == 0 && "$(metric http://127.0.0.1:29599 wayline_cluster_config_seq)" -gt 0 ]] && break; sleep 0.5; done
[[ "$(metric http://127.0.0.1:29599 wayline_cluster_sync_error)" == 0 ]] || fail "the outside node can't apply the controller's configuration"
echo "ok"

echo "== 4. a deleted resolver pod is replaced, and the old one leaves at once"
k delete pod "$pod" --wait=false >/dev/null
# Wait until the old pod is gone, so the peer count below shows it left.
[[ "$KIND" == DaemonSet ]] && { k wait --for=delete "pod/$pod" --timeout 60s >/dev/null || fail "pod $pod was never deleted"; }
k rollout status "$obj" --timeout 180s >/dev/null || fail "the replacement pod never became ready"
# REQ: CLU-009 — it leaves on SIGTERM: well before its 60 s expiry.
for _ in $(seq 30); do
  total=$({ curl -s --max-time 3 http://127.0.0.1:19153/metrics || true; } | awk '/^wayline_cluster_peers\{/ {s += $2} END {print s+0}')
  [[ "$total" == $((n + 1)) ]] && break; sleep 1
done
[[ "$total" == $((n + 1)) ]] || fail "the controller still lists $total peers 30 s after the pod was deleted (it didn't leave)"
if [[ "$KIND" == DaemonSet ]]; then
  api_names_every_pod || fail "the cluster API doesn't show a new pod on $knode: pods $(tr '\n' ';' < "$E/pods.txt")"
fi
echo "ok"

if [[ "$KIND" == DaemonSet ]]; then
  echo "== 5. a rollout starts each node's new pod before it stops the old one"
  # REQ: OPS-002 (ADR-239). Pods are counted here: the DaemonSet's numberReady looks at the
  # oldest pod of a node only, which is the one stopping.
  resolver_pods | awk '{print $1}' | sort > "$E/before.txt"
  k rollout restart "$obj" >/dev/null
  low=$n
  for _ in $(seq 600); do
    st=$(k get "$obj" -o jsonpath='{.status.numberReady}/{.status.updatedNumberScheduled}/{.status.numberAvailable}/{.status.observedGeneration}/{.metadata.generation}' 2>/dev/null) \
      || { sleep 0.2; continue; }
    IFS=/ read -r _ updated available seen gen <<<"$st"
    ready=$(ready_nodes) || { sleep 0.2; continue; }
    (( ready < low )) && low=$ready
    [[ "$seen" == "$gen" && "${updated:-0}" == "$n" && "${available:-0}" == "$n" ]] && break
    sleep 0.2
  done
  [[ "$seen" == "$gen" && "${updated:-0}" == "$n" && "${available:-0}" == "$n" ]] \
    || fail "the rollout didn't finish (ready/updated/available/observed/generation $st)"
  (( low >= n )) || fail "only $low of $n nodes had a ready resolver pod at one point of the rollout"
  resolver_pods | awk '{print $1}' | sort > "$E/after.txt"
  [[ -z "$(comm -12 "$E/before.txt" "$E/after.txt")" ]] || fail "the rollout kept a pod: $(comm -12 "$E/before.txt" "$E/after.txt")"
  api_names_every_pod || fail "after the rollout the cluster API doesn't place each pod on its node: pods $(tr '\n' ';' < "$E/pods.txt")"
  echo "ok (a ready pod on $low of $n nodes throughout)"
else
  echo "== 5. scaling: the controller's view follows within 5 s (the Cluster page polls every 5 s)"
  # REQ: CLU-008 (T6.14 AC) — the topology updates within 10 s when a pod is added or removed.
  peers() { { curl -s --max-time 3 http://127.0.0.1:19153/metrics || true; } | awk '/^wayline_cluster_peers\{state="up"\}/ {print $2+0}'; }
  since() { python3 -c "import time; print(f'{time.time() - $1:.1f}')"; }
  k scale deploy/t-wayline-resolver --replicas=3 >/dev/null
  k rollout status deploy/t-wayline-resolver --timeout 180s >/dev/null || fail "the third resolver pod never became ready"
  t0=$(date +%s.%N)
  for _ in $(seq 100); do [[ "$(peers)" == 4 ]] && break; sleep 0.1; done
  [[ "$(peers)" == 4 ]] || fail "the controller doesn't show the new pod 10 s after it turned ready"
  added=$(since "$t0")
  t0=$(date +%s.%N)
  k scale deploy/t-wayline-resolver --replicas=2 >/dev/null
  for _ in $(seq 100); do [[ "$(peers)" == 3 ]] && break; sleep 0.1; done
  [[ "$(peers)" == 3 ]] || fail "the controller still shows the removed pod 10 s after scaling in"
  removed=$(since "$t0")
  python3 -c "import sys; sys.exit(0 if $added <= 5 and $removed <= 5 else 1)" \
    || fail "the controller took ${added} s (added) / ${removed} s (removed), over 5 s"
  echo "ok (a new pod shows ${added} s after it's ready; a removed one is gone ${removed} s after scaling in)"
fi

echo "== 6. staged rollouts: off by default, then the resolver pods are the canaries (CLU-013)"
login
pi_q() { # name -> the outside node's first A record ('' for none)
  python3 - "$1" <<'PY'
import socket, struct, sys
q = struct.pack('>HHHHHH', 9, 0x0100, 1, 0, 0, 0) + b''.join(bytes([len(l)]) + l.encode() for l in sys.argv[1].split('.')) + b'\0' + struct.pack('>HH', 1, 1)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(1)
try:
    s.sendto(q, ('127.0.0.1', 25599)); r, _ = s.recvfrom(4096)
    print('.'.join(str(b) for b in r[-4:]) if struct.unpack('>H', r[6:8])[0] else '')
except OSError:
    print('TIMEOUT')
PY
}
code=$(api PUT /records/roll1.e2e.test '{"records":[{"type":"A","value":"10.9.8.1"}]}')
[[ "$code" == 200 ]] || fail "the first change answered $code: $(cat "$E/out.json")"
for _ in $(seq 40); do [[ "$(pi_q roll1.e2e.test)" == 10.9.8.1 ]] && break; sleep 0.25; done
[[ "$(pi_q roll1.e2e.test)" == 10.9.8.1 ]] || fail "with no canaries, the outside node didn't get the change at once"
code=$(api PUT /cluster/rollout-settings/default '{"canaries":["ephemeral"],"bake_secs":30}')
[[ "$code" == 200 ]] || fail "the rollout settings answered $code: $(cat "$E/out.json")"
sleep 6   # the publisher's next report
code=$(api PUT /records/roll2.e2e.test '{"records":[{"type":"A","value":"10.9.8.2"}]}')
[[ "$code" == 200 ]] || fail "the second change answered $code: $(cat "$E/out.json")"
stage=""
for _ in $(seq 40); do api GET /cluster/rollout >/dev/null; stage=$(field 'd["stage"]' < "$E/out.json"); [[ "$stage" == canary ]] && break; sleep 0.25; done
[[ "$stage" == canary ]] || fail "the change wasn't staged: $(cat "$E/out.json")"
python3 - "$E/out.json" "$n" <<'PY' || fail "canaries aren't the resolver pods: $(cat "$E/out.json")"
import json, sys
d = json.load(open(sys.argv[1]))
n = int(sys.argv[2])
nodes = {n['site']: n for n in d['nodes']}
pods = [n for n in d['nodes'] if n['site'] == 'k8s' and n['canary']]
sys.exit(0 if len(d['rolloutCanaries']) == n and len(pods) >= n and not nodes['pi']['canary'] else 1)
PY
[[ "$(pi_q roll2.e2e.test)" == "" ]] || fail "the outside node got the change during the bake"
for _ in $(seq 120); do [[ "$(pi_q roll2.e2e.test)" == 10.9.8.2 ]] && break; sleep 0.5; done
[[ "$(pi_q roll2.e2e.test)" == 10.9.8.2 ]] || fail "the outside node never got the change after the bake"
echo "ok (pods first, the outside node after the bake)"

if [[ "$KIND" == DaemonSet ]]; then
  echo "== 7. resolvers.kind on the installed release: Helm deletes one object and creates the other"
  # REQ: OPS-002 (ADR-239). The join Secret is kept, so the new pods join the same cluster.
  helm upgrade t deploy/helm/wayline -n "$ns" -f "$E/values.yaml" -f "$E/resolvers.yaml" \
    --set resolvers.kind=Deployment --wait --timeout 300s >/dev/null || fail "helm upgrade to resolvers.kind=Deployment"
  for _ in $(seq 60); do k get "$obj" >/dev/null 2>&1 || break; sleep 1; done
  k get "$obj" >/dev/null 2>&1 && fail "the DaemonSet is still there after the switch"
  k rollout status deploy/t-wayline-resolver --timeout 180s >/dev/null || fail "the Deployment's pods never became ready"
  [[ "$(k get deploy/t-wayline-resolver -o jsonpath='{.status.readyReplicas}')" == 2 ]] || fail "the Deployment doesn't run 2 ready pods"
  # Two pods and the outside node: the DaemonSet's pods left as they shut down.
  for _ in $(seq 60); do up=$(metric http://127.0.0.1:19153 wayline_cluster_peers 'state="up"'); [[ "$up" == 3 ]] && break; sleep 1; done
  [[ "$up" == 3 ]] || fail "the controller sees $up peers up after the switch, not 3"
  echo "ok (a Deployment with 2 pods, joined)"

  echo "== 8. and back: resolvers.kind DaemonSet on a release that runs the Deployment"
  # REQ: OPS-002 (ADR-239).
  helm upgrade t deploy/helm/wayline -n "$ns" -f "$E/values.yaml" -f "$E/resolvers.yaml" --wait --timeout 300s >/dev/null \
    || fail "helm upgrade to resolvers.kind=DaemonSet"
  for _ in $(seq 60); do k get deploy/t-wayline-resolver >/dev/null 2>&1 || break; sleep 1; done
  k get deploy/t-wayline-resolver >/dev/null 2>&1 && fail "the Deployment is still there after the switch"
  k rollout status "$obj" --timeout 180s >/dev/null || fail "the DaemonSet's pods never became ready"
  api_names_every_pod || fail "after the switch the cluster API doesn't place each pod on its node: pods $(tr '\n' ';' < "$E/pods.txt")"
  for _ in $(seq 60); do up=$(metric http://127.0.0.1:19153 wayline_cluster_peers 'state="up"'); [[ "$up" == $((n + 1)) ]] && break; sleep 1; done
  [[ "$up" == $((n + 1)) ]] || fail "the controller sees $up peers up after the switch back, not $((n + 1))"
  echo "ok ($n pods, one on each node, joined)"
fi
echo PASS
