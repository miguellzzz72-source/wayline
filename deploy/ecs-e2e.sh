#!/usr/bin/env bash
# REQ: FLT-006, DNS-014, DNS-015, OBS-001 (ADR-223): a trusted forwarder's EDNS Client Subnet
# gives the client's address, end to end behind a real CoreDNS, with Docker giving each "device"
# its own address on one bridge network (172.31.53.0/24, fd00:53:e2e::/64):
#   1. a client behind CoreDNS (`rewrite edns0 subnet set 32 128`) is recognized: .10 (kids) is
#      blocked, .11 (default) is not;
#   2. the query log and the top clients show .10 and .11 with their device names, not CoreDNS;
#   3. a client that forges `+subnet=<.10>/32` through CoreDNS is logged under its own address
#      (CoreDNS's `set` overwrites the option; the capture shows what reached Wayline);
#   4. the same forged option sent directly from an untrusted peer is ignored;
#   5. a /24 from a trusted forwarder (a second CoreDNS, `set 24 56`) falls back to the forwarder;
#   6. an IPv6 client behind CoreDNS (a /128) is recognized;
#   7. each recovered client has its own rate-limit budget behind one forwarder;
#   8. a trusted forwarder outside `allowed_networks` is refused, logged under its own address
#      and its own group (compared with an untrusted peer outside the list);
#   9. a forwarder trusted by its IPv6 address (one /128): a CoreDNS that forwards over IPv6
#      recovers an IPv4 client (a /32 option in an IPv6 query) and an IPv6 client (a /128); the
#      same CoreDNS at an untrusted IPv6 address falls back to that address; a v4-mapped option
#      (::ffff:a.b.c.d/128) from a trusted IPv6 peer is the IPv4 client;
#  10. a real dnsmasq (`add-mac`, `add-subnet=32,128`, with `strip-mac` and `strip-subnet`) sends
#      both options: a trusted EDNS MAC wins
#      over the recovered address for identification, the log keeps the recovered address; with
#      ECS trust only the address identifies; with MAC trust only the log keeps dnsmasq's address;
#      an ECS option the device forges is replaced;
#  11. `ecs = "client"` on an upstream, on two isolated networks with public (documentation)
#      ranges: the upstream gets the recovered client's /24, not the forwarder's; a `strip`
#      upstream gets nothing; answers are cached per client subnet;
#  12. DoH behind nginx (`x_forwarded_for`, `trusted_proxies`): ECS trust goes by the forwarded
#      client, not by nginx; a DoH listener without `x_forwarded_for` sees nginx, and trusts it
#      as listed; an unlisted peer can't connect to the `x_forwarded_for` listener;
#  13. DNS over TCP behind HAProxy `send-proxy-v2`: ECS trust goes by the PROXY address; without
#      PROXY protocol the peer is HAProxy, trusted as listed.
# Nothing leaves the machine: the upstream is another CoreDNS on the network that answers every
# name under ecs.test with 10.53.0.1 (`template`).
# Needs docker, curl, python3, openssl (a throwaway self-signed certificate for DoH). Images:
# coredns/coredns, debian:trixie-slim (runs the binary, which needs glibc 2.39 or later), nginx,
# haproxy, alpine (dig, tcpdump and dnsmasq, built once into a local image).
# Usage: deploy/ecs-e2e.sh [path/to/wayline]   (default: target/debug/wayline)
#        KEEP=1 keeps the work directory (config, logs, capture).
set -euo pipefail
cd "$(dirname "$0")/.."
B=${1:-target/debug/wayline}
B=$(cd "$(dirname "$B")" && pwd)/$(basename "$B")
[ -x "$B" ] || { echo "no binary at $B (cargo build -p wayline --bin wayline)"; exit 2; }
for c in docker curl python3 openssl; do command -v "$c" >/dev/null || { echo "needs $c"; exit 2; }; done

COREDNS_IMAGE=coredns/coredns:1.12.4
RUN_IMAGE=debian:trixie-slim
TOOLS_BASE=alpine:3.22
NGINX_IMAGE=nginx:1.28.0-alpine
HAPROXY_IMAGE=haproxy:3.2.24-alpine
TOOLS=wayline-ecs-e2e-tools:alpine-3.22-2
NET=wayline-ecs-e2e
# Scenario 11's isolated networks, on documentation ranges that `client_subnet` treats as public.
PA=wayline-ecs-e2e-pa   # 198.51.100.0/24: Wayline's second address, CoreDNS, client B
PB=wayline-ecs-e2e-pb   # 203.0.113.0/24: CoreDNS, clients A and C
S=172.31.53      # IPv4 subnet (a /24)
S6=fd00:53:e2e:  # IPv6 subnet (a /64)
TT=$S.53         # Wayline
CD=$S.2          # CoreDNS, `set 32 128`, trusted
CD_ACL=$S.3      # CoreDNS, `set 32 128`, trusted, outside allowed_networks
CD_24=$S.4       # CoreDNS, `set 24 56`, trusted
UP=$S.5          # CoreDNS, Wayline's upstream (answers ecs.test)
OUTSIDE=$S.6     # a peer outside allowed_networks (scenario 8's comparison)
TT6=${S6}:53     # Wayline's IPv6 address
CD6=${S6}:7      # CoreDNS, `set 32 128`, forwards over IPv6, trusted by this /128 only
CD6U=${S6}:8     # the same CoreDNS at an IPv6 address no trust entry covers
RAW6=${S6}:16    # a trusted IPv6 peer that sends its own option (dig), for the v4-mapped case
KID2=$S.18       # kid-phone (kids): the address scenarios 12 and 13 name in their options
DOH_OK=$S.40     # a DoH client inside trust_edns_ecs_from
DOH_NO=$S.41     # a DoH client outside it
NGX=$S.45        # nginx: DoH proxy, inside trust_edns_ecs_from and the listener's trusted_proxies
PP_OK=$S.50      # a DNS-over-TCP client inside trust_edns_ecs_from
PP_NO=$S.51      # one outside it
HAP=$S.55        # HAProxy, inside trust_edns_ecs_from
DM_BOTH=$S.60    # dnsmasq, in trust_edns_mac_from and trust_edns_ecs_from
DM_ECS=$S.61     # dnsmasq, in trust_edns_ecs_from only
DM_MAC=$S.62     # dnsmasq, in trust_edns_mac_from only
DM_CLIENT=$S.65  # the client behind dnsmasq, with a fixed MAC
DM_MACADDR=02:e2:e0:00:00:65
TT_PA=198.51.100.53
CD_PUB_A=198.51.100.2
CD_PUB_B=203.0.113.2
API=http://$TT:8053
C=ecs-e2e        # container name prefix
CONTAINERS=("$C-wayline" "$C-coredns" "$C-coredns-acl" "$C-coredns-24" "$C-upstream" "$C-coredns-v6"
  "$C-coredns-v6-untrusted" "$C-coredns-pub" "$C-nginx" "$C-haproxy" "$C-dnsmasq-both"
  "$C-dnsmasq-ecs" "$C-dnsmasq-mac" "$C-tcpdump")

E=$(mktemp -d)
# The CoreDNS image runs as an unprivileged user: it must read the Corefiles.
chmod 755 "$E"
cleanup() {
  local rc=$?
  docker rm -f "${CONTAINERS[@]}" >/dev/null 2>&1 || true
  docker network rm "$NET" "$PA" "$PB" >/dev/null 2>&1 || true
  if [ "${KEEP:-}" = 1 ]; then echo "work directory kept: $E"; else rm -rf "$E"; fi
  exit "$rc"
}
trap cleanup EXIT
FAILED=0
pass() { echo "PASS: $*"; }
failed() {
  echo "FAIL: $*"
  [ -n "${GITHUB_ACTIONS:-}" ] && echo "::error title=$(basename "$0")::FAIL: $*"
  FAILED=1
}
# A broken setup (not a failed assertion) stops the run.
die() {
  echo "SETUP FAILED: $*"
  docker logs --tail 30 "$C-wayline" 2>&1 || true
  exit 1
}
trap 'die "line $LINENO: \`$BASH_COMMAND\` failed"' ERR

echo "== setup"
# dig, tcpdump and dnsmasq, pinned to one Alpine release, built once. A failed or stuck mirror
# is tried again (three attempts of three minutes each).
if ! docker image inspect "$TOOLS" >/dev/null 2>&1; then
  printf 'FROM %s\nRUN for i in 1 2 3; do timeout 180 apk add --no-cache bind-tools tcpdump dnsmasq && exit 0; sleep 10; done; exit 1\n' \
    "$TOOLS_BASE" | nice -n 19 docker build -q -t "$TOOLS" - >/dev/null
fi
docker rm -f "${CONTAINERS[@]}" >/dev/null 2>&1 || true
docker network rm "$NET" "$PA" "$PB" >/dev/null 2>&1 || true
docker network create --subnet "$S.0/24" --ipv6 --subnet "${S6}:/64" "$NET" >/dev/null
docker network create --internal --subnet 198.51.100.0/24 "$PA" >/dev/null
docker network create --internal --subnet 203.0.113.0/24 "$PB" >/dev/null

mkdir -p "$E/data"
# Throwaway certificate for the DoH listeners and nginx (dig doesn't check it).
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 \
  -subj /CN=ecs-e2e -addext "subjectAltName=IP:$TT,IP:$NGX" \
  -keyout "$E/tls.key" -out "$E/tls.crt" 2>/dev/null
chmod 644 "$E/tls.key" "$E/tls.crt"
# allowed_networks: the whole /24 but .3 (CD_ACL, refused on purpose) and .5 to .7 (UP only
# answers Wayline's own queries, OUTSIDE is refused on purpose, CD6's IPv4 address .7 is
# unused: it forwards over IPv6), plus the bridge's IPv6 network. Ranges listed by hand: a
# network list has no exclusions.
cat > "$E/wayline.toml" <<EOF
[node]
name = "ecs-e2e"
data_dir = "/e2e/data"
[[listen]]
proto = "udp"
addr = "0.0.0.0:53"
[[listen]]
proto = "tcp"
addr = "0.0.0.0:53"
[[listen]]
proto = "udp"
addr = "[$TT6]:53"
[[listen]]
proto = "tcp"
addr = "[$TT6]:53"
# Scenario 12: DoH behind nginx, the client from X-Forwarded-For.
[[listen]]
proto = "doh"
addr = "0.0.0.0:443"
tls = { cert = "/e2e/tls.crt", key = "/e2e/tls.key" }
x_forwarded_for = true
trusted_proxies = ["$NGX/32"]
max_connections_per_address = 0
# Scenario 12c: DoH without forwarded addresses (the peer is nginx).
[[listen]]
proto = "doh"
addr = "0.0.0.0:8443"
tls = { cert = "/e2e/tls.crt", key = "/e2e/tls.key" }
# Scenario 13: DNS over TCP behind HAProxy's PROXY v2 header.
[[listen]]
proto = "tcp"
addr = "0.0.0.0:5353"
proxy_protocol = true
[api]
listen = "0.0.0.0:8053"
# Rows reach the query log within a second (log_rows and log_rows_now count on it).
[telemetry.qlog]
flush_interval_secs = 1
[access]
allowed_networks = ["$S.0/31", "$S.2/32", "$S.4/32", "$S.8/29", "$S.16/28", "$S.32/27",
  "$S.64/26", "$S.128/25", "${S6}:/64", "127.0.0.0/8", "198.51.100.0/24", "203.0.113.0/24"]
# Low enough for scenario 7 to exhaust a budget quickly; every other client sends far fewer.
[ratelimit]
queries = 10
window_secs = 60
action = "refused"
exempt = ["127.0.0.0/8"]
[clients]
# The IPv6 forwarders are trusted by their /128 only: CD6's IPv4 address (.7) isn't listed.
trust_edns_ecs_from = ["$CD/32", "$CD_ACL/32", "$CD_24/32", "$CD6/128", "$RAW6/128",
  "$DOH_OK/32", "$NGX/32", "$PP_OK/32", "$HAP/32", "$DM_BOTH/32", "$DM_ECS/32", "$CD_PUB_A/32"]
trust_edns_mac_from = ["$DM_BOTH/32", "$DM_MAC/32"]
[[upstream]]
name = "zone"
url = "udp://$UP:53"
[[upstream_group]]
name = "default"
members = ["zone"]
# Scenario 11: the same server, sent each client's subnet, for names under client.ecs.test.
[[upstream]]
name = "zone-ecs"
url = "udp://$UP:53"
ecs = "client"
[[upstream_group]]
name = "with-subnet"
members = ["zone-ecs"]
[[route]]
match_suffix = ["client.ecs.test"]
upstream_group = "with-subnet"
[[group]]
name = "kids"
[[client]]
name = "kid-tablet"
match = ["$S.10"]
groups = ["kids"]
[[client]]
name = "parent-laptop"
match = ["$S.11"]
groups = ["default"]
[[client]]
name = "forger"
match = ["$S.12"]
groups = ["default"]
[[client]]
name = "kid-v6"
match = ["${S6}:30"]
groups = ["kids"]
[[client]]
name = "busy-kid"
match = ["$S.13"]
groups = ["kids"]
[[client]]
name = "calm-kid"
match = ["$S.14"]
groups = ["kids"]
[[client]]
name = "kid-phone"
match = ["$KID2"]
groups = ["kids"]
# Scenario 10: one device, by its MAC (kids) and by its address (default).
[[client]]
name = "mac-kid"
match = ["$DM_MACADDR"]
groups = ["kids"]
[[client]]
name = "ip-laptop"
match = ["$DM_CLIENT"]
groups = ["default"]
[[rule]]
id = "kids-block"
action = "block"
domain = "blocked.ecs.test"
groups = ["kids"]
EOF

corefile() { # <subnet set args> [forward target]
  cat <<EOF
.:53 {
    rewrite edns0 subnet set $1
    forward . ${2:-$TT}
    log
}
EOF
}
corefile "32 128" > "$E/Corefile"
corefile "24 56" > "$E/Corefile-24"
corefile "32 128" "[$TT6]:53" > "$E/Corefile-v6"
# The upstream: every A question under ecs.test is 10.53.0.1, unless a rule blocks it (0.0.0.0).
# Not a local record: those answer before filtering.
cat > "$E/Corefile-up" <<'EOF'
ecs.test:53 {
    template IN A ecs.test {
        answer "{{ .Name }} 60 IN A 10.53.0.1"
    }
    log
}
EOF
corefile "32 128" "$TT_PA" > "$E/Corefile-pub"
cat > "$E/nginx.conf" <<EOF
events {}
http {
    access_log /dev/stdout;
    server {
        listen 443 ssl;
        http2 on;
        ssl_certificate /e2e/tls.crt;
        ssl_certificate_key /e2e/tls.key;
        location / {
            proxy_pass https://$TT:443;
            proxy_http_version 1.1;
            proxy_set_header X-Forwarded-For \$proxy_add_x_forwarded_for;
        }
    }
    server {
        listen 8443 ssl;
        http2 on;
        ssl_certificate /e2e/tls.crt;
        ssl_certificate_key /e2e/tls.key;
        location / {
            proxy_pass https://$TT:8443;
            proxy_http_version 1.1;
            proxy_set_header X-Forwarded-For \$proxy_add_x_forwarded_for;
        }
    }
}
EOF
cat > "$E/haproxy.cfg" <<EOF
global
    log stdout format raw local0
defaults
    mode tcp
    log global
    option tcplog
    timeout connect 5s
    timeout client 30s
    timeout server 30s
frontend with_proxy_v2
    bind :53
    default_backend wayline_pp
backend wayline_pp
    server tt $TT:5353 send-proxy-v2
frontend without_proxy
    bind :54
    default_backend wayline_plain
backend wayline_plain
    server tt $TT:53
EOF
chmod 644 "$E"/Corefile* "$E/nginx.conf" "$E/haproxy.cfg"

docker run -d --name "$C-wayline" --network "$NET" --ip "$TT" --ip6 "${S6}:53" --user "$(id -u):$(id -g)" \
  -v "$B:/wayline:ro" -v "$E:/e2e" "$RUN_IMAGE" /wayline run -c /e2e/wayline.toml >/dev/null
docker network connect --ip "$TT_PA" "$PA" "$C-wayline"
# Every UDP DNS packet Wayline sends or receives on any interface, decoded (EDNS options
# included).
docker run -d --name "$C-tcpdump" --network "container:$C-wayline" --cap-add NET_RAW --cap-add NET_ADMIN \
  "$TOOLS" tcpdump -i any -nn -vv -l udp port 53 >/dev/null
for pair in "$C-coredns $CD ${S6}:2 Corefile" "$C-coredns-acl $CD_ACL ${S6}:3 Corefile" \
  "$C-coredns-24 $CD_24 ${S6}:4 Corefile-24" "$C-upstream $UP ${S6}:5 Corefile-up" \
  "$C-coredns-v6 $S.7 $CD6 Corefile-v6" "$C-coredns-v6-untrusted $S.8 $CD6U Corefile-v6"; do
  set -- $pair
  docker run -d --name "$1" --network "$NET" --ip "$2" --ip6 "$3" -v "$E/$4:/Corefile:ro" \
    "$COREDNS_IMAGE" -conf /Corefile >/dev/null
done
docker run -d --name "$C-coredns-pub" --network "$PA" --ip "$CD_PUB_A" -v "$E/Corefile-pub:/Corefile:ro" \
  "$COREDNS_IMAGE" -conf /Corefile >/dev/null
docker network connect --ip "$CD_PUB_B" "$PB" "$C-coredns-pub"
# Every container on $NET gets a fixed IPv6 address too: one Docker picks could be one a
# client of `ask` takes (${S6}:<last octet>).
docker run -d --name "$C-nginx" --network "$NET" --ip "$NGX" --ip6 "${S6}:45" -v "$E/nginx.conf:/etc/nginx/nginx.conf:ro" \
  -v "$E/tls.crt:/e2e/tls.crt:ro" -v "$E/tls.key:/e2e/tls.key:ro" "$NGINX_IMAGE" >/dev/null
docker run -d --name "$C-haproxy" --network "$NET" --ip "$HAP" --ip6 "${S6}:55" \
  -v "$E/haproxy.cfg:/usr/local/etc/haproxy/haproxy.cfg:ro" "$HAPROXY_IMAGE" >/dev/null
for pair in "$C-dnsmasq-both $DM_BOTH" "$C-dnsmasq-ecs $DM_ECS" "$C-dnsmasq-mac $DM_MAC"; do
  set -- $pair
  docker run -d --name "$1" --network "$NET" --ip "$2" --ip6 "${S6}:${2##*.}" "$TOOLS" dnsmasq -k --no-hosts --no-resolv \
    --server="$TT" --add-mac --strip-mac --add-subnet=32,128 --strip-subnet --cache-size=0 --log-queries --log-facility=- >/dev/null
done
for _ in $(seq 100); do
  [ "$(docker inspect -f '{{.State.Running}}' "$C-wayline")" = true ] || die "Wayline exited"
  curl -s --max-time 2 -o /dev/null "$API/api/v1/auth/status" && break
  sleep 0.2
done
curl -s --max-time 2 -o /dev/null "$API/api/v1/auth/status" || die "Wayline's API didn't come up"
ST=$(cat "$E/data/setup-token")
curl -sf -c "$E/jar" -H 'content-type: application/json' \
  -d "{\"setupToken\":\"$ST\",\"username\":\"admin\",\"password\":\"ecs-e2e-pass-1\"}" \
  "$API/api/v1/auth/setup" >/dev/null || die "admin setup"

# ask <client v4> <server> <name> [dig options...]: one A query from a fresh container at
# <client v4> (an IPv6 <server> takes the client's IPv6 address .<last octet> in the /64).
# Prints dig's whole output; `status`, `answer` read it.
# ASK_MAC=<mac> gives the container that MAC address.
ask() {
  local ip=$1 srv=$2 name=$3 v6 mac=()
  shift 3
  v6="${S6}:${ip##*.}"
  [ -n "${ASK_MAC:-}" ] && mac=(--mac-address "$ASK_MAC")
  docker run --rm --network "$NET" --ip "$ip" --ip6 "$v6" "${mac[@]}" "$TOOLS" \
    dig +time=3 +tries=1 +nocookie "@$srv" "$name" A "$@" 2>&1 || true
}
# ask_on <network> <client> <server> <name> [dig options...]: the same on an IPv4-only network.
ask_on() {
  local net=$1 ip=$2 srv=$3 name=$4
  shift 4
  docker run --rm --network "$net" --ip "$ip" "$TOOLS" \
    dig +time=3 +tries=1 +nocookie "@$srv" "$name" A "$@" 2>&1 || true
}
status() { sed -n 's/.*status: \([A-Z]*\),.*/\1/p' <<< "$1" | head -1; }
answer() { awk '/^;; ANSWER SECTION:/{a=1; next} a && NF==0 {exit} a {print $NF}' <<< "$1" | head -1; }
# rows <name>: the query log's rows for <name>, newest first, as
# "client|clientName|group|status|rcode".
rows() {
  curl -sf --max-time 5 -b "$E/jar" "$API/api/v1/queries?name=$1&match=exact" | python3 -c '
import json, sys
for r in json.load(sys.stdin)["items"]:
    print("|".join(str(r.get(k)) for k in ("client", "clientName", "group", "status", "rcode")))
' 2>/dev/null || true
}
# log_rows <name> [prefix]: rows <name>, waiting up to 10 s (ten flush intervals) for a row that
# starts with <prefix> (any row by default).
log_rows() {
  local out=
  for _ in $(seq 50); do
    out=$(rows "$1")
    [ -n "$out" ] && awk -v p="${2:-}" 'index($0, p) == 1 {f = 1} END {exit !f}' <<< "$out" && break
    sleep 0.2
  done
  printf '%s\n' "$out"
}
# log_rows_now <name>: rows <name> after 3 s (three flush intervals), for a query that must not
# be logged.
log_rows_now() {
  sleep 3
  rows "$1"
}
# poll <command...>: the command's output, run again every 0.2 s for up to 10 s until it prints
# something.
poll() {
  local out=
  for _ in $(seq 50); do
    out=$("$@")
    [ -n "$out" ] && break
    sleep 0.2
  done
  printf '%s\n' "$out"
}
coredns_log() { docker logs "$1" 2>&1 | grep -F "$2" || true; }
# capture <name>: the captured packets (queries and answers) for <name>, one line each.
capture() { docker logs "$C-tcpdump" 2>/dev/null | grep -F "? $1. " || true; }
# arriving <name>: the queries for <name> that reached Wayline's DNS port.
arriving() { capture "$1" | grep -E "> ($TT|$TT6|$TT_PA)\.53:" || true; }
# upstream_q <name>: the queries Wayline sent its upstream for <name>.
upstream_q() { capture "$1" | grep -F "> $UP.53:" || true; }
# wire <name>: the sender and EDNS options of the query for <name> that reached Wayline.
wire() {
  arriving "$1" | head -1 | sed -E 's/^.* ([0-9a-f:.]+)\.[0-9]+ > .*(OPT .*)$/    on the wire: from \1: \2/' || true
}
echo "Wayline at $TT, CoreDNS at $CD (set 32 128), $CD_ACL (outside allowed_networks), $CD_24 (set 24 56), upstream $UP,"
echo "  CoreDNS over IPv6 to [$TT6]: $CD6 (trusted /128), $CD6U (untrusted); nginx $NGX, HAProxy $HAP,"
echo "  dnsmasq $DM_BOTH (MAC+ECS trusted), $DM_ECS (ECS), $DM_MAC (MAC); isolated $PA, $PB"

echo
echo "== 1. a client behind CoreDNS is recognized: its group's block applies"
r10=$(ask "$S.10" "$CD" s1.blocked.ecs.test)
r11=$(ask "$S.11" "$CD" s1-parent.blocked.ecs.test)
echo "  .10 kid-tablet  via CoreDNS: $(status "$r10") $(answer "$r10")"
echo "  .11 parent      via CoreDNS: $(status "$r11") $(answer "$r11")"
[ "$(answer "$r10")" = 0.0.0.0 ] && pass "1a .10 (kids) is blocked through CoreDNS" \
  || failed "1a .10 through CoreDNS isn't blocked: $r10"
[ "$(answer "$r11")" = 10.53.0.1 ] && pass "1b .11 (default) is answered through CoreDNS" \
  || failed "1b .11 through CoreDNS: $r11"
echo "  CoreDNS log:"; coredns_log "$C-coredns" s1 | sed 's/^/    /'

echo
echo "== 2. the query log and the top clients show the clients, not CoreDNS"
l10=$(log_rows s1.blocked.ecs.test); l11=$(log_rows s1-parent.blocked.ecs.test)
echo "  log s1.blocked.ecs.test:        $l10"
echo "  log s1-parent.blocked.ecs.test: $l11"
[[ "$l10" == "$S.10|kid-tablet|kids|"* ]] && pass "2a .10 logged as $S.10 kid-tablet (kids)" \
  || failed "2a log row for .10: $l10"
[[ "$l11" == "$S.11|parent-laptop|"* ]] && pass "2b .11 logged as $S.11 parent-laptop" \
  || failed "2b log row for .11: $l11"
top=$(curl -sf -b "$E/jar" "$API/api/v1/stats/top?kind=clients&limit=100" | python3 -c '
import json, sys
print(" ".join("%s=%s" % (i["key"], i["count"]) for i in json.load(sys.stdin)["items"]))') || true
echo "  top clients: $top"
if [[ " $top " == *" $S.10="* && " $top " == *" $S.11="* && " $top " != *" $CD="* ]]; then
  pass "2c the top clients count .10 and .11, and not CoreDNS ($CD)"
else
  failed "2c top clients: $top"
fi

echo
echo "== 3. a client forging +subnet=.10/32 through CoreDNS stays itself"
r12=$(ask "$S.12" "$CD" s3.blocked.ecs.test +subnet="$S.10/32")
l12=$(log_rows s3.blocked.ecs.test)
echo "  .12 forger via CoreDNS, +subnet=$S.10/32: $(status "$r12") $(answer "$r12")"
echo "  log: $l12"
echo "  what reached Wayline (tcpdump in its network namespace):"
{ capture s3.blocked.ecs.test | grep -E "ECS|s3\.blocked" | sed 's/^/    /'; } || true
[ "$(answer "$r12")" = 10.53.0.1 ] && [[ "$l12" == "$S.12|forger|"* ]] \
  && pass "3a the forged option is overwritten by CoreDNS: answered, logged as $S.12 forger" \
  || failed "3a forging through CoreDNS: answer $(answer "$r12"), log $l12"
if capture s3.blocked.ecs.test | grep -q "ECS $S.12/32/0"; then
  pass "3b on the wire, CoreDNS sent ECS $S.12/32 (its own value), not the client's $S.10/32"
elif capture s3.blocked.ecs.test | grep -q "ECS"; then
  failed "3b CoreDNS's option on the wire isn't $S.12/32: $(capture s3.blocked.ecs.test | grep ECS)"
else
  echo "  NOTE: 3b tcpdump didn't decode an ECS option; the log row above is the evidence"
fi
up_q=$(capture s3.blocked.ecs.test | grep -F "> $UP.53:" || true)
[ -n "$up_q" ] && [[ "$up_q" != *ECS* ]] \
  && pass "3c the query Wayline sent upstream carries no ECS option" \
  || failed "3c the upstream query: ${up_q:-not captured}"

echo
echo "== 4. an untrusted peer's ECS is ignored"
r20=$(ask "$S.20" "$TT" s4.blocked.ecs.test +subnet="$S.10/32")
l20=$(log_rows s4.blocked.ecs.test)
echo "  .20 direct, +subnet=$S.10/32: $(status "$r20") $(answer "$r20")"
echo "  log: $l20"
wire s4.blocked.ecs.test
[ "$(answer "$r20")" = 10.53.0.1 ] && [[ "$l20" == "$S.20|"* ]] \
  && pass "4 an untrusted peer's /32 is ignored: not blocked as kids, logged as $S.20" \
  || failed "4 untrusted direct ECS: answer $(answer "$r20"), log $l20"

echo
echo "== 5. a /24 from a trusted forwarder falls back to the forwarder"
r5=$(ask "$S.10" "$CD_24" s5.blocked.ecs.test)
l5=$(log_rows s5.blocked.ecs.test)
echo "  .10 kid-tablet via CoreDNS set 24 56: $(status "$r5") $(answer "$r5")"
echo "  log: $l5"
wire s5.blocked.ecs.test
[ "$(answer "$r5")" = 10.53.0.1 ] && [[ "$l5" == "$CD_24|"* ]] \
  && pass "5 a /24 is ignored: not blocked as kids, logged as the forwarder $CD_24" \
  || failed "5 /24 from a trusted forwarder: answer $(answer "$r5"), log $l5"

echo
echo "== 6. an IPv6 client behind CoreDNS (/128)"
r6=$(ask "$S.30" "${S6}:2" s6.blocked.ecs.test)
l6=$(log_rows s6.blocked.ecs.test)
echo "  ${S6}:30 kid-v6 via CoreDNS [${S6}:2]: $(status "$r6") $(answer "$r6")"
echo "  log: $l6"
wire s6.blocked.ecs.test
echo "  CoreDNS log:"; coredns_log "$C-coredns" s6 | sed 's/^/    /'
[ "$(answer "$r6")" = 0.0.0.0 ] && [[ "$l6" == "${S6}:30|kid-v6|kids|"* ]] \
  && pass "6 the IPv6 client is recognized from a /128: blocked, logged as ${S6}:30 kid-v6" \
  || failed "6 IPv6 client: answer $(answer "$r6"), log $l6"

echo
echo "== 7. each client behind CoreDNS has its own rate-limit budget"
# 15 queries from .13 in one container (the budget is 10 a minute), then one from .14.
docker run --rm --network "$NET" --ip "$S.13" "$TOOLS" sh -c \
  "for i in \$(seq 15); do dig +time=3 +tries=1 +nocookie @$CD s7-busy-\$i.ecs.test A | sed -n 's/.*status: \([A-Z]*\),.*/\1/p'; done" \
  > "$E/busy.txt" 2>&1 || true
busy=$(sort "$E/busy.txt" | uniq -c | tr -s ' \n' ' ')
r14=$(ask "$S.14" "$CD" s7-calm.ecs.test)
l13=$(log_rows s7-busy-15.ecs.test); l14=$(log_rows s7-calm.ecs.test)
echo "  .13 busy-kid, 15 queries via CoreDNS: $busy"
echo "  .14 calm-kid, 1 query via CoreDNS: $(status "$r14") $(answer "$r14")"
echo "  log s7-busy-15: $l13"
echo "  log s7-calm:    $l14"
if grep -q REFUSED "$E/busy.txt" && [ "$(status "$r14")" = NOERROR ] && [ "$(answer "$r14")" = 10.53.0.1 ] \
  && [[ "$l13" == "$S.13|busy-kid|kids|rate_limited|"* ]] && [[ "$l14" == "$S.14|calm-kid|"* ]]; then
  pass "7 .13 is rate limited under its own address, .14 behind the same CoreDNS is still answered"
else
  failed "7 per-client rate limit: .13 $busy, .14 $(status "$r14"), log $l13 / $l14"
fi

echo
echo "== 8. a trusted forwarder outside allowed_networks is refused, logged under its address"
r8=$(ask "$S.10" "$CD_ACL" s8.blocked.ecs.test)
l8=$(log_rows s8.blocked.ecs.test)
# The comparison: an untrusted peer outside the list, naming .10 too (its option is ignored).
r8o=$(ask "$OUTSIDE" "$TT" s8-outside.blocked.ecs.test +subnet="$S.10/32")
l8o=$(log_rows s8-outside.blocked.ecs.test)
echo "  .10 kid-tablet via CoreDNS $CD_ACL: $(status "$r8") $(answer "$r8")"
echo "  log: $l8"
wire s8.blocked.ecs.test
echo "  CoreDNS log:"; coredns_log "$C-coredns-acl" s8 | sed 's/^/    /'
echo "  $OUTSIDE direct (untrusted, outside the list), +subnet=$S.10/32: $(status "$r8o")"
echo "  log: $l8o"
# One row, the forwarder's, refused (clientName is looked up by the logged address, so it says
# nothing about identification).
[ "$(status "$r8")" = REFUSED ] && [ "$(wc -l <<< "$l8")" = 1 ] && [[ "$l8" == "$CD_ACL|"*"|refused|REFUSED" ]] \
  && pass "8a refused by access control, one row, logged as the forwarder $CD_ACL (not .10)" \
  || failed "8a ACL: status $(status "$r8"), log $l8"
# Fields: client|clientName|group|status|rcode. The refusal is the forwarder's, so its group is
# the forwarder's (default, as for any unknown peer), not the one of the client it names (kids).
g8=$(cut -d'|' -f3 <<< "$l8"); g8o=$(cut -d'|' -f3 <<< "$l8o")
kids_top=$(curl -sf -b "$E/jar" "$API/api/v1/stats/top?kind=domains&group=kids&limit=100" | python3 -c '
import json, sys
print(" ".join("%s=%s" % (i["key"], i["count"]) for i in json.load(sys.stdin)["items"]))') || true
echo "  top domains of group kids: $kids_top"
[ -n "$g8" ] && [ "$g8" = "$g8o" ] \
  && pass "8b the refused query's group is the forwarder's ($g8), as for an untrusted peer ($g8o)" \
  || failed "8b the refusal logged under $CD_ACL carries group '$g8' (the recovered client .10's); an untrusted peer outside the list gets '$g8o'"

echo
echo "== 9. a forwarder trusted by its IPv6 address"
r9a=$(ask "$S.10" "$S.7" s9a.blocked.ecs.test)
l9a=$(log_rows s9a.blocked.ecs.test)
echo "  9a .10 kid-tablet via CoreDNS $S.7 (forwards from $CD6): $(status "$r9a") $(answer "$r9a")"
echo "  log: $l9a"
wire s9a.blocked.ecs.test
[ "$(answer "$r9a")" = 0.0.0.0 ] && [[ "$l9a" == "$S.10|kid-tablet|kids|blocked|"* ]] \
  && pass "9a an IPv4 client's /32 in an IPv6 forwarder's query: blocked, logged as $S.10 kid-tablet" \
  || failed "9a IPv4 client via the IPv6 forwarder: answer $(answer "$r9a"), log $l9a"

r9b=$(ask "$S.30" "$CD6" s9b.blocked.ecs.test)
l9b=$(log_rows s9b.blocked.ecs.test)
echo "  9b ${S6}:30 kid-v6 via CoreDNS [$CD6]: $(status "$r9b") $(answer "$r9b")"
echo "  log: $l9b"
wire s9b.blocked.ecs.test
[ "$(answer "$r9b")" = 0.0.0.0 ] && [[ "$l9b" == "${S6}:30|kid-v6|kids|blocked|"* ]] \
  && pass "9b an IPv6 client's /128 via the IPv6 forwarder: blocked, logged as ${S6}:30 kid-v6" \
  || failed "9b IPv6 client via the IPv6 forwarder: answer $(answer "$r9b"), log $l9b"

r9c=$(ask "$S.10" "$S.8" s9c.blocked.ecs.test)
l9c=$(log_rows s9c.blocked.ecs.test)
echo "  9c .10 kid-tablet via CoreDNS $S.8 (forwards from $CD6U, not trusted): $(status "$r9c") $(answer "$r9c")"
echo "  log: $l9c"
wire s9c.blocked.ecs.test
echo "  CoreDNS logs:"
{ coredns_log "$C-coredns-v6" s9; coredns_log "$C-coredns-v6-untrusted" s9; } | sed 's/^/    /'
[ "$(answer "$r9c")" = 10.53.0.1 ] && [[ "$l9c" == "$CD6U|None|default|"* ]] \
  && pass "9c the untrusted IPv6 forwarder's option is ignored: not blocked, logged as $CD6U" \
  || failed "9c untrusted IPv6 forwarder: answer $(answer "$r9c"), log $l9c"

# A forwarder can't reach the plain UDP and TCP listeners as a v4-mapped peer (they are
# V6ONLY), so the v4-mapped case is the option's address: ::ffff:<.10>/128 from a trusted peer.
r9d=$(ask "$S.16" "$TT6" s9d.blocked.ecs.test +subnet="::ffff:$S.10/128")
l9d=$(log_rows s9d.blocked.ecs.test)
echo "  9d trusted peer [$RAW6] direct, +subnet=::ffff:$S.10/128: $(status "$r9d") $(answer "$r9d")"
echo "  log: $l9d"
wire s9d.blocked.ecs.test
[ "$(answer "$r9d")" = 0.0.0.0 ] && [[ "$l9d" == "$S.10|kid-tablet|kids|blocked|"* ]] \
  && pass "9d a v4-mapped /128 is the IPv4 client: blocked, logged as $S.10 kid-tablet" \
  || failed "9d v4-mapped option: answer $(answer "$r9d"), log $l9d"

echo
echo "== 10. dnsmasq: EDNS MAC and ECS from one forwarder"
# fields: client|clientName|group|status|rcode
for case in "a $DM_BOTH both" "b $DM_ECS ecs-only" "c $DM_MAC mac-only"; do
  set -- $case
  r=$(ASK_MAC=$DM_MACADDR ask "$DM_CLIENT" "$2" "s10$1.blocked.ecs.test")
  l=$(log_rows "s10$1.blocked.ecs.test")
  printf -v "r10$1" '%s' "$r"; printf -v "l10$1" '%s' "$l"
  echo "  10$1 $DM_CLIENT ($DM_MACADDR) via dnsmasq $2 (trusted: $3): $(status "$r") $(answer "$r")"
  echo "  log: $l"
  wire "s10$1.blocked.ecs.test"
done
echo "  dnsmasq log (10a):"; docker logs "$C-dnsmasq-both" 2>&1 | grep -F s10a | sed 's/^/    /' || true
# clientName is looked up by the logged address when the log is read, so 10a's row names
# ip-laptop (the device at $DM_CLIENT) next to mac-kid's group, and 10c's names nobody.
[ "$(answer "$r10a")" = 0.0.0.0 ] && [[ "$l10a" == "$DM_CLIENT|"*"|kids|blocked|"* ]] \
  && pass "10a MAC and ECS trusted: identified by the MAC (kids, blocked), logged under $DM_CLIENT" \
  || failed "10a both trusted: answer $(answer "$r10a"), log $l10a"
[ "$(answer "$r10b")" = 10.53.0.1 ] && [[ "$l10b" == "$DM_CLIENT|ip-laptop|default|"* ]] \
  && pass "10b ECS trusted only: identified by the address (ip-laptop, default), logged under $DM_CLIENT" \
  || failed "10b ECS only: answer $(answer "$r10b"), log $l10b"
[ "$(answer "$r10c")" = 0.0.0.0 ] && [[ "$l10c" == "$DM_MAC|"*"|kids|blocked|"* ]] \
  && pass "10c MAC trusted only: identified by the MAC (kids, blocked), logged under dnsmasq $DM_MAC" \
  || failed "10c MAC only: answer $(answer "$r10c"), log $l10c"
if arriving s10a.blocked.ecs.test | grep -q "ECS $DM_CLIENT/32/0" \
  && arriving s10a.blocked.ecs.test | grep -qF "Opt65001 ${DM_MACADDR//:/}"; then
  pass "10d on the wire, dnsmasq's query carries both options (ECS $DM_CLIENT/32 and 65001 ${DM_MACADDR//:/})"
else
  failed "10d dnsmasq's options on the wire: $(arriving s10a.blocked.ecs.test)"
fi
# Without strip-subnet, dnsmasq would pass the device's own option on.
r10e=$(ask "$DM_CLIENT" "$DM_ECS" s10e.blocked.ecs.test +subnet="$S.10/32")
l10e=$(log_rows s10e.blocked.ecs.test)
echo "  10e $DM_CLIENT via dnsmasq $DM_ECS, +subnet=$S.10/32: $(status "$r10e") $(answer "$r10e"); log: $l10e"
[ "$(answer "$r10e")" = 10.53.0.1 ] && [[ "$l10e" == "$DM_CLIENT|ip-laptop|default|"* ]] \
  && pass "10e a forged option through dnsmasq (strip-subnet) is replaced: logged under $DM_CLIENT" \
  || failed "10e forging through dnsmasq: answer $(answer "$r10e"), log $l10e"

echo
echo "== 11. ecs = \"client\": the upstream gets the recovered client's subnet"
echo "  CoreDNS $CD_PUB_A / $CD_PUB_B forwards from $CD_PUB_A to Wayline $TT_PA; upstream $UP"
r11a=$(ask_on "$PB" 203.0.113.77 "$CD_PUB_B" s11a.client.ecs.test)
l11a=$(log_rows s11a.client.ecs.test)
u11a=$(poll upstream_q s11a.client.ecs.test)
echo "  11a 203.0.113.77 via CoreDNS: $(status "$r11a") $(answer "$r11a"); log: $l11a"
wire s11a.client.ecs.test
echo "  upstream query: $(sed -E 's/^.*(OPT .*)$/\1/' <<< "$u11a")"
[ "$(status "$r11a")" = NOERROR ] && [[ "$l11a" == "203.0.113.77|"* ]] \
  && grep -q "ECS 203.0.113.0/24/0" <<< "$u11a" && ! grep -qE "ECS (198\.51\.100\.|203\.0\.113\.77/32)" <<< "$u11a" \
  && pass "11a the upstream gets 203.0.113.0/24 (the client's), not 198.51.100.0/24 (the forwarder's) or a /32" \
  || failed "11a upstream ECS: $u11a (log $l11a)"
r11b=$(ask_on "$PB" 203.0.113.77 "$CD_PUB_B" s11b.ecs.test)
u11b=$(poll upstream_q s11b.ecs.test)
echo "  11b 203.0.113.77 via CoreDNS, a name the strip upstream answers: $(status "$r11b")"
echo "  upstream query: $(sed -E 's/^.*(OPT .*)$/\1/' <<< "$u11b")"
[ -n "$u11b" ] && ! grep -q ECS <<< "$u11b" \
  && pass "11b an upstream at the default (strip) gets no ECS" \
  || failed "11b strip upstream: ${u11b:-no upstream query captured}"
ask_on "$PB" 203.0.113.77 "$CD_PUB_B" s11c.client.ecs.test >/dev/null
ask_on "$PA" 198.51.100.77 "$CD_PUB_A" s11c.client.ecs.test >/dev/null
ask_on "$PB" 203.0.113.78 "$CD_PUB_B" s11c.client.ecs.test >/dev/null
l11c=$(log_rows s11c.client.ecs.test "203.0.113.78|")
# The subnets of the upstream queries for the name, sorted, once both are captured.
subnets11c() { upstream_q s11c.client.ecs.test | { grep -oE "ECS [^]]*" || true; } | sort | tr '\n' ' '; }
for _ in $(seq 50); do
  u11c=$(subnets11c)
  [ "$(wc -w <<< "$u11c")" -ge 4 ] && break
  sleep 0.2
done
echo "  11c 203.0.113.77, 198.51.100.77, then 203.0.113.78 ask one name; log (newest first):"
sed 's/^/    /' <<< "$l11c"
echo "  upstream queries' subnets: $u11c"
[ "$u11c" = "ECS 198.51.100.0/24/0 ECS 203.0.113.0/24/0 " ] \
  && grep -q "^203\.0\.113\.78|.*|cached|" <<< "$l11c" \
  && pass "11c cached per subnet: one upstream query per /24, the third client is a cache hit" \
  || failed "11c per-subnet cache: upstream $u11c, log $(tr '\n' ' ' <<< "$l11c")"

echo
echo "== 12. DoH behind nginx (x_forwarded_for)"
r12a=$(ask "$DOH_OK" "$NGX" s12a.blocked.ecs.test +https +subnet="$KID2/32")
r12b=$(ask "$DOH_NO" "$NGX" s12b.blocked.ecs.test +https +subnet="$KID2/32")
r12c1=$(ask "$DOH_NO" "$NGX" s12c1.blocked.ecs.test +https -p 8443)
r12c2=$(ask "$DOH_NO" "$NGX" s12c2.blocked.ecs.test +https -p 8443 +subnet="$KID2/32")
r12d=$(ask "$DOH_NO" "$TT" s12d.blocked.ecs.test +https)
for t in a b c1 c2; do
  printf -v "l12$t" '%s' "$(log_rows "s12$t.blocked.ecs.test")"
done
echo "  12a  $DOH_OK (trusted) via nginx:443, +subnet=$KID2/32: $(status "$r12a") $(answer "$r12a"); log: $l12a"
echo "  12b  $DOH_NO (not trusted) via nginx:443, +subnet=$KID2/32: $(status "$r12b") $(answer "$r12b"); log: $l12b"
echo "  12c1 $DOH_NO via nginx:8443 (no x_forwarded_for): $(status "$r12c1") $(answer "$r12c1"); log: $l12c1"
echo "  12c2 $DOH_NO via nginx:8443, +subnet=$KID2/32: $(status "$r12c2") $(answer "$r12c2"); log: $l12c2"
echo "  12d  $DOH_NO directly to the x_forwarded_for listener: $(grep -E 'status:|error|failed|timed out|reset|closed' <<< "$r12d" | head -2 | tr '\n' ' ')"
echo "  nginx access log:"; docker logs "$C-nginx" 2>/dev/null | grep -F "/dns-query" | sed 's/^/    /' || true
[ "$(answer "$r12a")" = 0.0.0.0 ] && [[ "$l12a" == "$KID2|kid-phone|kids|blocked|"* ]] \
  && pass "12a a forwarded client in the list: its option is honored ($KID2 kid-phone, blocked)" \
  || failed "12a: answer $(answer "$r12a"), log $l12a"
[ "$(answer "$r12b")" = 10.53.0.1 ] && [[ "$l12b" == "$DOH_NO|None|default|"* ]] \
  && pass "12b a forwarded client outside the list: option ignored though nginx is listed, logged as $DOH_NO" \
  || failed "12b: answer $(answer "$r12b"), log $l12b"
[[ "$l12c1" == "$NGX|"* ]] && [ "$(answer "$r12c2")" = 0.0.0.0 ] && [[ "$l12c2" == "$KID2|kid-phone|kids|"* ]] \
  && pass "12c without x_forwarded_for the peer is nginx ($NGX), and its listed address makes the option count" \
  || failed "12c: log $l12c1 / $l12c2, answer $(answer "$r12c2")"
[ -z "$(status "$r12d")" ] && [ -z "$(log_rows_now s12d.blocked.ecs.test)" ] \
  && pass "12d a peer outside trusted_proxies gets no answer from the x_forwarded_for listener" \
  || failed "12d: $(status "$r12d") $(log_rows_now s12d.blocked.ecs.test)"

echo
echo "== 13. DNS over TCP behind HAProxy (PROXY v2)"
r13a=$(ask "$PP_OK" "$HAP" s13a.blocked.ecs.test +tcp +subnet="$KID2/32")
r13b=$(ask "$PP_NO" "$HAP" s13b.blocked.ecs.test +tcp +subnet="$KID2/32")
r13c1=$(ask "$PP_NO" "$HAP" s13c1.blocked.ecs.test +tcp -p 54)
r13c2=$(ask "$PP_NO" "$HAP" s13c2.blocked.ecs.test +tcp -p 54 +subnet="$KID2/32")
r13d=$(ask "$PP_NO" "$TT" s13d.blocked.ecs.test +tcp -p 5353)
for t in a b c1 c2; do
  printf -v "l13$t" '%s' "$(log_rows "s13$t.blocked.ecs.test")"
done
echo "  13a  $PP_OK (trusted) via HAProxy :53 (send-proxy-v2), +subnet=$KID2/32: $(status "$r13a") $(answer "$r13a"); log: $l13a"
echo "  13b  $PP_NO (not trusted) via HAProxy :53, +subnet=$KID2/32: $(status "$r13b") $(answer "$r13b"); log: $l13b"
echo "  13c1 $PP_NO via HAProxy :54 (no PROXY header): $(status "$r13c1") $(answer "$r13c1"); log: $l13c1"
echo "  13c2 $PP_NO via HAProxy :54, +subnet=$KID2/32: $(status "$r13c2") $(answer "$r13c2"); log: $l13c2"
echo "  13d  $PP_NO directly to the PROXY listener without a header: $(grep -E 'status:|error|failed|timed out|reset|closed' <<< "$r13d" | head -2 | tr '\n' ' ')"
echo "  HAProxy log:"; docker logs "$C-haproxy" 2>&1 | grep -E "with_proxy|without_proxy" | sed 's/^/    /' || true
[ "$(answer "$r13a")" = 0.0.0.0 ] && [[ "$l13a" == "$KID2|kid-phone|kids|blocked|"* ]] \
  && pass "13a a PROXY client in the list: its option is honored ($KID2 kid-phone, blocked)" \
  || failed "13a: answer $(answer "$r13a"), log $l13a"
[ "$(answer "$r13b")" = 10.53.0.1 ] && [[ "$l13b" == "$PP_NO|None|default|"* ]] \
  && pass "13b a PROXY client outside the list: option ignored though HAProxy is listed, logged as $PP_NO" \
  || failed "13b: answer $(answer "$r13b"), log $l13b"
[[ "$l13c1" == "$HAP|"* ]] && [ "$(answer "$r13c2")" = 0.0.0.0 ] && [[ "$l13c2" == "$KID2|kid-phone|kids|"* ]] \
  && pass "13c without PROXY protocol the peer is HAProxy ($HAP), and its listed address makes the option count" \
  || failed "13c: log $l13c1 / $l13c2, answer $(answer "$r13c2")"
[ -z "$(status "$r13d")" ] && [ -z "$(log_rows_now s13d.blocked.ecs.test)" ] \
  && pass "13d a connection without a PROXY header gets no answer from the proxy_protocol listener" \
  || failed "13d: $(status "$r13d") $(log_rows_now s13d.blocked.ecs.test)"

echo
if [ "$FAILED" = 0 ]; then
  echo "ALL PASS"
else
  echo "--- Wayline log (last 40 lines)"
  docker logs --tail 40 "$C-wayline" 2>&1 || true
  echo "SOME SCENARIOS FAILED"
fi
exit "$FAILED"
