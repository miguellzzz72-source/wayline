#!/usr/bin/env bash
# REQ: CLU-010 — rolling upgrade with live traffic: an older build (N-1) and this build (N)
# in one cluster, both ways round, while a client with two DNS servers keeps querying.
#   1. both nodes on N-1; the replica follows;
#   2. the replica upgraded to N follows the N-1 primary (an edit reaches it);
#   3. the primary upgraded to N; the N replica follows;
#   4. the replica back on N-1 follows the N primary (an edit reaches it); REQ: OBS-040, OBS-045
#      (ADR-225) — when N-1 has no Service health overview, the N primary's names the N-1 replica
#      "older_version" (no history), not missing;
#   5. REQ: CLU-013 — a staged rollout with an N-1 replica: a canary on N gets the change first;
#      the N-1 replica gets it only after the bake (an N-1 build without staged rollouts is
#      named a canary too, and is still only ever sent stable versions);
#   6. REQ: FLT-005, CLU-010 — `[[group]] nodes` (only against an N-1 build without the key): with
#      no rollout holding it back, the N-1 replica takes an ordinary version at once and refuses a
#      version that sets the key (its log says the field is unknown), keeping its last; the write
#      names it, and the N nodes take the version;
#   7. REQ: UPS-013, CLU-010 — `[[upstream_group]] backup` (only against an N-1 build without the
#      key): the write names the N-1 replica; once the key is in the shared configuration the replica
#      refuses it and keeps its last version, also for the later changes that don't touch the key; with
#      the key removed first (the order of a rollback) it takes the latest version again; the N
#      replica takes a version that sets it. A restart of the N-1 node with the key set (it would run
#      on its own configuration, ADR-264) and a stored group that carries the key (the N-1 node skips
#      it) are not exercised here;
#   and the client never fails a query (it tries the other server when one doesn't answer).
# Usage: deploy/cluster/upgrade-e2e.sh <old wayline> [new wayline (default target/debug)]
set -euo pipefail
OLD=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
NEW=${2:-target/debug/wayline}
NEW=$(cd "$(dirname "$NEW")" && pwd)/$(basename "$NEW")
E=$(mktemp -d)
P_PID= R_PID= C_PID= LOAD=
cleanup() {
  for p in $P_PID $R_PID $C_PID $LOAD; do kill "$p" 2>/dev/null && wait "$p" 2>/dev/null || true; done
  [ "${KEEP:-}" = 1 ] || rm -rf "$E"
}
trap cleanup EXIT
fail() {
  echo "FAIL: $*"
  # Annotations are readable without a token (job logs aren't).
  [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error title=$(basename "$0")::FAIL: $*"
  for f in "$E"/*.log; do echo "--- $(basename "$f")"; tail -15 "$f"; done
  exit 1
}
echo "old: $("$OLD" --version)   new: $("$NEW" --version)"

node_config() { # name dns-port metrics-port cluster-port value
  cat <<EOF
[node]
name = "$1"
data_dir = "$E/$1"
[[listen]]
proto = "udp"
addr = "127.0.0.1:$2"
[telemetry.metrics]
listen = "127.0.0.1:$3"
[api]
listen = "127.0.0.1:$(( $3 + 100 ))"
[cluster]
listen = "127.0.0.1:$4"
[[upstream]]
name = "nowhere"
url = "udp://127.0.0.1:9"
[[upstream_group]]
name = "default"
members = ["nowhere"]
[[record]]
name = "up.test"
type = "A"
value = "$5"
EOF
}
mkdir -p "$E/p" "$E/r" "$E/c"
node_config p 25501 29201 28641 10.0.0.1 > "$E/p.toml"
node_config r 25502 29202 28642 10.0.0.1 > "$E/r.toml"
node_config c 25503 29203 28643 10.0.0.1 > "$E/c.toml"

cat > "$E/q.py" <<'PY'
import os, socket, struct, sys, time, random
def query(port, name, timeout):
    q = struct.pack('>HHHHHH', random.randrange(65536), 0x0100, 1, 0, 0, 0)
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
    a = query(int(sys.argv[2]), sys.argv[3], 0.5); print(a if a is not None else 'TIMEOUT')
else:  # load primary-port replica-port stop-file: like a client with two DNS servers
    p, r, stop = int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
    sent = ok = 0
    while not os.path.exists(stop):
        sent += 1
        first, second = (p, r) if sent % 2 else (r, p)
        a = query(first, 'up.test', 0.4)
        if not a:
            a = query(second, 'up.test', 0.4)
        ok += bool(a)
        time.sleep(0.02)
    print(ok, sent)
PY
q() { python3 "$E/q.py" one "$@"; }
wait_answer() { # port value seconds
  for _ in $(seq $(( $3 * 10 ))); do [ "$(q "$1" up.test)" = "$2" ] && return 0; sleep 0.1; done
  return 1
}
start_p() { "$1" run -c "$E/p.toml" >> "$E/p.log" 2>&1 & P_PID=$!; }
start_r() { "$1" run -c "$E/r.toml" >> "$E/r.log" 2>&1 & R_PID=$!; }
stop_p() { kill "$P_PID"; wait "$P_PID" 2>/dev/null || true; P_PID=; }
stop_r() { kill "$R_PID"; wait "$R_PID" 2>/dev/null || true; R_PID=; }
edit() { # value: change the record on the primary and reload it
  sed -i "s/^value = \".*\"/value = \"$1\"/" "$E/p.toml"
  kill -HUP "$P_PID"
}

echo "== 1. both on N-1"
"$OLD" cluster init --name up --advertise https://127.0.0.1:28641 -c "$E/p.toml" >/dev/null
start_p "$OLD"
wait_answer 25501 10.0.0.1 10 || fail "the old primary never answered"
# The token decides eligibility (05-01): ask for an eligible one. Builds from before that
# change have no --eligible here and took the joiner's word for it.
T=$("$OLD" cluster token create --eligible --ttl 10m -c "$E/p.toml" 2>/dev/null ||
    "$OLD" cluster token create --ttl 10m -c "$E/p.toml" 2>/dev/null)
# DNS answers a moment before the cluster port listens: retry the join briefly.
joined=
for _ in $(seq 50); do
  if "$OLD" cluster join "$T" --site r --eligible --advertise https://127.0.0.1:28642 -c "$E/r.toml" >/dev/null 2>&1; then
    joined=1; break
  fi
  sleep 0.2
done
[ -n "$joined" ] || fail "the replica couldn't join the old primary"
start_r "$OLD"
wait_answer 25502 10.0.0.1 15 || fail "the old replica never followed"
python3 "$E/q.py" load 25501 25502 "$E/stop" > "$E/load.txt" & LOAD=$!
echo ok

echo "== 2. replica on N follows the N-1 primary"
stop_r; start_r "$NEW"
wait_answer 25502 10.0.0.1 10 || fail "the new replica doesn't answer"
edit 10.0.0.2
wait_answer 25502 10.0.0.2 15 || fail "an edit on the N-1 primary didn't reach the N replica"
echo ok

echo "== 3. primary on N"
stop_p; start_p "$NEW"
wait_answer 25501 10.0.0.2 10 || fail "the new primary doesn't answer"
edit 10.0.0.3
wait_answer 25502 10.0.0.3 15 || fail "an edit on the N primary didn't reach the N replica"
echo ok

echo "== 4. replica back on N-1 follows the N primary"
stop_r; start_r "$OLD"
wait_answer 25502 10.0.0.3 10 || fail "the old replica doesn't answer"
edit 10.0.0.4
wait_answer 25502 10.0.0.4 15 || fail "an edit on the N primary didn't reach the N-1 replica"
# (Only while N-1 is a build without the read: one that has it answers it.)
if ! grep -aq 'monitoring_parts' "$OLD"; then
  ST=$(cat "$E/p/setup-token" 2>/dev/null || true)
  [ -n "$ST" ] || fail "the N primary has no setup token"
  curl -sf -c "$E/jar" -H 'content-type: application/json' \
    -d "{\"setupToken\":\"$ST\",\"username\":\"admin\",\"password\":\"e2e-password-123\"}" \
    http://127.0.0.1:29301/api/v1/auth/setup > /dev/null || fail "couldn't set up the N primary's admin"
  older=
  for _ in $(seq 30); do
    curl -sf -b "$E/jar" 'http://127.0.0.1:29301/api/v1/health/overview?range=1h&detail=summary' > "$E/ov.json" \
      && python3 -c "import json,sys; d=json.load(open(sys.argv[1])); sys.exit(0 if {'node': 'r', 'reason': 'older_version'} in d['missingNodes'] else 1)" "$E/ov.json" \
      && { older=1; break; }
    sleep 1   # an answer is kept 10 s
  done
  [ -n "$older" ] || fail "the N primary's overview doesn't name the N-1 replica as an older version: $(cat "$E/ov.json" 2>/dev/null)"
  echo "  the N primary's overview names the N-1 replica: older_version"
fi
echo ok

echo "== 5. a staged rollout: the N-1 replica gets stable versions only (CLU-013)"
T=$("$NEW" cluster token create --ttl 10m -c "$E/p.toml" 2>/dev/null)
"$NEW" cluster join "$T" --site canary -c "$E/c.toml" >/dev/null || fail "the canary couldn't join"
"$NEW" run -c "$E/c.toml" >> "$E/c.log" 2>&1 & C_PID=$!
wait_answer 25503 10.0.0.4 15 || fail "the canary never synced"
sleep 6   # a heartbeat: the primary knows the canary takes part in rollouts
# An old build without staged rollouts is named too: it must still never be sent a canary
# version. Once the published build has them (edge from T13.2 on), it's simply not named,
# and it still waits out the bake like any other node.
if "$OLD" ctl rollout --help >/dev/null 2>&1; then
  canaries='["site:canary"]'
  echo "  (the old build has staged rollouts: it's a plain node here)"
else
  canaries='["site:canary", "site:r"]'
fi
printf '\n[cluster.rollout]\ncanaries = %s\nbake_secs = 20\n' "$canaries" >> "$E/p.toml"
kill -HUP "$P_PID"
sleep 3   # the settings change is published at once
edit 10.0.0.5
wait_answer 25503 10.0.0.5 10 || fail "the N canary didn't get the change first"
for _ in 1 2 3; do
  a=$(q 25502 up.test)
  [ "$a" = TIMEOUT ] && a=$(q 25502 up.test)   # a slow answer under load isn't the question here
  if [ "$a" != 10.0.0.4 ]; then
    grep -iE "canary|rollout|published cluster" "$E/p.log" | tail -6
    fail "the N-1 replica answered '$a' during the bake (want 10.0.0.4)"
  fi
  sleep 3
done
wait_answer 25502 10.0.0.5 40 || fail "the N-1 replica never got the version after the bake"
grep -q "canary node" "$E/p.log" || fail "the primary didn't stage the change"
echo ok

# REQ: FLT-005, CLU-010 (ADR-220) — `[[group]] nodes`: an N-1 build that doesn't have the key refuses a
# version that sets it (its groups refuse unknown keys) and keeps serving its last; the write
# warns first, naming that member; the N replica takes the same version. Only against a build from
# before the key: one that has it takes it like the N replica does.
if ! grep -aq "isn't a selector: use" "$OLD"; then
  echo "== 6. a group with nodes: the N-1 replica refuses the version and keeps serving its last"
  PCSRF=$(curl -sf -c "$E/jar2" -H 'content-type: application/json' \
      -d '{"username":"admin","password":"e2e-password-123"}' http://127.0.0.1:29301/api/v1/auth/login 2>/dev/null \
      | python3 -c 'import sys,json; print(json.load(sys.stdin)["csrfToken"])' 2>/dev/null || true)
  if [ -z "$PCSRF" ]; then
    ST=$(cat "$E/p/setup-token" 2>/dev/null || true)
    [ -n "$ST" ] || fail "the N primary has no admin and no setup token"
    PCSRF=$(curl -sf -c "$E/jar2" -H 'content-type: application/json' \
        -d "{\"setupToken\":\"$ST\",\"username\":\"admin\",\"password\":\"e2e-password-123\"}" \
        http://127.0.0.1:29301/api/v1/auth/setup | python3 -c 'import sys,json; print(json.load(sys.stdin)["csrfToken"])') \
      || fail "couldn't set up the N primary's admin"
  fi
  curl -sf -b "$E/jar2" -X PUT -H "x-csrf-token: $PCSRF" -H 'content-type: application/json' \
    'http://127.0.0.1:29301/api/v1/groups/x-site?dryRun=true' \
    -d '{"nodes":["site:r"],"networks":["192.168.77.0/24"]}' > "$E/gw.json" || fail "the dry run of the group was refused: $(cat "$E/gw.json" 2>/dev/null)"
  python3 - "$E/gw.json" <<'PY' || fail "the write didn't warn about the older replica: $(cat "$E/gw.json")"
import json, sys
d = json.load(open(sys.argv[1]))
w = [x for x in d["warnings"] if "isn't known to" in x]
assert w and "site r" in w[0] and "earlier version" in w[0], d["warnings"]
PY
  echo "  the write names the N-1 replica"
  # Step 5's staged rollout is still in the settings: it would hold the N-1 replica back whatever the
  # version says. Take it out, so that nothing but the version itself can keep the replica from taking it,
  # and show that with a version that doesn't set `nodes` (the control): the replica takes it at once.
  sed -i '/^\[cluster\.rollout\]$/,/^bake_secs = /d' "$E/p.toml"
  grep -q '^\[cluster\.rollout\]' "$E/p.toml" && fail "the staged rollout is still in the primary's settings"
  kill -HUP "$P_PID"
  sleep 3   # the settings change is published at once
  edit 10.0.0.6
  wait_answer 25503 10.0.0.6 10 || fail "the N canary didn't get the control version"
  wait_answer 25502 10.0.0.6 15 || fail "the N-1 replica didn't take a version that sets no nodes: something other than the key holds it back"
  echo "  without a rollout the N-1 replica takes an ordinary version (the control)"
  printf '\n[[group]]\nname = "x-site"\nnodes = ["site:r"]\nnetworks = ["192.168.77.0/24"]\n' >> "$E/p.toml"
  edit 10.0.0.7
  wait_answer 25503 10.0.0.7 10 || fail "the N canary didn't get the version with the group"
  wait_answer 25501 10.0.0.7 10 || fail "the N primary doesn't serve the version with the group"
  for _ in $(seq 12); do
    a=$(q 25502 up.test)
    [ "$a" = TIMEOUT ] && a=$(q 25502 up.test)
    [ "$a" = 10.0.0.7 ] && fail "the N-1 replica took a version that sets nodes"
    sleep 3
  done
  [ "$(q 25502 up.test)" = 10.0.0.6 ] || fail "the N-1 replica stopped serving its last version"
  # The refusal is the unknown key: the replica says so, and nothing else about the version.
  refused=$(grep -a 'unknown field' "$E/r.log" | grep -a 'nodes' | head -1 | cut -c1-240 || true)
  [ -n "$refused" ] || fail "the N-1 replica's log doesn't say that it refused the unknown field nodes: $(tail -5 "$E/r.log")"
  echo "  the N-1 replica says: $refused"
  stop_r; start_r "$NEW"
  wait_answer 25502 10.0.0.7 40 || fail "the N replica didn't take the version with the group"
  echo ok
fi

# REQ: UPS-013, CLU-010 (ADR-264) — `[[upstream_group]] backup`: an N-1 build that doesn't have the
# key refuses a version that sets it (its groups refuse unknown keys) and keeps serving its last, and
# so takes none of the later changes while the key is there; the write warns first, naming that
# member; with the key removed first (the order of a rollback) the replica takes the latest version
# again; the N replica takes a version that sets it. Only against a build from before the key.
# Not exercised: a restart of the N-1 node while its applied version carries the key (the code runs
# it on its own configuration instead of the cluster's: ADR-264, "Going back"), and a stored
# (API-made) group that carries the key, which the N-1 node skips with a warning.
if ! grep -aq "already a member of this group" "$OLD"; then
  echo "== 7. a group with backup: the N-1 replica refuses the version and keeps serving its last"
  # A state every node can read: no staged rollout (step 5), no group with nodes (step 6), and the
  # upstream the backup will name; the replica on N-1 again, following the N primary.
  sed -i '/^\[cluster\.rollout\]$/,/^bake_secs = /d; /^\[\[group\]\]$/,$d' "$E/p.toml"
  printf '\n[[upstream]]\nname = "spare"\nurl = "udp://127.0.0.1:9"\n' >> "$E/p.toml"
  kill -HUP "$P_PID"
  sleep 3   # the settings change is published at once
  edit 10.0.0.8
  stop_r; start_r "$OLD"
  wait_answer 25502 10.0.0.8 40 || fail "the N-1 replica doesn't follow the N primary before the key is set"
  BCSRF=$(curl -sf -c "$E/jar3" -H 'content-type: application/json' \
      -d '{"username":"admin","password":"e2e-password-123"}' http://127.0.0.1:29301/api/v1/auth/login 2>/dev/null \
      | python3 -c 'import sys,json; print(json.load(sys.stdin)["csrfToken"])' 2>/dev/null || true)
  if [ -z "$BCSRF" ]; then
    ST=$(cat "$E/p/setup-token" 2>/dev/null || true)
    [ -n "$ST" ] || fail "the N primary has no admin and no setup token"
    BCSRF=$(curl -sf -c "$E/jar3" -H 'content-type: application/json' \
        -d "{\"setupToken\":\"$ST\",\"username\":\"admin\",\"password\":\"e2e-password-123\"}" \
        http://127.0.0.1:29301/api/v1/auth/setup | python3 -c 'import sys,json; print(json.load(sys.stdin)["csrfToken"])') \
      || fail "couldn't set up the N primary's admin"
  fi
  backup_group() { # [dryRun=true]: a group `tiered` with a backup, written through the API (no route sends it queries)
    curl -sf -b "$E/jar3" -X PUT -H "x-csrf-token: $BCSRF" -H 'content-type: application/json' \
      "http://127.0.0.1:29301/api/v1/upstream-groups/tiered${1:+?$1}" \
      -d '{"members":["nowhere"],"backup":["spare"]}'
  }
  backup_group dryRun=true > "$E/bw.json" || fail "the dry run of the group with a backup was refused: $(cat "$E/bw.json" 2>/dev/null)"
  python3 - "$E/bw.json" <<'PY' || fail "the write didn't warn about the older replica: $(cat "$E/bw.json")"
import json, sys
d = json.load(open(sys.argv[1]))
w = [x for x in d["warnings"] if "`backup` isn't known to" in x]
assert w and "site r" in w[0] and "earlier version" in w[0] and "before a node is rolled back" in w[0], d["warnings"]
PY
  echo "  the write names the N-1 replica"
  backup_group > /dev/null || fail "the group with a backup was refused"
  edit 10.0.0.9   # a later change that doesn't touch the key
  wait_answer 25501 10.0.0.9 10 || fail "the N primary doesn't serve the version with the key"
  wait_answer 25503 10.0.0.9 15 || fail "the N node didn't take the version with the key"
  for _ in $(seq 10); do
    a=$(q 25502 up.test)
    [ "$a" = TIMEOUT ] && a=$(q 25502 up.test)
    [ "$a" = 10.0.0.9 ] && fail "the N-1 replica took a version that sets backup"
    sleep 2
  done
  [ "$(q 25502 up.test)" = 10.0.0.8 ] || fail "the N-1 replica stopped serving its last version"
  refused=$(grep -a 'unknown field' "$E/r.log" | grep -a 'backup' | head -1 | cut -c1-240 || true)
  [ -n "$refused" ] || fail "the N-1 replica's log doesn't say that it refused the unknown field backup: $(tail -5 "$E/r.log")"
  echo "  the N-1 replica says: $refused"
  # The order of a rollback: the key first. The replica then takes the latest version.
  curl -sf -b "$E/jar3" -X DELETE -H "x-csrf-token: $BCSRF" \
    http://127.0.0.1:29301/api/v1/upstream-groups/tiered > /dev/null || fail "the group with a backup couldn't be removed again"
  wait_answer 25502 10.0.0.9 40 || fail "the N-1 replica didn't take the latest version once the key was removed"
  echo "  with the key removed the N-1 replica takes the latest version"
  stop_r; start_r "$NEW"
  wait_answer 25502 10.0.0.9 15 || fail "the N replica doesn't answer"
  backup_group > /dev/null || fail "the group with a backup was refused (N replica)"
  edit 10.0.0.10
  wait_answer 25502 10.0.0.10 40 || fail "the N replica didn't take the version with the key"
  echo ok
fi

touch "$E/stop"; wait "$LOAD"; LOAD=
read -r ok sent < "$E/load.txt"
echo "client with two servers: $ok of $sent queries answered"
[ "$ok" = "$sent" ] || fail "queries failed during the rolling upgrade"
echo PASS
