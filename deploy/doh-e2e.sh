#!/usr/bin/env bash
# REQ: DNS-003, DNS-020 — DNS over HTTPS end to end against a running node (ADR-039, ADR-194):
#   - a TLS `doh` listener answers `dig +https` (GET and POST) and curl over HTTP/2 and HTTP/1.1,
#     GET and POST; an `X-Forwarded-For` a client sends it is ignored (the log shows the peer);
#   - `/dns-query/<id>` carries a client ID: the query log shows the row in the group of the
#     `[[client]]` that matches `id:<id>` (the log keeps the client's group, not the ID itself);
#   - a `proxy_protocol` listener takes the client from a PROXY v2 header sent before TLS, in the
#     shape Caddy sends (TCP4, source port 0, an all-zero destination), and the log shows it, not
#     the request's own `X-Forwarded-For`;
#   - a listener with `trusted_proxies` and `x_forwarded_for` takes the client from
#     `X-Forwarded-For` for a listed peer (127.0.0.2; the listed hop in the header is skipped),
#     closes an unlisted peer at accept (counted
#     in wayline_doh_forwarded_refused_total{reason="unlisted_peer"}), and refuses a request
#     without the header with 403: on HTTP/2 the connection stays open for the next request, on
#     HTTP/1.1 it is closed.
# Needs dig (with +https), curl (with HTTP/2), openssl and python3. Nothing leaves this machine:
# the names are `[[record]]`s and the upstream is a closed port. The listed peer is 127.0.0.2,
# which Linux puts on the loopback interface with the rest of 127.0.0.0/8.
# Usage: deploy/doh-e2e.sh [path/to/wayline]   (default: target/debug/wayline)
set -euo pipefail
cd "$(dirname "$0")/.."
B=${1:-target/debug/wayline}
B=$(cd "$(dirname "$B")" && pwd)/$(basename "$B")
E=$(mktemp -d)
P=
cleanup() {
  local rc=$?
  [ -n "$P" ] && kill "$P" 2>/dev/null && { wait "$P" 2>/dev/null || true; }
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
for t in dig curl openssl python3; do command -v "$t" >/dev/null || { echo "needs $t"; exit 2; }; done
curl -V | grep -qi 'HTTP2' || { echo "needs a curl with HTTP/2"; exit 2; }
python3 -c 'import socket; socket.socket().bind(("127.0.0.2", 0))' \
  || fail "this host can't bind 127.0.0.2 (Linux puts 127.0.0.0/8 on loopback)"

API=http://127.0.0.1:26997
METRICS=http://127.0.0.1:27997/metrics
TLS1=https://127.0.0.1:28491/dns-query   # (1) plain TLS
PROXIED=28492                            # (2) proxy_protocol = true
XFF=https://127.0.0.1:28493/dns-query    # (3) trusted_proxies + x_forwarded_for
field() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }

# A DNS message builder and reader, and a client that sends a PROXY v2 header before TLS.
cat > "$E/doh.py" <<'EOF'
import base64, socket, ssl, struct, sys

def query(name, qtype=1):
    q = struct.pack("!HHHHHH", 0x5151, 0x0100, 1, 0, 0, 0)
    for label in name.rstrip(".").split("."):
        q += bytes([len(label)]) + label.encode()
    return q + b"\0" + struct.pack("!HH", qtype, 1)

def skip_name(m, i):
    while True:
        n = m[i]
        if n == 0:
            return i + 1
        if n & 0xC0 == 0xC0:
            return i + 2
        i += 1 + n

def answer(m):
    """The response code and the A records of a DNS answer."""
    rcode = {0: "NOERROR", 2: "SERVFAIL", 3: "NXDOMAIN", 5: "REFUSED"}.get(m[3] & 0x0F, str(m[3] & 0x0F))
    qd, an = struct.unpack("!HH", m[4:8])
    i = 12
    for _ in range(qd):
        i = skip_name(m, i) + 4
    out = []
    for _ in range(an):
        i = skip_name(m, i)
        t, _c, _ttl, ln = struct.unpack("!HHIH", m[i:i + 10])
        i += 10
        if t == 1 and ln == 4:
            out.append(socket.inet_ntoa(m[i:i + 4]))
        i += ln
    return " ".join([rcode] + out)

def proxied(port, src, name):
    """PROXY v2 (TCP4, src:0 -> 0.0.0.0:0, as Caddy sends it), then TLS and an HTTP/1.1 POST."""
    sig = b"\r\n\r\n\x00\r\nQUIT\n"
    hdr = sig + bytes([0x21, 0x11]) + struct.pack("!H", 12) + socket.inet_aton(src) + bytes(4) + struct.pack("!HH", 0, 0)
    sock = socket.create_connection(("127.0.0.1", port), timeout=10)
    sock.sendall(hdr)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    ctx.set_alpn_protocols(["http/1.1"])
    tls = ctx.wrap_socket(sock, server_hostname="doh.test")
    body = query(name)
    # The X-Forwarded-For line must be ignored: this listener takes the client from the PROXY header.
    tls.sendall(b"POST /dns-query HTTP/1.1\r\nHost: doh.test\r\nContent-Type: application/dns-message\r\n"
                + b"X-Forwarded-For: 192.0.2.66\r\n"
                + b"Content-Length: " + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
    data = b""
    while True:
        head, sep, rest = data.partition(b"\r\n\r\n")
        if sep:
            lines = head.decode("latin-1").split("\r\n")
            length = next((int(v) for k, _, v in (l.partition(":") for l in lines[1:]) if k.strip().lower() == "content-length"), None)
            if length is not None and len(rest) >= length:
                status = lines[0].split(" ")[1]
                return status + " " + (answer(rest[:length]) if status == "200" else "")
        try:
            chunk = tls.recv(65536)
        except (ssl.SSLError, OSError):
            chunk = b""
        if not chunk:
            return "closed before an answer"
        data += chunk

cmd = sys.argv[1]
if cmd == "wire":
    sys.stdout.buffer.write(query(sys.argv[2]))
elif cmd == "b64":
    print(base64.urlsafe_b64encode(query(sys.argv[2])).decode().rstrip("="))
elif cmd == "answer":
    print(answer(open(sys.argv[2], "rb").read()))
elif cmd == "proxied":
    print(proxied(int(sys.argv[2]), sys.argv[3], sys.argv[4]))
EOF
b64() { python3 "$E/doh.py" b64 "$1"; }
answer() { python3 "$E/doh.py" answer "$1"; }

openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=doh.test \
  -addext "subjectAltName=DNS:doh.test,IP:127.0.0.1" -keyout "$E/key.pem" -out "$E/cert.pem" 2>/dev/null
NAMES="dig dig-post post2 get2 post1 get1 id noid proxied xff unlisted h2-refused h2-next h1-refused h1-next"
{
  cat <<EOF
[node]
data_dir = "$E/data"
[[listen]]
proto = "udp"
addr = "127.0.0.1:25997"
[[listen]]
proto = "doh"
addr = "127.0.0.1:28491"
tls = { cert = "$E/cert.pem", key = "$E/key.pem" }
[[listen]]
proto = "doh"
addr = "127.0.0.1:$PROXIED"
tls = { cert = "$E/cert.pem", key = "$E/key.pem" }
proxy_protocol = true
[[listen]]
proto = "doh"
addr = "127.0.0.1:28493"
tls = { cert = "$E/cert.pem", key = "$E/key.pem" }
trusted_proxies = ["127.0.0.2/32"]
x_forwarded_for = true
max_connections_per_address = 0
# The forwarded clients below are documentation addresses (RFC 5737).
[access]
allowed_networks = ["127.0.0.0/8", "192.0.2.0/24"]
[api]
listen = "127.0.0.1:26997"
[telemetry.metrics]
listen = "127.0.0.1:27997"
[telemetry.qlog]
flush_interval_secs = 1
# Nothing listens here: only the local names below are answered.
[[upstream]]
name = "nowhere"
url = "udp://127.0.0.1:9"
[[upstream_group]]
name = "default"
members = ["nowhere"]
[[group]]
name = "kids"
[[client]]
name = "kids-tablet"
match = ["id:kids-tablet"]
groups = ["kids"]
EOF
  for n in $NAMES; do printf '[[record]]\nname = "%s.doh.test"\ntype = "A"\nvalue = "10.0.0.8"\n' "$n"; done
} > "$E/wayline.toml"
"$B" config check "$E/wayline.toml" > "$E/check.txt" 2>&1 || { cat "$E/check.txt"; fail "config check"; }
"$B" run -c "$E/wayline.toml" > "$E/node.log" 2>&1 & P=$!
for _ in $(seq 100); do curl -s -m 10 -o /dev/null "$API/api/v1/auth/status" && break; sleep 0.1; done
for _ in $(seq 100); do curl -sk -m 10 -o /dev/null "$TLS1" && break; sleep 0.1; done

ST=$(cat "$E/data/setup-token")
curl -sf -m 10 -c "$E/jar" -H 'content-type: application/json' \
  -d "{\"setupToken\":\"$ST\",\"username\":\"admin\",\"password\":\"doh-e2e-pass-1\"}" \
  "$API/api/v1/auth/setup" > /dev/null
rows() { curl -sf -m 10 -b "$E/jar" "$API/api/v1/queries?name=$1.doh.test&match=exact"; }
# The query log's rows for one name, as `client group proto` per row, once there are any.
logged() {
  local out=""
  for _ in $(seq 40); do
    out=$(rows "$1" | field '"\n".join(" ".join([r["client"], str(r.get("group")), r["proto"]]) for r in d["items"])')
    [ -n "$out" ] && break
    sleep 0.25
  done
  echo "$out"
}
# How many rows a name has, read once: for a name that must not be logged, asked after a later
# query's row is in the log (the log is written in order).
count() { rows "$1" | field 'len(d["items"])'; }
metric() { curl -s -m 10 "$METRICS" | sed -n "s/^$1 \([0-9]*\)\$/\1/p"; }
want() { [ "$2" = "$3" ] || fail "$1: expected '$3', got '$2'"; }

echo "== dig +https (HTTP/2), GET and POST"
want "dig +https-get" "$(dig +https-get +short +time=5 +tries=1 -p 28491 @127.0.0.1 dig.doh.test A)" 10.0.0.8
want "dig +https (POST)" "$(dig +https +short +time=5 +tries=1 -p 28491 @127.0.0.1 dig-post.doh.test A)" 10.0.0.8
echo ok

echo "== curl over HTTP/2 and HTTP/1.1, POST and GET"
for v in 2 1.1; do
  n=${v%%.*}
  python3 "$E/doh.py" wire "post$n.doh.test" > "$E/q.bin"
  got=$(curl -sk -m 10 "--http$v" -o "$E/a.bin" -w '%{http_code} %{http_version}' \
    -H 'content-type: application/dns-message' --data-binary "@$E/q.bin" "$TLS1")
  want "POST over HTTP/$v" "$got" "200 $v"
  want "POST over HTTP/$v: the answer" "$(answer "$E/a.bin")" "NOERROR 10.0.0.8"
  # A listener without x_forwarded_for ignores the header: the client is the socket's peer.
  got=$(curl -sk -m 10 "--http$v" -H 'X-Forwarded-For: 192.0.2.66' -o "$E/a.bin" \
    -w '%{http_code} %{http_version}' "$TLS1?dns=$(b64 "get$n.doh.test")")
  want "GET over HTTP/$v" "$got" "200 $v"
  want "GET over HTTP/$v: the answer" "$(answer "$E/a.bin")" "NOERROR 10.0.0.8"
done
want "the query log's row for a DoH GET with a client's own X-Forwarded-For" "$(logged get2)" "127.0.0.1 default doh"
echo ok

echo "== a client ID in the path (FLT-006)"
want "GET /dns-query/kids-tablet" "$(curl -sk -m 10 -o /dev/null -w '%{http_code}' "$TLS1/kids-tablet?dns=$(b64 id.doh.test)")" 200
want "GET /dns-query" "$(curl -sk -m 10 -o /dev/null -w '%{http_code}' "$TLS1?dns=$(b64 noid.doh.test)")" 200
want "the ID's row is in the group of the client the ID matched" "$(logged id)" "127.0.0.1 kids doh"
want "a row without an ID" "$(logged noid)" "127.0.0.1 default doh"
echo ok

echo "== PROXY protocol v2 before TLS (DNS-020)"
want "a proxied query" "$(python3 "$E/doh.py" proxied "$PROXIED" 192.0.2.9 proxied.doh.test)" "200 NOERROR 10.0.0.8"
want "the query log's client for a proxied query (its X-Forwarded-For ignored)" "$(logged proxied)" "192.0.2.9 default doh"
echo ok

echo "== X-Forwarded-For from a listed proxy (ADR-194)"
# The client wrote 198.51.100.1, the first proxy appended 192.0.2.7, and the listed hop 127.0.0.2
# appended itself: the walk skips it.
got=$(curl -sk -m 10 --http2 --interface 127.0.0.2 -H 'X-Forwarded-For: 198.51.100.1, 192.0.2.7, 127.0.0.2' \
  -o "$E/a.bin" -w '%{http_code}' "$XFF?dns=$(b64 xff.doh.test)")
want "a forwarded query from 127.0.0.2" "$got" 200
want "the forwarded query's answer" "$(answer "$E/a.bin")" "NOERROR 10.0.0.8"
want "the query log's client: the rightmost entry that isn't a listed proxy" "$(logged xff)" "192.0.2.7 default doh"
echo ok

echo "== an unlisted peer is closed at accept"
before=$(metric 'wayline_doh_forwarded_refused_total{reason="unlisted_peer"}')
if got=$(curl -sk -m 10 --http2 -H 'X-Forwarded-For: 192.0.2.7' -o /dev/null -w '%{http_code}' "$XFF?dns=$(b64 unlisted.doh.test)"); then
  fail "a peer trusted_proxies doesn't list was answered (HTTP $got)"
fi
after=$(metric 'wayline_doh_forwarded_refused_total{reason="unlisted_peer"}')
[ "${after:-0}" -ge 1 ] && [ "${after:-0}" -gt "${before:-0}" ] \
  || fail "the unlisted peer wasn't counted (unlisted_peer: ${before:-none} -> ${after:-none})"
grep "doh: closed a connection" "$E/node.log" | grep -q "trusted_proxies doesn't list" \
  || fail "no log line for the unlisted peer"
echo "ok (unlisted_peer = $after)"

echo "== a refused request: HTTP/2 keeps the connection, HTTP/1.1 closes it"
refused0=$(metric 'wayline_doh_forwarded_refused_total{reason="no_client_address"}')
for v in 2 1.1; do
  n=${v%%.*}
  # Two requests in one curl run share its connection pool: the first has no X-Forwarded-For
  # (refused), the second has one. num_connects is 0 when the second reused the connection.
  got=$(curl -sk -m 10 "--http$v" --interface 127.0.0.2 -D "$E/h$n.txt" -o /dev/null \
      -w '%{http_code} %{num_connects}\n' "$XFF?dns=$(b64 "h$n-refused.doh.test")" \
    --next -sk -m 10 "--http$v" --interface 127.0.0.2 -H 'X-Forwarded-For: 192.0.2.8' -o /dev/null \
      -w '%{http_code} %{num_connects}\n' "$XFF?dns=$(b64 "h$n-next.doh.test")" | tr '\n' ' ')
  if [ "$v" = 2 ]; then
    want "HTTP/2: refused, then the next request on the same connection" "$got" "403 1 200 0 "
  else
    want "HTTP/1.1: refused and closed, then the next request on a new connection" "$got" "403 1 200 1 "
    grep -qi '^connection: close' "$E/h1.txt" || fail "HTTP/1.1: the refusal has no Connection: close: $(cat "$E/h1.txt")"
  fi
  want "HTTP/$v: the next request's client" "$(logged "h$n-next")" "192.0.2.8 default doh"
  want "HTTP/$v: rows of the refused request" "$(count "h$n-refused")" 0
done
want "rows of the unlisted peer's query" "$(count unlisted)" 0
refused1=$(metric 'wayline_doh_forwarded_refused_total{reason="no_client_address"}')
[ "${refused1:-0}" -ge $(( ${refused0:-0} + 2 )) ] \
  || fail "the refusals weren't counted (no_client_address: ${refused0:-none} -> ${refused1:-none})"
echo "ok (no_client_address = $refused1)"
echo PASS
