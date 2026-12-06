#!/usr/bin/env bash
# REQ: CLU-005 — T5.4b acceptance on real processes (ADR-056): two eligible nodes and a
# witness in automatic failover.
#   1. the primary holds a lease granted by a majority (itself + replica + witness);
#   2. kill -9 the primary: the replica is elected within 30 s, and DNS answers 100% of a
#      steady query load throughout;
#   3. the old primary comes back, sees the newer epoch, and follows (it never publishes in
#      its old epoch again).
# REQ: OPS-010 (T13.4, ADR-118) — maintenance and elections:
#   4. with the only other eligible node in maintenance (asked on the primary, done on that
#      node), killing the primary elects nobody until maintenance ends, then that node;
#   5. maintenance on the primary hands over: the replica is elected within the lease window,
#      DNS on the old primary answers 100% throughout, and the old primary follows;
#   6. with handover = false the primary stays primary, and the answer says to promote first.
# REQ: CLU-001, CLU-005 (ADR-205, GitHub issue #121) — a role that changes while the streams stay
# open is announced on them:
#   5b. after the handover, a change made on the new primary reaches the old one (it applies the
#       same version and answers the new name);
#   7. failback: the primary stops, the other node is elected, the stopped node comes back still
#      saying it is the primary of its older epoch: it steps down, the elected node keeps its
#      lease for 30 s, and the witness stays linked to it, never to the node that came back.
# A plain replica, c, joins through r after step 2 (r is the primary then); in 5b it follows the
# handover and applies the same version, moving its link at most once.
# REQ: CLU-005, CLU-001 (ADR-228, GitHub issue #144) — step 1 in each order the cluster can be
# brought up in (E2E_ORDER): a node that has joined and applied no version grants votes to the node
# it joined through, so the primary gets its first lease whenever the others join and start:
#   nowait        (default) the primary starts in automatic failover and the eligible node and the
#                 witness join and start at once, before it has published a version;
#   wait          the same, but they join after the primary has published its first version;
#   joined-first  they join the primary while it runs in manual mode and don't start; the primary
#                 is switched to automatic failover and restarted; then they start. None of them
#                 has applied a version when the primary asks for its lease, in every run.
# E2E_STOP_AFTER=1 ends the run after step 1 (the run is then PASS (stopped after step 1)).
# E2E_PRIMARY_BIN and E2E_JOINER_BIN name another binary for p, and for r, w and c (default: the
# one given), to run a build with another.
# Usage: deploy/cluster/failover-e2e.sh [path/to/wayline]   (default: target/debug/wayline)
set -euo pipefail
B=${1:-target/debug/wayline}
abs() { echo "$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"; }
B=$(abs "$B")
BP=$(abs "${E2E_PRIMARY_BIN:-$B}")
BJ=$(abs "${E2E_JOINER_BIN:-$B}")
ORDER=${E2E_ORDER:-nowait}
case "$ORDER" in
  nowait|wait|joined-first) ;;
  *) echo "E2E_ORDER must be nowait, wait or joined-first (got $ORDER)"; exit 2 ;;
esac
E=$(mktemp -d)
P_PID= R_PID= W_PID= C_PID= LOAD=
cleanup() {
  for p in $P_PID $R_PID $W_PID $C_PID $LOAD; do kill "$p" 2>/dev/null && wait "$p" 2>/dev/null || true; done
  [ "${KEEP:-}" = 1 ] || rm -rf "$E"
}
trap cleanup EXIT
fail() {
  echo "FAIL: $*"
  # Annotations are readable without a token (job logs aren't).
  [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error title=$(basename "$0")::FAIL: $*"
  for n in p0 p r w c p2 r2 r3; do [ -f "$E/$n.log" ] && { echo "--- $n log"; tail -25 "$E/$n.log"; }; done
  [ "${KEEP:-}" = 1 ] && echo "logs kept in $E"
  exit 1
}

node_config() { # name dns-port api-port metrics-port cluster-port
  cat <<EOF
[node]
name = "$1"
data_dir = "$E/$1"
[[listen]]
proto = "udp"
addr = "127.0.0.1:$2"
[api]
listen = "127.0.0.1:$3"
[telemetry.metrics]
listen = "127.0.0.1:$4"
[cluster]
listen = "127.0.0.1:$5"
[[upstream]]
name = "nowhere"
url = "udp://127.0.0.1:9"
[[upstream_group]]
name = "default"
members = ["nowhere"]
[[record]]
name = "a.fo.test"
type = "A"
value = "10.0.0.1"
EOF
}
mkdir -p "$E/p" "$E/r" "$E/w" "$E/c"
node_config p 25401 28101 29101 28541 > "$E/p.toml"
node_config r 25402 28102 29102 28542 > "$E/r.toml"
node_config c 25404 28104 29104 28544 > "$E/c.toml"
# A witness needs only its data directory and cluster port.
cat > "$E/w.toml" <<EOF
[node]
name = "w"
data_dir = "$E/w"
[cluster]
listen = "127.0.0.1:28543"
EOF

cat > "$E/q.py" <<'PY'
import socket, struct, sys, time, random
def query(port, name, timeout=0.5):
    qid = random.randrange(65536)
    q = struct.pack('>HHHHHH', qid, 0x0100, 1, 0, 0, 0)
    q += b''.join(bytes([len(l)]) + l.encode() for l in name.split('.')) + b'\0' + struct.pack('>HH', 1, 1)
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(timeout)
    try:
        s.sendto(q, ('127.0.0.1', port)); r, _ = s.recvfrom(4096)
    except OSError:
        return None
    finally:
        s.close()
    return '.'.join(str(b) for b in r[-4:]) if struct.unpack('>H', r[6:8])[0] else ''
if sys.argv[1] == 'one':
    a = query(int(sys.argv[2]), sys.argv[3]); print(a if a is not None else 'TIMEOUT')
else:  # load port name seconds rate
    port, name, secs, rate = int(sys.argv[2]), sys.argv[3], float(sys.argv[4]), int(sys.argv[5])
    sent = ok = 0; end = time.time() + secs
    while time.time() < end:
        sent += 1; ok += query(port, name, 0.3) == '10.0.0.1'; time.sleep(1 / rate)
    print(ok, sent)
PY
q() { python3 "$E/q.py" one "$@"; }
metric() { # metrics-port name -> value (empty if unreachable)
  curl -s --max-time 2 "http://127.0.0.1:$1/metrics" | awk -v n="$2" '$1 == n {print $2}'
}
wait_metric() { # port name value seconds
  for _ in $(seq $(( $4 * 4 ))); do [ "$(metric "$1" "$2")" = "$3" ] && return 0; sleep 0.25; done
  return 1
}

stop_p() { # ends the primary (TERM, then KILL) and waits for it
  kill -TERM "$P_PID" 2>/dev/null || true
  for _ in $(seq 100); do kill -0 "$P_PID" 2>/dev/null || break; sleep 0.2; done
  kill -9 "$P_PID" 2>/dev/null || true
  wait "$P_PID" 2>/dev/null || true
  P_PID=
}
join() { # retries until the primary's cluster port is up
  for _ in $(seq 40); do "$BJ" cluster join "$T" "$@" >/dev/null 2>&1 && return 0; sleep 0.25; done
  fail "couldn't join: $*"
}

"$BP" cluster init --name fo --advertise https://127.0.0.1:28541 -c "$E/p.toml" >/dev/null
# The mode is automatic failover from the first start, except where the others join before it.
[ "$ORDER" = joined-first ] || "$BP" cluster set-failover auto -c "$E/p.toml" >/dev/null
T=$("$BP" cluster token create --ttl 10m --eligible --witness -c "$E/p.toml" 2>/dev/null)
P_LOG=p; [ "$ORDER" = joined-first ] && P_LOG=p0
"$BP" run -c "$E/p.toml" > "$E/$P_LOG.log" 2>&1 & P_PID=$!
for _ in $(seq 50); do [ "$(q 25401 a.fo.test)" = 10.0.0.1 ] && break; sleep 0.1; done
case "$ORDER" in
  wait)
    # They join once the primary has published its first version (the order this script had
    # before the others could join earlier): a node takes its member list from a version.
    for _ in $(seq 80); do [ "$(metric 29101 wayline_cluster_config_seq)" -ge 1 ] 2>/dev/null && break; sleep 0.25; done
    [ "$(metric 29101 wayline_cluster_config_seq)" -ge 1 ] 2>/dev/null || fail "the primary published no version within 20 s"
    ;;
esac
join --site r --eligible --advertise https://127.0.0.1:28542 -c "$E/r.toml"
join --site w --witness --advertise https://127.0.0.1:28543 -c "$E/w.toml"
if [ "$ORDER" = joined-first ]; then
  # Both have joined and neither runs: when the primary asks for its first lease, nobody has a
  # version. The primary was running in manual mode; it restarts into automatic failover.
  "$BP" cluster set-failover auto -c "$E/p.toml" >/dev/null
  stop_p
fi
T0=$(date +%s%N)
if [ "$ORDER" = joined-first ]; then
  "$BP" run -c "$E/p.toml" > "$E/p.log" 2>&1 & P_PID=$!
fi
"$BJ" run -c "$E/r.toml" > "$E/r.log" 2>&1 & R_PID=$!
"$BJ" cluster witness -c "$E/w.toml" > "$E/w.log" 2>&1 & W_PID=$!

echo "== 1. the primary holds a majority lease"
# From the primary's start, the first pre-vote can come before the others have connected, and its
# retry is 5 to 12.5 s later: joined-first gets 40 s.
LEASE_WAIT=30; [ "$ORDER" = joined-first ] && LEASE_WAIT=40
wait_metric 29101 wayline_cluster_failover_auto 1 30 || fail "automatic failover never turned on at the primary"
wait_metric 29101 wayline_cluster_lease_held 1 "$LEASE_WAIT" || fail "the primary never held a lease (order $ORDER)"
leased_ms=$(( ($(date +%s%N) - T0) / 1000000 ))
wait_metric 29102 wayline_cluster_failover_auto 1 30 || fail "automatic failover never turned on at the replica"
[ "$(metric 29102 wayline_cluster_primary)" = 0 ] || fail "the replica thinks it's primary"
# The replica must hold the cluster key to be able to win.
for _ in $(seq 40); do [ -f "$E/r/cluster/ca.key" ] && break; sleep 0.25; done
[ -f "$E/r/cluster/ca.key" ] || fail "the eligible replica never received the cluster key"
echo "ok (epoch $(metric 29101 wayline_cluster_epoch); order $ORDER; the lease was held ${leased_ms} ms after the nodes were started)"
if [ "${E2E_STOP_AFTER:-}" = 1 ]; then
  echo "PASS (stopped after step 1)"
  exit 0
fi

# An admin, made on the primary; users reach every node (T9.1), for the maintenance steps.
field() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
curl -sf -c "$E/pjar" -H 'content-type: application/json' \
  -d "{\"setupToken\":\"$(cat "$E/p/setup-token")\",\"username\":\"admin\",\"password\":\"e2e-password-123\"}" \
  http://127.0.0.1:28101/api/v1/auth/setup >/dev/null || fail "couldn't set up the admin"
login() { # api-port jar -> CSRF token (retries while users replicate)
  for _ in $(seq 60); do
    t=$(curl -sf -c "$2" -H 'content-type: application/json' -d '{"username":"admin","password":"e2e-password-123"}' \
      "http://127.0.0.1:$1/api/v1/auth/login" 2>/dev/null | field 'd["csrfToken"]' 2>/dev/null) && [ -n "$t" ] && { echo "$t"; return 0; }
    sleep 0.5
  done
  return 1
}
maint() { # api-port jar csrf method node [json] -> HTTP status; the body in m.json
  curl -s -o "$E/m.json" -w '%{http_code}' --max-time 20 -b "$2" -X "$4" -H "x-csrf-token: $3" \
    -H 'content-type: application/json' ${6:+-d "$6"} "http://127.0.0.1:$1/api/v1/nodes/$5/maintenance"
}
record() { # api-port jar csrf name address -> HTTP status; the body in rec.json (a local name, an A record)
  curl -s -o "$E/rec.json" -w '%{http_code}' --max-time 20 -b "$2" -X PUT -H "x-csrf-token: $3" \
    -H 'content-type: application/json' -d "{\"records\":[{\"type\":\"A\",\"value\":\"$5\"}]}" \
    "http://127.0.0.1:$1/api/v1/records/$4"
}
# A node's ID (requests name a node by its ID, site, or pod).
node_id() { "$BP" cluster status -c "$E/$1.toml" | awk '$1 == "node" {print $2; exit}'; }

echo "== 2. kill the primary: the replica is elected, DNS never stops"
python3 "$E/q.py" load 25402 a.fo.test 40 50 > "$E/load.txt" & LOAD=$!
sleep 2
t0=$(date +%s)
kill -9 "$P_PID"; wait "$P_PID" 2>/dev/null || true; P_PID=
wait_metric 29102 wayline_cluster_lease_held 1 40 || fail "the replica wasn't elected within 40 s"
took=$(( $(date +%s) - t0 ))
[ "$took" -le 30 ] || fail "election took $took s (more than 30)"
epoch=$(metric 29102 wayline_cluster_epoch)
[ "$epoch" -ge 2 ] || fail "the new primary's epoch is $epoch"
wait "$LOAD"; LOAD=
read -r ok sent < "$E/load.txt"
[ "$ok" = "$sent" ] || fail "DNS dropped answers during failover: $ok of $sent"
grep -q "elected" "$E/r.log" || fail "the replica's log doesn't record its election"
echo "ok (elected after ${took} s, epoch $epoch; $ok of $sent queries answered)"

echo "== 2b. a plain replica joins through r, the primary now"
# Its joining URLs are r's, then the ones r joined with (p's).
TC=$("$BJ" cluster token create --ttl 10m -c "$E/r.toml" 2>/dev/null) || fail "couldn't make a token on r"
joined=
for _ in $(seq 40); do
  "$BJ" cluster join "$TC" --site c --advertise https://127.0.0.1:28544 -c "$E/c.toml" >/dev/null 2>&1 && { joined=1; break; }
  sleep 0.25
done
[ -n "$joined" ] || fail "c couldn't join through r"
"$BJ" run -c "$E/c.toml" > "$E/c.log" 2>&1 & C_PID=$!
synced= end=$(( $(date +%s) + 30 ))
while [ "$(date +%s)" -lt "$end" ]; do
  rseq=$(metric 29102 wayline_cluster_config_seq || true); cseq=$(metric 29104 wayline_cluster_config_seq || true)
  if [ -n "$rseq" ] && [ "$cseq" = "$rseq" ] && [ "$(q 25404 a.fo.test)" = 10.0.0.1 ]; then synced=1; break; fi
  sleep 0.25
done
[ -n "$synced" ] || fail "c didn't apply r's version within 30 s (c at $(metric 29104 wayline_cluster_config_seq), r at $(metric 29102 wayline_cluster_config_seq))"
[ "$(metric 29104 wayline_cluster_primary)" = 0 ] || fail "c thinks it's primary"
echo "ok (c at version $cseq)"

echo "== 3. the old primary returns and follows"
"$BP" run -c "$E/p.toml" > "$E/p2.log" 2>&1 & P_PID=$!
wait_metric 29101 wayline_cluster_primary 0 30 || fail "the old primary didn't step down"
wait_metric 29101 wayline_cluster_epoch "$epoch" 30 || fail "the old primary didn't adopt epoch $epoch"
[ "$(metric 29102 wayline_cluster_lease_held)" = 1 ] || fail "the new primary lost its lease when the old one returned"
[ "$(q 25401 a.fo.test)" = 10.0.0.1 ] || fail "the old primary doesn't answer after rejoining"
echo "ok"

echo "== 4. a node in maintenance isn't elected (OPS-010)"
sleep 6   # p just restarted: let its streams to r settle (a heartbeat or so)
RCSRF=$(login 28102 "$E/rjar") || fail "the admin can't sign in on the new primary"
P_ID=$(node_id p)
code=$(maint 28102 "$E/rjar" "$RCSRF" POST "$P_ID" '{"forSecs":600,"reason":"e2e: keep p out"}')
[ "$code" = 200 ] || fail "maintenance for p through the primary answered $code: $(cat "$E/m.json")"
grep -q '"handover":"not_needed"' "$E/m.json" || fail "a replica needs no handover: $(cat "$E/m.json")"
[ "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:29101/readyz)" = 503 ] || fail "p is still ready in maintenance"
kill -9 "$R_PID"; wait "$R_PID" 2>/dev/null || true; R_PID=
for _ in $(seq 40); do
  [ "$(metric 29101 wayline_cluster_lease_held)" = 0 ] || fail "p was elected while in maintenance"
  [ "$(q 25401 a.fo.test)" = 10.0.0.1 ] || fail "p stopped answering DNS"
  sleep 1
done
PCSRF=$(login 28101 "$E/pjar") || fail "the admin can't sign in on p"
code=$(maint 28101 "$E/pjar" "$PCSRF" DELETE local)
[ "$code" = 200 ] || fail "ending p's maintenance answered $code: $(cat "$E/m.json")"
t0=$(date +%s)
wait_metric 29101 wayline_cluster_lease_held 1 40 || fail "p wasn't elected after its maintenance ended"
echo "ok (nobody elected for 40 s; p elected $(( $(date +%s) - t0 )) s after its maintenance ended)"

echo "== 5. maintenance on the primary hands over (OPS-010)"
"$BJ" run -c "$E/r.toml" > "$E/r2.log" 2>&1 & R_PID=$!
wait_metric 29102 wayline_cluster_primary 0 30 || fail "r didn't follow after restarting"
for _ in $(seq 60); do [ "$(metric 29102 wayline_cluster_failover_auto)" = 1 ] && break; sleep 0.5; done
for _ in $(seq 60); do [ "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:29102/readyz)" = 200 ] && break; sleep 0.5; done
sleep 6   # a heartbeat or two: p sees r connected and eligible
python3 "$E/q.py" load 25401 a.fo.test 40 50 > "$E/load2.txt" & LOAD=$!
sleep 2
t0=$(date +%s)
cmark=$(wc -l < "$E/c.log")   # c's link is to p now; from here on it moves at most once
code=$(maint 28101 "$E/pjar" "$PCSRF" POST local '{"forSecs":600,"reason":"e2e: hand over"}')
[ "$code" = 200 ] || fail "maintenance on the primary answered $code: $(cat "$E/m.json")"
grep -q '"handover":"started"' "$E/m.json" || fail "the primary didn't start a handover: $(cat "$E/m.json")"
wait_metric 29102 wayline_cluster_lease_held 1 40 || fail "r wasn't elected after the handover started"
took=$(( $(date +%s) - t0 ))
[ "$took" -le 30 ] || fail "the handover took $took s (more than the lease window and a round)"
wait_metric 29101 wayline_cluster_primary 0 30 || fail "the old primary didn't follow"
wait "$LOAD"; LOAD=
read -r ok sent < "$E/load2.txt"
[ "$ok" = "$sent" ] || fail "DNS on the old primary dropped answers during the handover: $ok of $sent"
code=$(maint 28101 "$E/pjar" "$PCSRF" DELETE local)
[ "$code" = 200 ] || fail "ending the old primary's maintenance answered $code"
[ "$(metric 29102 wayline_cluster_lease_held)" = 1 ] || fail "r lost its lease when p's maintenance ended"
echo "ok (r elected after ${took} s; $ok of $sent queries to p answered)"

echo "== 5b. after the handover, a change on r reaches p (CLU-001, ADR-205)"
# r was elected while its streams to p stayed open, and p (the cluster's first node) has no
# joining URL to fall back to: p fetches r's version from r only if it learned on those streams
# that r is the primary, or from the version itself, which names r. c, the plain replica, was
# linked to p: it learns that p is a replica now and moves to r, once.
RCSRF=$(login 28102 "$E/rjar") || fail "the admin can't sign in on the new primary"
code=$(record 28102 "$E/rjar" "$RCSRF" after.fo.test 10.0.0.55)
[ "$code" = 200 ] || fail "a local name on the new primary answered $code: $(cat "$E/rec.json")"
for _ in $(seq 50); do [ "$(q 25402 after.fo.test)" = 10.0.0.55 ] && break; sleep 0.2; done
[ "$(q 25402 after.fo.test)" = 10.0.0.55 ] || fail "the new primary doesn't answer the name made on it"
synced= end=$(( $(date +%s) + 30 ))
while [ "$(date +%s)" -lt "$end" ]; do
  rseq=$(metric 29102 wayline_cluster_config_seq || true); pseq=$(metric 29101 wayline_cluster_config_seq || true)
  if [ -n "$rseq" ] && [ "$pseq" = "$rseq" ] && [ "$(metric 29101 wayline_cluster_sync_error)" = 0 ] \
    && [ "$(q 25401 after.fo.test)" = 10.0.0.55 ]; then synced=1; break; fi
  sleep 0.25
done
[ -n "$synced" ] || fail "the old primary didn't apply the new primary's version within 30 s (p at $(metric 29101 wayline_cluster_config_seq), r at $(metric 29102 wayline_cluster_config_seq), p's sync error $(metric 29101 wayline_cluster_sync_error)): $(grep 'not applied' "$E/p2.log" | tail -1)"
synced= end=$(( $(date +%s) + 30 ))
while [ "$(date +%s)" -lt "$end" ]; do
  rseq=$(metric 29102 wayline_cluster_config_seq || true); cseq=$(metric 29104 wayline_cluster_config_seq || true)
  if [ -n "$rseq" ] && [ "$cseq" = "$rseq" ] && [ "$(q 25404 after.fo.test)" = 10.0.0.55 ]; then synced=1; break; fi
  sleep 0.25
done
[ -n "$synced" ] || fail "c, the plain replica, didn't apply the new primary's version within 30 s (c at $(metric 29104 wayline_cluster_config_seq), r at $(metric 29102 wayline_cluster_config_seq)): $(grep -E 'not applied|linked to a peer' "$E/c.log" | tail -2)"
cmoves=$(tail -n +$((cmark + 1)) "$E/c.log" | grep -c 'the primary answers again' || true)
[ "$cmoves" -le 1 ] || fail "c moved its link $cmoves times after the handover (at most once)"
echo "ok (p at version $pseq, as r; p answers the name made on r; c too, after $cmoves move(s) of its link)"

echo "== 6. handover = false: the primary stays primary (OPS-010)"
RCSRF=$(login 28102 "$E/rjar") || fail "the admin can't sign in on r"
code=$(maint 28102 "$E/rjar" "$RCSRF" POST local '{"forSecs":120,"reason":"e2e: stay","handover":false}')
[ "$code" = 200 ] || fail "maintenance with handover=false answered $code"
grep -q '"handover":"declined"' "$E/m.json" && grep -q 'promote another node first' "$E/m.json" \
  || fail "no note to promote first: $(cat "$E/m.json")"
for _ in $(seq 20); do
  [ "$(metric 29102 wayline_cluster_lease_held)" = 1 ] || fail "the primary lost its lease with handover=false"
  sleep 1
done
code=$(maint 28102 "$E/rjar" "$RCSRF" DELETE local)
[ "$code" = 200 ] || fail "ending r's maintenance answered $code"
echo "ok"

echo "== 7. failback: r stops, p is elected, r comes back; p keeps its lease (CLU-005, ADR-205)"
# The witness links to p while p is a replica and p is elected on that link; r then restarts as
# the primary of its older epoch (its cluster.json says so) until it hears of p's. The witness
# must stay with p, and p must keep its lease.
kill -9 "$R_PID"; wait "$R_PID" 2>/dev/null || true; R_PID=
wait_metric 29101 wayline_cluster_lease_held 1 40 || fail "p wasn't elected after r stopped"
pepoch=$(metric 29101 wayline_cluster_epoch || true)
wmark=$(wc -l < "$E/w.log")   # from here on the witness must never link to r
"$BJ" run -c "$E/r.toml" > "$E/r3.log" 2>&1 & R_PID=$!
wait_metric 29102 wayline_cluster_epoch "$pepoch" 30 || fail "r didn't adopt p's epoch $pepoch after it came back"
wait_metric 29102 wayline_cluster_primary 0 30 || fail "r didn't step down after it came back"
for i in $(seq 30); do
  [ "$(metric 29101 wayline_cluster_lease_held)" = 1 ] || fail "p lost its lease ${i} s after r came back"
  sleep 1
done
link=$(grep 'linked to a peer' "$E/w.log" | tail -1 || true)
case "$link" in
  *"url=https://127.0.0.1:28541 "*|*"url=https://127.0.0.1:28541") ;;
  *) fail "the witness isn't linked to p, the primary: ${link:-no link logged}" ;;
esac
to_r=$(tail -n +$((wmark + 1)) "$E/w.log" | grep -c 'linked to a peer url=https://127.0.0.1:28542' || true)
[ "$to_r" = 0 ] || fail "the witness linked to r $to_r time(s) after r came back"
[ "$(q 25402 after.fo.test)" = 10.0.0.55 ] || fail "r doesn't answer the cluster's names after it came back"
echo "ok (r stepped down to epoch $pepoch; p kept its lease for 30 s; the witness stayed linked to p)"
echo PASS
