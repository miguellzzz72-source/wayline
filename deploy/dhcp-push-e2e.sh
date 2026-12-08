#!/usr/bin/env bash
# REQ: T8.2, API-010, FLT-006, AGT-004 (ADR-248; issue 150) — a DHCP server on another host pushes its
# leases, on a running node:
#   1. who may push: an operator, and an agent token that holds `dhcp:push`; not a viewer, an agent
#      with other scopes, or nobody; the `dhcp:push` token can do nothing else and needs a reason;
#   2. bad input (source name, address, MAC, unknown field, too many sources) is a 400;
#   3. a good push names the devices (an ended lease and a loopback address are skipped, `*` is no
#      name), in the leases list and in the query log, and an empty push clears the source;
#   4. a host name always names; a MAC identifies a device only for a source listed in
#      `[clients] dhcp_push_sources` (the answer says `identifies`, the explanation says how);
#   5. the push is audited as `dhcp.push` with the token's identity, and only when it changed the set.
# Needs python3 and curl (and dig, for the query-log check). Nothing leaves this machine: the node
# listens on loopback and has no upstream.
# Usage: deploy/dhcp-push-e2e.sh [path/to/wayline]   (default: target/debug/wayline)
set -euo pipefail
cd "$(dirname "$0")/.."
B=${1:-target/debug/wayline}
B=$(cd "$(dirname "$B")" && pwd)/$(basename "$B")
E=$(mktemp -d)
P=
cleanup() {
  local rc=$?
  [ -n "$P" ] && kill "$P" 2>/dev/null || true
  wait 2>/dev/null || true
  rm -rf "$E"
  exit "$rc"
}
trap cleanup EXIT
fail() {
  echo "FAIL: $*"
  [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error title=$(basename "$0")::FAIL: $*"
  [ -f "$E/node.log" ] && tail -15 "$E/node.log"
  exit 1
}
trap 'fail "line $LINENO: \`$BASH_COMMAND\` failed"' ERR
API=http://127.0.0.1:26992
field() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
cat > "$E/wayline.toml" <<CFG
[node]
name = "dhcp-push-smoke"
data_dir = "$E/data"
[[listen]]
proto = "udp"
addr = "127.0.0.1:25992"
[api]
listen = "127.0.0.1:26992"
[telemetry.metrics]
listen = "127.0.0.1:27992"
[agents]
enabled = true
[clients]
dhcp_push_sources = ["listed"]
CFG
"$B" run -c "$E/wayline.toml" > "$E/node.log" 2>&1 & P=$!
for _ in $(seq 100); do curl -s -o /dev/null "$API/api/v1/auth/status" && break; sleep 0.1; done

J='content-type: application/json'
ST=$(cat "$E/data/setup-token")
CSRF=$(curl -sf -c "$E/admin" -H "$J" \
  -d "{\"setupToken\":\"$ST\",\"username\":\"admin\",\"password\":\"smoke-pass-admin-1\"}" \
  "$API/api/v1/auth/setup" | field 'd["csrfToken"]')
adm() { curl -sf -b "$E/admin" -H "x-csrf-token: $CSRF" -H "$J" "$@"; }
token_for() { # user role scope
  adm -d "{\"username\":\"$1\",\"password\":\"smoke-pass-$1-1\",\"role\":\"$2\"}" "$API/api/v1/users" >/dev/null
  local c; c=$(curl -sf -c "$E/$1" -H "$J" -d "{\"username\":\"$1\",\"password\":\"smoke-pass-$1-1\"}" "$API/api/v1/auth/login" | field 'd["csrfToken"]')
  curl -sf -b "$E/$1" -H "x-csrf-token: $c" -H "$J" -d "{\"name\":\"t\",\"scope\":\"$3\"}" "$API/api/v1/tokens" | field 'd["token"]'
}
OP=$(token_for olga operator write)
VW=$(token_for vic viewer read)
AG=$(adm -d '{"name":"bot","kind":"agent","scopes":["analytics:read","config:read","config:write:*"]}' "$API/api/v1/tokens" | field 'd["token"]')
PU=$(adm -d '{"name":"dhcp-host","kind":"agent","scopes":["dhcp:push"]}' "$API/api/v1/tokens" | field 'd["token"]')

code() { # token body [reason] -> http code (body in $E/out)
  local a=(-s -o "$E/out" -w '%{http_code}' -X POST -H "$J")
  [ "$1" != none ] && a+=(-H "authorization: Bearer $1")
  [ -n "${3:-}" ] && a+=(-H "x-wayline-reason: $3")
  curl "${a[@]}" -d "$2" "$API/api/v1/dhcp/leases"
}
get_code() { # token method path -> http code
  curl -s -o "$E/out" -w '%{http_code}' -X "$2" -H "authorization: Bearer $1" -H "$J" -H 'x-wayline-reason: lease event' "$API$3"
}
expect() { [ "$2" = "$3" ] || fail "$1: wanted $3, got $2 ($(cat "$E/out" 2>/dev/null))"; echo "ok  $1 -> $2"; }

# A local address a query can come from (the node answers on loopback; a source address of this
# host's own reaches it). Without one, the query-log check is skipped, and says so.
LOCAL=$(hostname -I 2>/dev/null | tr ' ' '\n' | grep -E '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$' | grep -v '^127\.' | head -1 || true)
HOSTIP=${LOCAL:-10.9.0.99}
GOOD='{"source":"dnsmasq-main","leases":[{"mac":"aa:bb:cc:00:00:01","ip":"10.9.0.5","hostname":"phone","expiresUnixSeconds":4102444800},{"mac":"aa:bb:cc:00:00:02","ip":"10.9.0.6","hostname":"*"},{"mac":"aa:bb:cc:00:00:03","ip":"10.9.0.7","hostname":"old","expiresUnixSeconds":1000},{"mac":"aa:bb:cc:00:00:04","ip":"127.0.0.1","hostname":"loop"}]}'

echo "== who may push"
expect "no token"            "$(code none "$GOOD")" 401
expect "viewer"              "$(code "$VW" "$GOOD")" 403
expect "agent, other scopes" "$(code "$AG" "$GOOD" "a reason")" 403
expect "dhcp:push, no reason" "$(code "$PU" "$GOOD")" 400
echo "== the dhcp:push token can do nothing else"
expect "read the leases" "$(get_code "$PU" GET /api/v1/dhcp/leases)" 403
expect "read the stats"  "$(get_code "$PU" GET /api/v1/stats/summary)" 403
expect "read the clients" "$(get_code "$PU" GET /api/v1/clients)" 403
expect "write a client"  "$(get_code "$PU" PUT /api/v1/clients/tv)" 403
expect "flush the cache" "$(get_code "$PU" POST /api/v1/cache/flush)" 403
expect "make a token"    "$(get_code "$PU" POST /api/v1/tokens)" 403
echo "== bad input is 400"
expect "bad source" "$(code "$OP" '{"source":"a b","leases":[]}')" 400
expect "bad ip"     "$(code "$OP" '{"source":"s","leases":[{"mac":"aa:bb:cc:00:00:01","ip":"999.1.1.1"}]}')" 400
expect "bad mac"    "$(code "$OP" '{"source":"s","leases":[{"mac":"nope","ip":"10.9.0.5"}]}')" 400
expect "unknown field" "$(code "$OP" '{"source":"s","leases":[],"x":1}')" 400
for i in 1 2 3 4 5 6 7 8; do
  expect "source $i of 8" "$(code "$OP" "{\"source\":\"fill$i\",\"leases\":[{\"mac\":\"aa:bb:cc:00:09:0$i\",\"ip\":\"10.9.1.$i\"}]}")" 200
done
expect "a ninth source" "$(code "$OP" '{"source":"ninth","leases":[{"mac":"aa:bb:cc:00:09:09","ip":"10.9.1.9"}]}')" 400
for i in 1 2 3 4 5 6 7 8; do code "$OP" "{\"source\":\"fill$i\",\"leases\":[]}" >/dev/null; done

echo "== a good push (the dhcp:push token, a source the admin did not list)"
expect "dhcp:push" "$(code "$PU" "$GOOD" "lease event")" 200
python3 - "$E/out" <<'PY' || fail "push answer"
import json,sys; d=json.load(open(sys.argv[1]))
assert d["accepted"]==2 and d["skippedExpired"]==1 and d["skippedUnusable"]==1, d
assert d["identifies"] is False and d["changed"] is True, d
PY
echo "ok  accepted 2, 1 expired and 1 unusable left out, identifies false"
expect "the same push again" "$(code "$PU" "$GOOD" "lease event")" 200
python3 - "$E/out" <<'PY' || fail "repeat answer"
import json,sys; d=json.load(open(sys.argv[1])); assert d["changed"] is False, d
PY
echo "ok  the same list is not a change"
seen() { curl -sf -H "authorization: Bearer $OP" "$API/api/v1/dhcp/leases" | field "[(l['ip'],l.get('hostname')) for l in d['items']]"; }
for _ in $(seq 20); do seen | grep -q "10.9.0.5" && break; sleep 1; done
S=$(seen); echo "leases: $S"
echo "$S" | grep -q "('10.9.0.5', 'phone')" || fail "pushed name not visible"
echo "$S" | grep -q "10.9.0.7" && fail "expired lease shown"
echo "$S" | grep -q "'loop'" && fail "loopback lease shown"

echo "== the name is in the query log"
if [ -n "$LOCAL" ] && command -v dig >/dev/null; then
  code "$OP" "{\"source\":\"dnsmasq-main\",\"leases\":[{\"mac\":\"aa:bb:cc:00:00:01\",\"ip\":\"$LOCAL\",\"hostname\":\"phone\"}]}" >/dev/null
  ok=
  for _ in $(seq 40); do
    dig +time=1 +tries=1 +short -b "$LOCAL" -p 25992 @127.0.0.1 named.e2e.test >/dev/null 2>&1 || true
    if curl -sf -H "authorization: Bearer $OP" "$API/api/v1/queries?name=named.e2e.test" | python3 -c '
import json, sys
rows = json.load(sys.stdin)["items"]
sys.exit(0 if rows and rows[0].get("clientName") == "phone" else 1)'; then ok=1; break; fi
    sleep 1
  done
  [ -n "$ok" ] || fail "the query log doesn't name the device from the pushed host name"
  echo "ok  the query log names $LOCAL as phone"
  code "$OP" "$GOOD" >/dev/null
else
  echo "skip  no local non-loopback address (or no dig): the query-log check is skipped"
fi

echo "== a MAC identifies a device only for a listed source"
put() { # <path> <json>
  local c
  c=$(curl -s -o "$E/put.json" -w '%{http_code}' -b "$E/admin" -X PUT -H "x-csrf-token: $CSRF" -H "$J" -d "$2" "$API$1")
  [ "$c" = 200 ] || fail "PUT $1 answered $c: $(cat "$E/put.json")"
}
put /api/v1/clients/phone '{"match":["aa:bb:cc:00:00:01"],"groups":["default"]}'
put /api/v1/clients/tablet '{"match":["aa:bb:cc:00:00:55"],"groups":["default"]}'
identified() { # ip -> the device and how, from the explanation
  curl -sf -H "authorization: Bearer $OP" "$API/api/v1/explain?name=named.e2e.test&client=$1" | python3 -c '
import json, sys
c = json.load(sys.stdin)["client"]
print(c.get("device") or "-", c.get("identifiedBy") or "-")'
}
# The unlisted source pushed 10.9.0.5 with phone's MAC: it names the address and identifies nothing.
[ "$(identified 10.9.0.5 | cut -d' ' -f2)" != router_mac ] || fail "an unlisted source's MAC identified a device: $(identified 10.9.0.5)"
echo "ok  an unlisted source's MAC identifies nothing ($(identified 10.9.0.5))"
expect "listed source" "$(code "$PU" '{"source":"listed","leases":[{"mac":"aa:bb:cc:00:00:55","ip":"10.9.0.8","hostname":"slate"}]}' "lease event")" 200
python3 - "$E/out" <<'PY' || fail "listed answer"
import json,sys; d=json.load(open(sys.argv[1])); assert d["identifies"] is True and d["changed"] is True, d
PY
ok=
for _ in $(seq 30); do [ "$(identified 10.9.0.8)" = "tablet router_mac" ] && { ok=1; break; }; sleep 1; done
[ -n "$ok" ] || fail "a listed source's MAC did not identify the device: $(identified 10.9.0.8)"
echo "ok  a listed source's MAC identifies tablet (router_mac)"

echo "== an empty push clears the source"
expect "clear" "$(code "$PU" '{"source":"dnsmasq-main","leases":[]}' "lease event")" 200
for _ in $(seq 20); do seen | grep -q "10.9.0.5" || break; sleep 1; done
seen | grep -q "10.9.0.5" && fail "source not cleared"
echo "ok  cleared"

echo "== audit"
adm "$API/api/v1/audit?action=dhcp.push" | python3 -c '
import json, sys
d = json.load(sys.stdin)
rows = d["items"]
assert rows, d
assert any(r["actor"].startswith("agent:dhcp-host") for r in rows), rows
assert not any("phone" in json.dumps(r) for r in rows), "the audit row carries host names"
n = sum(1 for r in rows if r["target"] == "dnsmasq-main")
assert n >= 2, (n, rows)
print("ok  dhcp.push audited with the token identity,", n, "rows for dnsmasq-main (repeats are not audited)")
' || fail "audit rows"
echo "ALL OK"
