#!/usr/bin/env bash
# REQ: T8.2 (issue 150) — a DHCP server on another host pushes its leases, on a running node:
#   1. who may push: an operator; not a viewer, an agent, or nobody;
#   2. bad input (source name, address, MAC, unknown field) is a 400;
#   3. a good push names the devices (an ended lease is skipped, `*` is no name) and an empty
#      push clears the source;
#   4. the push is audited as `dhcp.push`.
# Usage: deploy/dhcp-push-e2e.sh [path/to/wayline]   (default: target/debug/wayline)
set -euo pipefail
B=${1:-target/debug/wayline}
B=$(cd "$(dirname "$B")" && pwd)/$(basename "$B")
E=$(mktemp -d); P=
trap '[ -n "$P" ] && kill "$P" 2>/dev/null; rm -rf "$E"' EXIT
fail() { echo "FAIL: $*"; tail -15 "$E/node.log" 2>/dev/null; exit 1; }
API=http://127.0.0.1:26992
field() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
cat > "$E/wayline.toml" <<EOF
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
EOF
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

code() { # token body -> http code (body in $E/out)
  local a=(-s -o "$E/out" -w '%{http_code}' -X POST -H "$J")
  [ "$1" != none ] && a+=(-H "authorization: Bearer $1")
  curl "${a[@]}" -d "$2" "$API/api/v1/dhcp/leases"
}
GOOD='{"source":"dnsmasq-main","leases":[{"mac":"aa:bb:cc:00:00:01","ip":"10.9.0.5","hostname":"phone","expiresUnixSeconds":4102444800},{"mac":"aa:bb:cc:00:00:02","ip":"10.9.0.6","hostname":"*"},{"mac":"aa:bb:cc:00:00:03","ip":"10.9.0.7","hostname":"old","expiresUnixSeconds":1000}]}'
expect() { [ "$2" = "$3" ] || fail "$1: wanted $3, got $2 ($(cat "$E/out" 2>/dev/null))"; echo "ok  $1 -> $2"; }

echo "== who may push"
expect "no token"   "$(code none "$GOOD")" 401
expect "viewer"     "$(code "$VW" "$GOOD")" 403
expect "agent"      "$(code "$AG" "$GOOD")" 403
echo "== bad input is 400"
expect "bad source" "$(code "$OP" '{"source":"a b","leases":[]}')" 400
expect "bad ip"     "$(code "$OP" '{"source":"s","leases":[{"mac":"aa:bb:cc:00:00:01","ip":"999.1.1.1"}]}')" 400
expect "bad mac"    "$(code "$OP" '{"source":"s","leases":[{"mac":"nope","ip":"10.9.0.5"}]}')" 400
expect "unknown field" "$(code "$OP" '{"source":"s","leases":[],"x":1}')" 400
echo "== a good push"
expect "operator"   "$(code "$OP" "$GOOD")" 200
python3 - "$E/out" <<'PY' || fail "push answer"
import json,sys; d=json.load(open(sys.argv[1]))
assert d["accepted"]==2 and d["skippedExpired"]==1, d
PY
echo "ok  accepted 2, skipped 1 expired"
seen() { curl -sf -H "authorization: Bearer $OP" "$API/api/v1/dhcp/leases" | field "[(l['ip'],l.get('hostname')) for l in d['items']]"; }
for _ in $(seq 20); do seen | grep -q "10.9.0.5" && break; sleep 1; done
S=$(seen); echo "leases: $S"
echo "$S" | grep -q "('10.9.0.5', 'phone')" || fail "pushed name not visible"
echo "$S" | grep -q "10.9.0.7" && fail "expired lease shown"
echo "== an empty push clears the source"
expect "clear" "$(code "$OP" '{"source":"dnsmasq-main","leases":[]}')" 200
for _ in $(seq 20); do seen | grep -q "10.9.0.5" || break; sleep 1; done
seen | grep -q "10.9.0.5" && fail "source not cleared"
echo "ok  cleared"
echo "== audit"
adm "$API/api/v1/audit" | grep -q "dhcp.push" || fail "no dhcp.push audit row"
echo "ok  dhcp.push audited"
echo "ALL OK"
