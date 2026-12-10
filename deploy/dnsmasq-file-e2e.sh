#!/usr/bin/env bash
# REQ: T8.2, FLT-006, API-010, OBS-005 (ADR-267; issue 150) — a node on the same host as a dnsmasq
# reads its lease file (`[[dnsmasq_leases]]`), on a running node:
#   1. the names of the file's IPv4 leases show in the leases list (an ended lease, an IPv6 line, the
#      `duid` line and `*` as a name give nothing), and the metrics say up, 3 leases, identifies false;
#   2. a file rewritten in place the way dnsmasq does it (emptied, then written whole) keeps the names,
#      a new device is taken, and a removed one goes once a second look agrees;
#   3. a MAC identifies a device only with `identify = true` (a reload) and only while the file is one
#      this user owns that others cannot write: a chmod takes it away within a look, and back;
#   4. a reload that removes the section clears the names and the metrics.
# The file is written by this script (made-up leases in dnsmasq's format): it is NOT a real dnsmasq's
# own output, which a run against a real dnsmasq would show (ADR-267). Needs python3 and curl.
# Nothing leaves this machine: the node listens on loopback and has no upstream.
# Usage: deploy/dnsmasq-file-e2e.sh [path/to/wayline]   (default: target/debug/wayline)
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
  [ -f "$E/node.log" ] && tail -20 "$E/node.log"
  exit 1
}
trap 'fail "line $LINENO: \`$BASH_COMMAND\` failed"' ERR
API=http://127.0.0.1:26996
METRICS=http://127.0.0.1:27996/metrics
FILE="$E/dhcp.leases"
field() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }

write_config() { # identify(true|false) with_section(yes|no)
  {
    cat <<CFG
[node]
name = "dnsmasq-file-smoke"
data_dir = "$E/data"
[[listen]]
proto = "udp"
addr = "127.0.0.1:25996"
[api]
listen = "127.0.0.1:26996"
[telemetry.metrics]
listen = "127.0.0.1:27996"
[[client]]
name = "tablet"
match = ["aa:bb:cc:00:00:55"]
groups = ["default"]
CFG
    if [ "$2" = yes ]; then
      cat <<CFG
[[dnsmasq_leases]]
path = "$FILE"
identify = $1
CFG
    fi
  } > "$E/wayline.toml"
}

END=$(( $(date +%s) + 86400 ))
lease() { echo "$END $1 $2 $3 *"; }
whole() { # extra lines...
  {
    lease aa:bb:cc:00:00:01 10.9.0.5 phone
    lease aa:bb:cc:00:00:02 10.9.0.6 nas
    lease aa:bb:cc:00:00:55 10.9.0.8 slate
    lease aa:bb:cc:00:00:03 10.9.0.7 '*'
    echo "1000 aa:bb:cc:00:00:04 10.9.0.4 old *"
    echo "$END 3 fd00::1234 laptop *"
    echo "duid 00:01:00:01:2a:3b:4c:5d:aa:bb:cc:00:00:ff"
    for l in "$@"; do echo "$l"; done
  } > "$FILE.new"
  # In place, the way dnsmasq writes it: the same file, emptied, then written whole.
  : > "$FILE"
  cat "$FILE.new" >> "$FILE"
  rm -f "$FILE.new"
}

write_config false yes
whole
chmod 644 "$FILE"
"$B" run -c "$E/wayline.toml" > "$E/node.log" 2>&1 & P=$!
for _ in $(seq 100); do curl -s -o /dev/null "$API/api/v1/auth/status" && break; sleep 0.1; done

J='content-type: application/json'
ST=$(cat "$E/data/setup-token")
CSRF=$(curl -sf -c "$E/admin" -H "$J" \
  -d "{\"setupToken\":\"$ST\",\"username\":\"admin\",\"password\":\"smoke-pass-admin-1\"}" \
  "$API/api/v1/auth/setup" | field 'd["csrfToken"]')
adm() { curl -sf -b "$E/admin" -H "x-csrf-token: $CSRF" -H "$J" "$@"; }
adm -d '{"username":"olga","password":"smoke-pass-olga-1","role":"operator"}' "$API/api/v1/users" >/dev/null
C=$(curl -sf -c "$E/olga" -H "$J" -d '{"username":"olga","password":"smoke-pass-olga-1"}' "$API/api/v1/auth/login" | field 'd["csrfToken"]')
OP=$(curl -sf -b "$E/olga" -H "x-csrf-token: $C" -H "$J" -d '{"name":"t","scope":"write"}' "$API/api/v1/tokens" | field 'd["token"]')

seen() { curl -sf -H "authorization: Bearer $OP" "$API/api/v1/dhcp/leases" | field "sorted((l['ip'],l.get('hostname')) for l in d['items'])"; }
wait_for() { # what, command... (up to 40 s)
  local what=$1; shift
  for _ in $(seq 40); do "$@" && return 0; sleep 1; done
  fail "timed out waiting for $what (leases: $(seen))"
}
has() { seen | grep -q "$1"; }
hasnt() { ! seen | grep -q "$1"; }
metric() { curl -sf "$METRICS" | grep -E "^$1" || true; }
identified() { # ip -> "device how" from the explanation
  curl -sf -H "authorization: Bearer $OP" "$API/api/v1/explain?name=named.e2e.test&client=$1" | python3 -c '
import json, sys
c = json.load(sys.stdin)["client"]
print(c.get("device") or "-", c.get("identifiedBy") or "-")'
}

echo "== names from the file"
wait_for "the file's names" has "'phone'"
S=$(seen); echo "leases: $S"
for n in "('10.9.0.5', 'phone')" "('10.9.0.6', 'nas')" "('10.9.0.8', 'slate')"; do
  echo "$S" | grep -qF "$n" || fail "missing $n"
done
echo "$S" | grep -q "10.9.0.4" && fail "an ended lease is shown"
echo "$S" | grep -q "laptop" && fail "an IPv6 lease is shown"
echo "ok  three names; the ended lease, the IPv6 line and the unnamed one give none"
M=$(metric 'wayline_dhcp_file_(up|leases)')
echo "$M" | grep -q 'wayline_dhcp_file_up{source="dnsmasq"} 1' || fail "metrics: $M"
echo "$M" | grep -q 'wayline_dhcp_file_leases{source="dnsmasq",identifies="false"} 4' || fail "metrics: $M"
echo "ok  metrics: up 1, 4 leases (the unnamed one is a lease), identifies false"
[ "$(identified 10.9.0.8 | cut -d' ' -f2)" != router_mac ] || fail "names only, yet a MAC identified: $(identified 10.9.0.8)"
echo "ok  identify is off: nothing identified ($(identified 10.9.0.8))"

echo "== a file rewritten in place"
: > "$FILE"
sleep 8
has "'phone'" || fail "an empty file cleared the names"
echo "ok  an emptied file keeps the names"
whole "$END aa:bb:cc:00:00:06 10.9.0.9 camera *"
wait_for "a new device" has "'camera'"
echo "ok  a new device is taken"
: > "$FILE"
{
  lease aa:bb:cc:00:00:01 10.9.0.5 phone
  lease aa:bb:cc:00:00:55 10.9.0.8 slate
  lease aa:bb:cc:00:00:06 10.9.0.9 camera
} >> "$FILE"
wait_for "a removed device to go" hasnt "'nas'"
has "'phone'" || fail "a removal took more than the removed device"
echo "ok  a removed device goes after a second look"

echo "== identify, by a reload, and the file's mode"
whole
write_config true yes
kill -HUP "$P"
id_is() { [ "$(identified 10.9.0.8)" = "tablet router_mac" ]; }
id_not() { [ "$(identified 10.9.0.8 | cut -d' ' -f2)" != router_mac ]; }
wait_for "identify = true to identify the tablet" id_is
metric 'wayline_dhcp_file_leases' | grep -q 'identifies="true"' || fail "metrics do not say identifies"
echo "ok  identify = true: the MAC identifies tablet (router_mac)"
chmod 666 "$FILE"
wait_for "a writable file to stop identifying" id_not
metric 'wayline_dhcp_file_leases' | grep -q 'identifies="false"' || fail "metrics do not say identifies=false after the chmod"
has "'slate'" || fail "the names went with the identification"
echo "ok  group- and world-writable: names only within a look, the name stays"
chmod 644 "$FILE"
wait_for "the file to identify again" id_is
echo "ok  mode 0644: identifies again"

echo "== the section removed by a reload"
write_config false no
kill -HUP "$P"
wait_for "the names to go" hasnt "'phone'"
[ -z "$(metric 'wayline_dhcp_file_up')" ] || fail "metrics remain: $(metric 'wayline_dhcp_file_up')"
echo "ok  names and metrics are gone"
echo "ALL OK"
