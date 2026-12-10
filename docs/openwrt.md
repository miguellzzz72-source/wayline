# Wayline on OpenWrt

A manual setup guide for running Wayline directly on an OpenWrt router as a static musl binary managed by `procd`, with `dnsmasq` kept for DHCP.

Back to [running.md](running.md).

> **Status:** community-supported, manual setup only. This guide is based on checks against the release binaries and configuration schema, together with a community report from a user running `wayline-aarch64-linux` on OpenWrt on a Raspberry Pi 3B+. It has not been tested on every OpenWrt release or router model (see [Status and feedback](#status-and-feedback) for what has and has not been run); reports and corrections are welcome in [issue #12](https://github.com/miguellzzz72-source/wayline/issues/12).

## Requirements and sizing

### Architectures

Every release publishes three static musl binaries (no extra shared libraries are needed on OpenWrt, which is musl-based):

| Router CPU | Release asset | Rust target |
|---|---|---|
| 64-bit x86 (x86_64) | `wayline-x86_64-linux` | `x86_64-unknown-linux-musl` |
| 64-bit ARM (ARM64 / aarch64) | `wayline-aarch64-linux` | `aarch64-unknown-linux-musl` |
| 32-bit ARMv7 with hardware FPU | `wayline-armv7-linux` | `armv7-unknown-linux-musleabihf` |

MIPS (`mips`, `mipsel`) and older ARM (ARMv6 or soft-float ARM) routers are not supported: Rust toolchain support for MIPS targets is weaker than for x86 and ARM, and the release pipeline builds only the three targets above.

Check your router's architecture with `uname -m` before downloading.

### Storage and flash wear

- **Binary size:** 29 to 35 MB on disk, depending on the architecture (v0.11.0: 28.8 MiB for `aarch64`, 29.6 MiB for `armv7`, 34.8 MiB for `x86_64`). The compressed multi-arch container image is much smaller (about 15 MiB), but the standalone binary written to router storage is not compressed. Plan for about 40 MB of free overlay for one copy, and about twice that for an upgrade, which puts a second copy beside the first (see [Updating](#updating)). A router with less free flash than that needs USB storage or overlay expansion: one family of access points checked for this guide had 35.6 MB free of a 56.6 MB overlay, which holds no copy with room to spare.
- **Data directory:** `[node] data_dir` defaults to `/var/lib/wayline`. On OpenWrt, `/var` is a symlink into `/tmp` (RAM) on every release checked (25.12.6, and the release the guide was first written against), so leaving the default loses everything on reboot—users, the setup token, devices named in the web UI, compiled filter snapshots, and the query log. Set `[node] data_dir` explicitly to persistent flash or a mounted USB drive.
- **Query log:** `[telemetry.qlog]` is enabled by default with `retention_days = 30` and `retention_bytes = "2GiB"`, and writes continuously. On internal flash, bound its size and age (for example `retention_bytes = "64MiB"` and `retention_days = 7`), turn it off (`enabled = false`), or place `[node] data_dir` on a USB drive. In a cluster, `[telemetry] mode = "ship"` can also send the query log to another node.

### Memory

Figures measured in this repository ([`docs/v1-gate.md`](v1-gate.md) and the project FAQ):

- **Idle (no blocklists):** about 14 MiB RSS in the project's own container measurement. A user measured more with the static binary on OpenWrt (0.9.0, `x86_64`, no blocklists, no upstream traffic): 30.6 MB RSS with `workers = 1`, 39 MB with `workers = 2`, and 60 to 65 MB with a configuration like this guide's example, without its `[[list]]` block (query log, metrics, two DoH upstreams). These are the memory of the Wayline process alone (RSS), measured on one machine, so they are not a RAM requirement for the router: OpenWrt itself needs room too. Until it has been measured on a router, plan for the larger figures, with headroom: the process alone took about 64 MB with a configuration like the example (no blocklists) and about 32 MB with one worker and a minimal configuration, and it takes more once you add lists (see below).
- **Workers:** `[node] workers` (UDP worker threads, per UDP listener) defaults to one per core, and the same user saw 189 MB RSS on a 24-core machine, so cap it (for example `workers = 1` or `2`) on a router with many cores or little RAM; leaving the default there is the easiest way to run out of memory.
- **Serving blocklists:** about 60 MiB RSS with 1,000,000 blocked names, 100,000 cache entries, and telemetry.
- **Compiling blocklists (peak):** compiling lists briefly needs more memory than serving them—about 110 MiB for three common lists (430,000 names), and leave 256 MiB or more of free RAM for a million names. If the router runs out of RAM mid-compile, the kernel can kill the process and DNS stops until it restarts.

On small boards you can lower `[cache] max_bytes` (default `"32MiB"`, for example `"16MiB"`), cap `[node] workers` (default `0`, one per core, for example `2`), and limit list compilation with `[filter] compile_threads` (default `0`, half the cores between 1 and 4) and `[filter] compile_memory` (default `"128MiB"`).

### Time zones

A `[[schedule]]` that sets an explicit IANA time zone (for example `tz = "Europe/Berlin"`) requires zoneinfo files under `/usr/share/zoneinfo` (or `TZDIR`). Without them, the entire configuration is refused at startup (on a reload, the previous configuration keeps serving), which leaves a router without DNS. Either install OpenWrt's zoneinfo data or omit `tz` so schedules use `TZ` or `/etc/localtime`, falling back to UTC. Run `wayline config check` before starting or reloading.

## Installing the binary

### Download and verify on a workstation

Release binaries are published on the [GitHub releases page](https://github.com/miguellzzz72-source/wayline/releases/latest) (or the `edge` prerelease for builds from `main`). Every release includes `SHA256SUMS` and `SHA256SUMS.minisig`, signed with the release public key in [`deploy/release/wayline-release.pub`](../deploy/release/wayline-release.pub) (`docs/releasing.md` describes the full verification flow).

Because an OpenWrt router typically lacks `minisign` and full desktop tools, download and verify the binary on a workstation before copying it over:

```sh
ARCH=aarch64   # x86_64, aarch64, or armv7
BASE="https://github.com/miguellzzz72-source/wayline/releases/latest/download"
PUBKEY="RWQSVukPYI4mZximvuqnLSiH56cyTwz6uEWQEFyWDhqvpBHC8DdyYK5T"

curl -fsSLO "$BASE/wayline-${ARCH}-linux"
curl -fsSLO "$BASE/SHA256SUMS"
curl -fsSLO "$BASE/SHA256SUMS.minisig"

# 1. Verify SHA256SUMS against the project's minisign public key
minisign -Vq -P "$PUBKEY" -m SHA256SUMS -x SHA256SUMS.minisig

# 2. Verify the binary matches the signed checksum
grep " wayline-${ARCH}-linux\$" SHA256SUMS | sha256sum -c -
```

### Copy to the router and choose storage

Copy the verified binary to persistent storage on the router—never `/tmp`, which lives in RAM and is wiped on reboot. On a router with enough flash, `/usr/bin/wayline` works; if flash is tight, place the binary on mounted USB storage (for example `/mnt/usb/wayline/wayline`) and update `PROG` in the `procd` script below.

```sh
# From your workstation (replace 192.168.1.1 with your router's LAN IP)
scp "wayline-${ARCH}-linux" root@192.168.1.1:/usr/bin/wayline
```

On the router, make it executable, verify it runs, and create the config and persistent data directories:

```sh
chmod 0755 /usr/bin/wayline
/usr/bin/wayline --version

mkdir -p /etc/wayline
mkdir -p /mnt/usb/wayline/data   # or a persistent flash path such as /etc/wayline/data
```

If you copy the binary onto a custom path or keep files outside `/etc`, add them to `/etc/sysupgrade.conf` if you want OpenWrt `sysupgrade` to preserve them across firmware upgrades.

## Configuration

Create `/etc/wayline/wayline.toml`. Every key below is verified against the schema in [`docs/configuration.md`](configuration.md); replace `192.168.1.1` and `192.168.1.0/24` with your router's LAN address and subnet:

```toml
config_version = 1

[node]
# Persistent storage: do not leave the default /var/lib/wayline (/var is in /tmp on OpenWrt).
data_dir = "/mnt/usb/wayline/data"

# Bind DNS to the LAN address and loopback only (setting [[listen]] replaces the 0.0.0.0 / [::] defaults).
# Add your router's IPv6 LAN address as well if clients query over IPv6.
[[listen]]
proto = "udp"
addr = "192.168.1.1:53"

[[listen]]
proto = "tcp"
addr = "192.168.1.1:53"

[[listen]]
proto = "udp"
addr = "127.0.0.1:53"

[[listen]]
proto = "tcp"
addr = "127.0.0.1:53"

[api]
# Default is 0.0.0.0:8053; bind to the LAN address only.
listen = "192.168.1.1:8053"

[telemetry.metrics]
# Default is 0.0.0.0:9153; bind to LAN only, or set enabled = false if you do not scrape Prometheus.
listen = "192.168.1.1:9153"

[telemetry.qlog]
# Default is 30 days / 2 GiB; bound it on flash or set enabled = false.
retention_days = 7
retention_bytes = "64MiB"

[access]
allowed_networks = ["192.168.1.0/24", "127.0.0.0/8", "::1/128"]

# Upstreams addressed by IP (with tls_server_name) so Wayline never needs DNS to bootstrap them.
[[upstream]]
name = "cloudflare"
url = "tls://1.1.1.1:853"
tls_server_name = "cloudflare-dns.com"

[[upstream]]
name = "quad9"
url = "tls://9.9.9.9:853"
tls_server_name = "dns.quad9.net"

[[upstream_group]]
name = "default"
members = ["cloudflare", "quad9"]
strategy = "fastest"

[[list]]
name = "hagezi-pro"
url = "https://raw.githubusercontent.com/hagezi/dns-blocklists/main/adblock/pro.txt"
```

Validate the file before starting the service (`wayline config check` takes file paths directly):

```sh
/usr/bin/wayline config check /etc/wayline/wayline.toml
```

Note on upstream bootstrap: if you configure a hostname upstream (for example an `https://` DoH URL), also set `bootstrap = [...]` on that `[[upstream]]` entry or use IP-based URLs with `tls_server_name` as above, so Wayline does not depend on `/etc/resolv.conf` (which points at loopback on the router). Wayline verifies upstream TLS certificates against its compiled-in Mozilla root bundle (`webpki-roots`), so it does not require a system CA package on the router.

## Running under procd

OpenWrt uses `procd` rather than `systemd` (`deploy/systemd/install.sh` requires `systemd` and will not run on OpenWrt). Create `/etc/init.d/wayline`:

```sh
#!/bin/sh /etc/rc.common

USE_PROCD=1
START=95
STOP=10

PROG=/usr/bin/wayline
CONF=/etc/wayline/wayline.toml

start_service() {
	[ -x "$PROG" ] || return 1
	[ -f "$CONF" ] || return 1

	procd_open_instance
	procd_set_param command "$PROG" run -c "$CONF"
	procd_set_param respawn
	procd_set_param file "$CONF"
	procd_set_param stdout 1
	procd_set_param stderr 1
	procd_close_instance
}

reload_service() {
	procd_send_signal wayline
}
```

Enable and start the service (after freeing port 53 in the next section):

```sh
chmod 0755 /etc/init.d/wayline
/etc/init.d/wayline enable
/etc/init.d/wayline start
```

Notes on the `procd` unit:

- **Multiple config files:** `wayline run` accepts more than one `-c` flag (later files override earlier ones). To keep static `[[client]]` definitions in a second file such as `/etc/wayline/clients.toml`, pass `-c /etc/wayline/clients.toml` after `-c "$CONF"` and add that path to `procd_set_param file`.
- **Reloading vs. restarting:** copying a changed file onto the router does not reload anything by itself, even with `procd_set_param file`: run `/etc/init.d/wayline reload` after each change (checked on OpenWrt 25.12.6: the process keeps its PID, logs `reloading configuration` and `configuration reloaded`, and a record added to the file answers afterwards). `/etc/init.d/wayline reload` sends `SIGHUP` to hot-reload upstreams, routes, lists, groups, local records, `[access]`, `[ratelimit]`, and compatible listener changes without dropping queries ([Reload without restarting](running.md#reload-without-restarting)). Changes to `[node]`, `[cache]`, `[telemetry]`, or moving TCP listeners between wildcard and specific addresses require `/etc/init.d/wayline restart`.
- **Graceful stop and respawn:** `SIGTERM` drains in-flight queries cleanly ([Stop](running.md#stop)). `procd_set_param respawn` restarts the service if the process or the built-in watchdog exits.
- **USB storage at boot:** `START=95` starts late in boot, after networking and mounts. Because Wayline creates `[node] data_dir` if it does not exist, make sure any USB mount is ready before `wayline` starts (for example by checking the mountpoint in `start_service()` before `procd_open_instance`).
- **Logs:** Wayline writes logs to stderr (`procd_set_param stderr 1` forwards them to OpenWrt's system log, viewable with `logread -e wayline`). Add `procd_set_param env WAYLINE_LOG=warn` to reduce log volume.
- **First admin account:** after starting, print the one-time setup token and open `http://192.168.1.1:8053/` from the LAN:
  ```sh
  /usr/bin/wayline auth setup-token -c /etc/wayline/wayline.toml
  ```

## Coexisting with dnsmasq

Wayline does not include a DHCP server, so `dnsmasq` stays on OpenWrt to hand out leases. There are two ways to run them together.

### Recommended: Wayline on port 53, dnsmasq for DHCP only

Turn off `dnsmasq`'s DNS port so Wayline can bind port 53 on the LAN address, while `dnsmasq` keeps serving DHCP and hands out the router's LAN address as the DNS server.

According to OpenWrt's `dhcp` configuration documentation, setting `port` to `0` disables `dnsmasq`'s DNS listener without affecting DHCP, and DHCP option `6` advertises the DNS server address to LAN clients:

```sh
uci set dhcp.@dnsmasq[0].port='0'
uci add_list dhcp.lan.dhcp_option='6,192.168.1.1'
uci commit dhcp
/etc/init.d/dnsmasq restart
```

Then start Wayline (`/etc/init.d/wayline start`) and verify that it answers on the LAN IP:

```sh
nslookup example.com 192.168.1.1
```

**Why this layout is recommended:**

- **Real client addresses and MACs:** LAN devices query Wayline directly, so per-device statistics, groups, per-client rate limits, and neighbor-table MAC matching work without address masking ([Seeing real client IPs](running.md#seeing-real-client-ips)).
- **The router's own lookups:** OpenWrt's `/etc/resolv.conf` normally points at `127.0.0.1`. Including `127.0.0.1:53` (UDP and TCP) in Wayline's `[[listen]]` list lets processes on the router itself resolve names through Wayline. Keep in mind that if Wayline is stopped, the router loses DNS unless you point `/etc/resolv.conf` elsewhere temporarily.

### Keeping `.lan` and DHCP host names

With `dnsmasq`'s DNS listener turned off (`port='0'`), `dnsmasq` no longer answers `.lan` (or your configured local domain) names from its DHCP leases. Two ways to keep local name resolution:

1. **Manage static local names in Wayline** using `[[record]]` entries ([Local records](running.md#local-records)) or the web UI, or import a hosts file with `[local] hosts_files`.
2. **Keep `dnsmasq` answering DNS on an alternate loopback port** (for example `port='5353'` instead of `'0'`) and forward only your local domain and LAN reverse zone from Wayline to `dnsmasq` using a `[[route]]` ([Routing (conditional forwarding)](running.md#routing-conditional-forwarding) and [Special names](running.md#special-names)):
   ```toml
   [[upstream]]
   name = "local-dnsmasq"
   url = "udp://127.0.0.1:5353"

   [[upstream_group]]
   name = "lan"
   members = ["local-dnsmasq"]

   [[route]]
   match_suffix = ["lan", "168.192.in-addr.arpa"]
   upstream_group = "lan"
   dnssec_nta = true
   ```
   (If you use `dnsmasq` on an alternate port, configure `dnsmasq` with `noresolv='1'` so it does not loop back to Wayline for external names.)

### Alternative: dnsmasq forwards to Wayline

If you prefer to keep `dnsmasq` on port 53 so `.lan` names and DHCP host-name resolution stay untouched, run Wayline on another loopback port (for example `127.0.0.1:5353`, UDP and TCP) and configure `dnsmasq` to disable `/etc/resolv.conf` (`noresolv='1'`) and forward to `127.0.0.1#5353`.

Trade-offs of forwarding through `dnsmasq`:

- **Client IPs are masked:** every forwarded query arrives at Wayline from `127.0.0.1`, triggering the "Client IPs appear masked" warning ([Seeing real client IPs](running.md#seeing-real-client-ips)) and bypassing per-client rate limiting (`127.0.0.0/8` and `::1/128` are in `[ratelimit] exempt` by default).
- **Workaround for per-device MAC rules:** enable `dnsmasq`'s EDNS MAC option (`add-mac`) and add `trust_edns_mac_from = ["127.0.0.1/32"]` under `[clients]` so Wayline can still match `[[client]]` entries keyed by MAC address. Repeat queries cached in `dnsmasq` will also not appear in Wayline unless `dnsmasq`'s cache is disabled (`cachesize='0'`).

## Closing the WAN side

An open resolver on the WAN interface is the one mistake to avoid on a router.

By default, Wayline listens on every address across all three services:

- **DNS (`[[listen]]`):** UDP and TCP port 53 on `0.0.0.0` and `[::]`
- **Web UI and REST API (`[api] listen`):** `0.0.0.0:8053`
- **Prometheus metrics (`[telemetry.metrics] listen`):** `0.0.0.0:9153`

(If the node later joins a cluster, `[cluster] listen` also defaults to `0.0.0.0:8443`.)

On a router, `0.0.0.0` and `[::]` include the WAN interface. Even though `[access] allowed_networks` defaults to private ranges, CGNAT/Tailscale, link-local, and loopback and refuses public clients, do not rely on `[access]` alone—bind explicitly to LAN addresses **and** keep the firewall closed on WAN:

1. **Bind all listeners to the LAN (and loopback) addresses** in `/etc/wayline/wayline.toml`:
   - `[[listen]]` on `192.168.1.1:53` (and `127.0.0.1:53`, plus your IPv6 LAN address if used)
   - `[api] listen = "192.168.1.1:8053"`
   - `[telemetry.metrics] listen = "192.168.1.1:9153"` (or `[telemetry.metrics] enabled = false`)
   - `[access] allowed_networks = ["192.168.1.0/24", "127.0.0.0/8", "::1/128"]` (adjust for your LAN subnets)
2. **Block the ports on the OpenWrt `wan` zone.** OpenWrt's default `wan` firewall zone rejects unsolicited input; adding an explicit drop rule in `/etc/config/firewall` ensures ports 53, 8053, and 9153 stay closed from WAN even if the zone default changes:
   ```
   config rule
   	option name 'Drop-Wayline-WAN'
   	option src 'wan'
   	option proto 'tcp udp'
   	option dest_port '53 8053 9153'
   	option target 'DROP'
   ```
   Apply the firewall change (`/etc/init.d/firewall reload`) and verify with `ss -tulnp` (or `netstat -tulnp`) on the router that Wayline is bound only to LAN and loopback addresses, and never to `0.0.0.0`, `[::]`, or the WAN address.

This rule covers the `wan` zone only. A zone whose input policy is `ACCEPT`, or that has its own rule for port 53 (a WireGuard zone, for example), still reaches the listeners: that is what you want if tunnel clients should use the resolver, but do not assume the `wan` rule closed it. The reverse also happens: on some setups `wg0` (a WireGuard client to a VPS), a Wi-Fi uplink and USB tethering are all members of the `wan` zone, and then this rule also blocks those ports for tunnel clients. Check which networks the `wan` zone contains (`uci show firewall | grep -A8 "name='wan'"`; `-A8` assumes the stock layout, so read the zone's section in `/etc/config/firewall` if the output looks cut off), and check each zone's `input` policy and port 53 rules there. If tunnel clients need the resolver, keep only the real uplinks in `wan` and give the tunnel its own zone with its own rule for these ports, then test from a tunnel client. Do not loosen the `wan` zone's input policy to get there, and expect the move to change that network's forwarding and masquerading too: run `fw4 check` before reloading.

This remedy was tried on a real OpenWrt 25.12.6 `aarch64` router (a `wg0` client tunnel, with the Drop rule above in place). It was probed from the far end of the tunnel on port 53 only; IPv6 and a real Wayline client behind the tunnel were not tested. The change was a new zone for the tunnel, `wg0` removed from `wan`'s `network` list, and a forwarding from `lan` to it:

```text
config zone
	option name 'vpn'
	option network 'wg0'
	option input 'REJECT'
	option output 'ACCEPT'
	option forward 'REJECT'
	option masq '1'
	option mtu_fix '1'

config forwarding
	option src 'lan'
	option dest 'vpn'
```

- With the Drop rule and `wg0` still in `wan`, port 53 from the tunnel timed out (dropped). With the `vpn` zone it was refused instead, and the Drop rule no longer matched `wg0`. LAN internet and the tunnel handshake were unaffected.
- To let tunnel clients use the resolver, add a rule with `src 'vpn'`, `proto 'tcp udp'`, `dest_port '53'` and `target 'ACCEPT'`. If `dnsmasq` still answers DNS on that router, it listens on every interface and becomes reachable from the tunnel as soon as that rule exists.
- Every rule with `src 'wan'` (`Allow-Ping`, `Allow-ICMPv6-Input`, `Allow-IGMP`, `Allow-DHCP-Renew`) stops applying to the tunnel once `wg0` leaves `wan`. A ping from the far end of the tunnel to the router's tunnel address was lost entirely, because nothing accepts ICMP for `vpn`; copy those rules with `src 'vpn'` for whatever you still need (adding them was not tested).
- `masq` on the new zone is only needed if LAN traffic is routed out through the tunnel (for example through the peer's `AllowedIPs`); leave it off for a tunnel that only carries traffic to the router itself.

If Wayline replaces another resolver that listened on a different port, look for `redirect` sections in `/etc/config/firewall` that send port 53 to that port (one per LAN, tunnel or single client is common) and remove them, or they point at a port nothing listens on.

## Device names

What Wayline can use for device names on an OpenWrt router today:

- **Names you give devices:** in the web UI (**Clients → Name this device…**, stored in `<data_dir>/state.db`; [Naming devices in the UI](running.md#naming-devices-in-the-ui)) or in config files via `[[client]]` entries matching by IP, CIDR, MAC address (`aa:bb:cc:dd:ee:ff`), or encrypted-DNS client ID (`id:<name>`).
- **Kernel neighbor table (ARP/NDP):** `[clients] neighbor_table` is on by default (refreshed every 60 seconds). Because Wayline runs on the router itself, it sees MAC addresses for LAN devices directly; a device named by its MAC in `[[client]]` or the UI keeps its name, groups, and rules if its LAN IP changes.
- **mDNS (`[clients] mdns = true`):** listens passively on UDP port 5353 for `<name>.local` announcements from phones, speakers, printers, and NAS devices on the LAN ([Names devices announce (mDNS)](running.md#names-devices-announce-mdns); requires a restart when changed). mDNS names label devices in the UI and query log only—they are not served as DNS answers, and host names never identify a device for policy rules.
- **Built-in `[[router]]` integrations:** today Wayline supports `unifi`, `opnsense`, `mikrotik`, and `fritzbox` ([Supported routers](running.md#supported-routers)). There is no OpenWrt router integration.
- **`dnsmasq`'s lease file on this router (`[[dnsmasq_leases]]`):** the node reads the file itself, with no token and no script, and names devices from it ([Names from dnsmasq's lease file](#names-from-dnsmasqs-lease-file)).

What is **not** available:

- Wayline does not do reverse-DNS (PTR) lookups to name devices or accept RFC 2136 dynamic DNS updates. When `dnsmasq` runs on **another host**, that host can push its leases instead ([Pushing leases from another host](#pushing-leases-from-another-host)).

## Names from dnsmasq's lease file

When `dnsmasq` runs on the same router as Wayline, as in the rest of this guide (it keeps DHCP, with `port='0'` so it does not answer DNS), the node can read its lease file itself: no token, no script, no network call. Add this to the node's own configuration file, `/etc/wayline/wayline.toml`, and reload (`/etc/init.d/wayline reload`):

```toml
[[dnsmasq_leases]]
path = "/tmp/dhcp.leases"   # the file dnsmasq writes (its `dhcp-leasefile`; /tmp/dhcp.leases on OpenWrt)
# name = "dnsmasq"          # this source's name in the logs and metrics (default "dnsmasq")
# identify = false          # true: its MAC addresses may identify devices too (see below)
```

- **What it does.** The node looks at the file every 5 seconds and reads it when it changed (and at least once a minute, and at every look after one that failed). Each IPv4 lease gives a device its host name for its address, until the lease ends. IPv6 lines, a lease that has ended, and every line it cannot use are skipped and counted in the log; a host name `dnsmasq` would not have written (anything but letters, digits, `.`, `_` and `-`) costs that device its name, not the file. Nothing is written to the file, nothing is signalled to `dnsmasq`, and DNS answers never wait for it.
- **A changed file is taken after a short check.** `dnsmasq` rewrites the whole file in place (it empties it, then writes every lease), so a change that adds a device or only renews leases is taken at once, and a change that removes or alters a device waits until the next look says the same (a few seconds; a file that keeps changing is taken at the sixth look). An empty file never clears the names held, and neither does a file that is cut off or is not a lease file: the last set stays, and the node logs why (the first line, then at most one an hour, with no host name or MAC in it).
- **A host name always names a device. A MAC address identifies one only when you ask, and only for a file you can trust.** With `identify = true` (and `[clients] router_macs` on, the default) the MAC addresses in the file recognize a device named by its MAC (a `[[client]]` with `match = ["aa:bb:cc:dd:ee:ff"]`), as a router's do. The file counts for that only while it is a regular file owned by root, or by the user the node runs as, and neither the group nor others can write it (`dnsmasq`'s own file normally is). Otherwise it names devices and identifies none: `wayline_dhcp_file_leases{identifies="false"}` shows it, and so does the log. **On this router you rarely need it:** the kernel neighbor table already gives the MAC of every device on the LAN. It matters where the neighbor table sees nothing, such as a container in a bridge network or another VLAN behind the router.
- **`/tmp` is the right place for the file.** Read the live file; do not copy it to flash (a copy only adds flash writes and a stale file). After a reboot the file is empty or missing until clients renew, and names come back as they do; the node starts fine with the file missing and logs it. If names must survive a reboot, point `dnsmasq`'s own `leasefile` option at persistent or USB storage (`uci set dhcp.@dnsmasq[0].leasefile='/mnt/usb/dhcp.leases'`, then `uci commit dhcp`) and set `path` to it, knowing `dnsmasq` rewrites the whole file on every lease change, which wears flash. Wayline keeps nothing on disk for this: the names are held in memory and read again after a restart.
- **The init script from this guide runs the node as root**, so it can read the file wherever it is, and root owns the file, which passes the check above.
- **A missing or unreadable file keeps the last names.** They stop identifying devices 15 minutes after the last good read, and are forgotten after an hour; a lease with an end stops naming its address when it ends.
- **Keep the router's clock right.** A lease's end is an absolute time on the router's clock. A router that has not set its clock yet writes leases that look ended: the node leaves them out, and a file in which every lease looks ended is treated as unreadable, not as empty. A `dnsmasq` built without a real-time clock (compiled with `HAVE_BROKEN_RTC`) writes lease lengths instead of ends, so every finite lease looks ended (a length is a small number, far below a Unix time of today; only a `0` means no end), and **neither this reader nor the [push script](#pushing-leases-from-another-host) works with such a build**: the script sends the same numbers as lease ends, so its finite leases look ended too. The node logs `all_ended`, keeps the last names (none, if it never had a set), and `wayline_dhcp_file_up` stays at 0. Use a build with a real-time clock, or name the devices another way.
- **Do not read and push the same file** from one host: both would name the same devices twice.
- It is **node-local**: it is not part of the shared configuration, not in the web UI or the API, and a cluster does not share it; each node reads its own file. Names reach the other members through the device-name exchange within about a minute, and a full member also takes the MAC addresses of a file that identifies, for up to 15 minutes after the node last read it. Remove the section before going back to an earlier version: an older build does not know the key and will not start with it in its own file.
- `wayline_dhcp_file_up`, `wayline_dhcp_file_leases{identifies}` and `wayline_dhcp_file_age_seconds` say whether the file is being read, how many leases it holds, and how old the last good read is ([monitoring](running/monitoring.md)).
- This has not been run against a real `dnsmasq` on a router yet: the format is the one `dnsmasq`'s source writes, and the reader is tested against files written that way.

## Pushing leases from another host

This section is for a DHCP server that runs on **another host** than Wayline: a `dnsmasq` on an access point, a second router, or a plain Linux box. If `dnsmasq` runs on the same router as Wayline, as in the rest of this guide, [reading its lease file](#names-from-dnsmasqs-lease-file) is simpler: it needs no token and no script.

`POST /api/v1/dhcp/leases` takes the full lease list of one DHCP server and names those devices in the query log and the clients list. What it does:

- **Each push replaces what the same `source` pushed before**, so ended leases drop out; an empty list clears the source. A lease that carries an end (`expiresUnixSeconds`) stops naming its address when it ends. A source not pushed again within 15 minutes stops identifying devices (it still names them), and within an hour it is forgotten. **A restart forgets every pushed set** until the next push, so push on every lease event and at least every 5 to 10 minutes.
- **A `[[router]]` that answers wins an address from a pushed lease**, whatever the router is called. A router that has been silent for 15 minutes gives way to a set that was pushed since.
- **Bounds:** at most 8 sources at once, at most 2,048 leases across all of them (and in one push), a body of at most 1 MiB. A push over a bound is a 400 that names it and changes nothing. Leases that have ended, and rows no device can have (a loopback, unspecified, multicast or broadcast address; a MAC that is all zero or multicast), are left out and counted in the answer (`skippedExpired`, `skippedUnusable`).
- **A host name always names a device. A MAC address identifies one only for a source you list.** Pushed MACs can recognize a device named by its MAC (a `[[client]]` with `match = ["aa:bb:cc:dd:ee:ff"]`), the way a router's do, but only when the `source` is listed in `[clients] dhcp_push_sources` (and `router_macs` is on, the default):

  ```toml
  [clients]
  dhcp_push_sources = ["dnsmasq-main"]
  ```

  A push from a source that is not listed is accepted and names devices; the answer says `"identifies": false` (it says so while `router_macs` is off, too), and nothing of its MACs is used. A cluster shares the list: set it only once every node runs a version that knows the key (an older node refuses it).

  **The list names sources; it does not tell which host is which.** Any token that may push (a `dhcp:push` token or an operator's) can push under any source name, so it can bind MAC addresses for a listed source, replace or clear that source's set, and take up the 8 source slots. Make one token for each DHCP host and trust it as much as you trust that host. A listed source can also bind **any IPv4 address** to a MAC, the node's own and the gateway's included, as a `[[router]]` can; where the node's own network has a kernel neighbor-table entry for an address, that entry still comes first. Binding a token to one source name is not offered yet.
- **In a cluster**, the set is held on the node that gets the push. The other members learn its names through the device-name exchange within about a minute, and a full member (not a resolver pod) also takes the MAC addresses of a listed source, for up to 15 minutes after the node that holds the set last answers. A node that never got the push does not hold the set: push to **one full member**, such as the primary's address (or an address that follows it), not to a load balancer that spreads pushes over several nodes: each node would hold the set of the last push it got, and an ended lease could stay named on another node for up to an hour.

### The token

Do not put an operator's token on the DHCP host. Make an **agent token** with the `dhcp:push` scope, one for each DHCP host: it can push leases and do nothing else (**Settings → API tokens → for an AI agent**, scope "Push DHCP leases from a DHCP server on another host (nothing else)"; or `POST /api/v1/tokens` from a signed-in session):

```json
{"name": "dnsmasq-main", "kind": "agent", "scopes": ["dhcp:push"], "ratePerMinute": 30}
```

The owner needs the operator role. A push with this token must carry a reason (`X-Wayline-Reason`, the script below sends one); the audit log names the token (`agent:dnsmasq-main`) and the reason, and records a push only when it changed the set. As for every agent token, `[agents] enabled = false` switches it off. An operator's own token or session can push too. A token is not tied to a source name (see above): treat it as exactly as trusted as the host it sits on.

### The script

On the host that runs `dnsmasq`. `/usr/bin/wayline-dhcp-push` (mode `700`), with the token alone in `/etc/wayline-dhcp-push.token` (mode `600`):

```sh
#!/bin/sh
# Pushes dnsmasq's lease file ("expiry mac ip name clientid" per line) to Wayline.
URL="http://192.168.1.1:8053/api/v1/dhcp/leases"   # one full node: the primary's address
CACERT=""                                          # for an https:// URL: the node's certificate (see below)
SOURCE="dnsmasq-main"
FILE=/tmp/dhcp.leases
TOKEN=$(cat /etc/wayline-dhcp-push.token) || exit 1
LOCK=/tmp/wayline-dhcp-push.lock
STALE=300                                          # seconds after which a lock is a dead run's
umask 077

# One run at a time. A lock older than $STALE (a run that was killed, or a clock that moved) is
# removed, and that is logged; a younger one means a push is running: the next lease event or
# cron run pushes.
if ! mkdir "$LOCK" 2>/dev/null; then
  T=$(cat "$LOCK/started" 2>/dev/null)
  case "$T" in ''|*[!0-9]*) T=0 ;; esac
  AGE=$(( $(date +%s) - T ))
  if [ "$AGE" -ge 0 ] && [ "$AGE" -le "$STALE" ]; then exit 0; fi
  logger -t wayline-dhcp-push "removing a lock left by a run that did not finish"
  rm -rf "$LOCK"
  mkdir "$LOCK" 2>/dev/null || exit 0
fi
date +%s > "$LOCK/started"
# The two temporary files live inside the lock, so one cleanup removes everything. A signal runs
# the same cleanup through "exit".
trap 'rm -rf "$LOCK"' EXIT
trap 'exit 1' HUP INT TERM
BODY="$LOCK/body"
OUT="$LOCK/out"

# IPv4 lines only (a DHCPv6 file also has "duid" and IPv6 lines) with a colon-separated MAC. The
# host name is cut down to characters that need no JSON quoting, and to the 253 bytes the server
# accepts: one name too long would make it refuse the whole push. The number of leases written
# goes to "$LOCK/count".
awk -v src="$SOURCE" -v cnt="$LOCK/count" 'BEGIN { h = "[0-9A-Fa-f][0-9A-Fa-f]"; mac = "^" h ":" h ":" h ":" h ":" h ":" h "$"
  printf "{\"source\":\"%s\",\"leases\":[", src }
  $3 ~ /^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$/ && $2 ~ mac {
    gsub(/[^A-Za-z0-9._*-]/, "", $4)
    printf "%s{\"mac\":\"%s\",\"ip\":\"%s\",\"hostname\":\"%s\",\"expiresUnixSeconds\":%d}", (n++ ? "," : ""), $2, $3, substr($4, 1, 253), $1
  }
  END { print "]}"; print n + 0 > cnt }' "$FILE" > "$BODY" ||
  { logger -t wayline-dhcp-push "cannot read $FILE"; exit 1; }

if command -v curl >/dev/null 2>&1; then
  set --
  [ -z "$CACERT" ] || set -- --cacert "$CACERT"
  CODE=$(curl -sS -m 15 -o "$OUT" -w '%{http_code}' -X POST "$@" "$URL" \
    -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
    -H "X-Wayline-Reason: dnsmasq lease push" --data-binary @"$BODY") || CODE=000
else
  set --
  [ -z "$CACERT" ] || set -- --ca-certificate="$CACERT"
  if uclient-fetch -q -T 15 -O "$OUT" "$@" \
    --header="Authorization: Bearer $TOKEN" --header="Content-Type: application/json" \
    --header="X-Wayline-Reason: dnsmasq lease push" --post-file="$BODY" "$URL"; then
    CODE=200
  else
    CODE=failed
  fi
fi

if [ "$CODE" = 200 ]; then
  # Accepted, but did the server keep anything? A DHCP host whose clock is wrong sends leases that
  # have "ended" already: they are all left out and the push clears the source.
  SENT=$(cat "$LOCK/count" 2>/dev/null)
  case "$(cat "$OUT" 2>/dev/null)" in
    *'"accepted":0'*)
      [ "${SENT:-0}" -gt 0 ] && logger -t wayline-dhcp-push \
        "the server kept none of $SENT leases (ended or unusable): is this host's clock right?" ;;
  esac
  exit 0
fi
logger -t wayline-dhcp-push "lease push failed ($CODE): $(head -c 300 "$OUT" 2>/dev/null)"
exit 1
```

Run it when a lease changes, and every 5 minutes as the backstop (a missed event or a restart of Wayline heals at the next run). On OpenWrt, `/etc/hotplug.d/dhcp/99-wayline`:

```sh
case "$ACTION" in add|update|remove) ( sleep 1; /usr/bin/wayline-dhcp-push ) & ;; esac
```

and a line in `/etc/crontabs/root` (`/etc/init.d/cron enable && /etc/init.d/cron start`): `*/5 * * * * /usr/bin/wayline-dhcp-push`.

Things to know:

- A failed push is written to the system log (`logread -e wayline-dhcp-push`) with the answer's reason. A 400 says which lease or bound it is about.
- **The address is `http://` in the script because that is how this guide serves the API** (`[api] listen` above, plain HTTP). That is fine on a wired network you control; the token travels in the clear there. When the way from the DHCP host to the node is not such a network, serve the API over HTTPS and use an `https://` URL: set `[api] tls = { self_signed = true }` on the node and restart (or give it your own certificate: [HTTPS without a proxy](running/users-and-sign-in.md)), copy `<data_dir>/api-tls/cert.pem` to the DHCP host (for example `/etc/wayline-api-cert.pem`), and set `CACERT="/etc/wayline-api-cert.pem"` in the script. The URL must name the node by a name or address that certificate covers (the host's name or its addresses). Without `CACERT` a self-signed certificate fails the check, and turning the check off (`curl -k`) would give up what `https://` is for. With your own certificate from a public CA, leave `CACERT` empty.
- **`curl` is not in the default OpenWrt image**; `uclient-fetch` is, and the script uses it when `curl` is missing. For `https://` it needs a TLS library and the certificate bundle (`ca-bundle` and `libustream-mbedtls` or `libustream-openssl`; `opkg install curl ca-bundle` for `curl`). The body goes through a file, so a long lease list is not held back by the limit on a command line's length.
- **Keep the DHCP host's clock right.** A lease's end (`expiresUnixSeconds`) is an absolute time on the DHCP host's clock, and the node compares it with its own. A DHCP host whose clock is behind the node's by more than a lease's remaining time (a router that has not set its clock yet, say) sends leases that look ended: the node leaves them out (`skippedExpired`), the answer is still a 200 with `"accepted": 0`, and the push clears that source's set. The script logs that case. A clock that is ahead only keeps a lease named a little longer.
- **The script's lock** is a directory in `/tmp`. A run that finds it younger than 5 minutes ends quietly (one push is running); an older one is a run that was killed, and the script removes it and says so in the system log.
- The token is in the script's command line while it runs, so other local users of the DHCP host could read it with `ps`: use it on a host only you use, with the token file readable by root alone. (`curl` can read a header from a file; `uclient-fetch` cannot.)
- A whole-set push needs no `Idempotency-Key`: sending the same list twice is the same as once (and the answer says `"changed": false`).
- `*` (dnsmasq's "no name") and empty names mean no name. Names are plain text: control characters and invisible format characters are refused.


## Updating

The web UI never updates the binary itself ([Versions and updates](running.md#versions-and-updates)). It checks the signed `releases.json` for your channel once a day and shows an update badge when a newer build exists (turn this off with `[updates] check = false`; through an egress proxy, set `[outbound] proxy`).

Because OpenWrt runs the static binary directly, Wayline detects the install type as `native`, so **Settings → System → Version and updates** displays `sudo wayline self-update --restart`. **Do not use `wayline self-update` on OpenWrt:**

- `wayline self-update --restart` calls `/usr/bin/systemctl` (or `/bin/systemctl`) to restart `wayline`, which does not exist on OpenWrt (`procd` uses `/etc/init.d/wayline`).
- `self-update` stages `.wayline.new` in the binary's directory and keeps the previous binary alongside it as `wayline.old`, doubling flash usage for the 29 to 35 MB binary.
- `self-update` reads the existing binary into memory and downloads the new binary into memory before writing it out, briefly holding two binaries of that size in RAM alongside the running resolver.

To upgrade safely on OpenWrt:

1. Read the [release notes](https://github.com/miguellzzz72-source/wayline/releases) for any configuration changes (releases before 1.0 can still change keys) and take a backup if desired (`wayline backup create -c /etc/wayline/wayline.toml -o router.ttbk`; [Backups and moving to a new machine](running.md#backups-and-moving-to-a-new-machine)).
2. Download and verify the new release binary (`SHA256SUMS` and `SHA256SUMS.minisig`) on a workstation as in [Installing the binary](#installing-the-binary).
3. Copy the new binary to the router alongside the existing one (or onto USB storage if flash is tight):
   ```sh
   scp "wayline-${ARCH}-linux" root@192.168.1.1:/usr/bin/wayline.new
   ```
4. Check the new binary and validate your configuration before swapping:
   ```sh
   chmod 0755 /usr/bin/wayline.new
   /usr/bin/wayline.new --version
   /usr/bin/wayline.new config check /etc/wayline/wayline.toml
   ```
5. Stop the service, replace the binary, and start it again:
   ```sh
   /etc/init.d/wayline stop
   mv /usr/bin/wayline.new /usr/bin/wayline
   /etc/init.d/wayline start
   ```

## What is not covered

- **OpenWrt package feeds (`.ipk` for opkg or `.apk` for apk):** not offered; Wayline is installed manually as a static binary.
- **LuCI integration and UCI configuration:** not offered; Wayline is configured in TOML (`/etc/wayline/wayline.toml`) and serves its own web UI on port 8053.
- **MIPS and MIPSEL routers:** not supported; only `x86_64`, `aarch64`, and hard-float `armv7` binaries are published.

## Status and feedback

This guide reflects the project's own checks against the release binaries, configuration schema, and update code, along with a community report from a user running `wayline-aarch64-linux` on OpenWrt on a Raspberry Pi 3B+. Community checks on OpenWrt 25.12.6 (an `x86_64` image in a container, and `aarch64` devices that were only read) confirmed:

- `/var` is in RAM (it points into `/tmp`) on every release checked, 25.12.6 included.
- `port='0'` with DHCP option 6 keeps DHCP on `dnsmasq` (`:67`, a client got a lease) while Wayline answers on `:53`.
- `/etc/init.d/wayline reload` sends `SIGHUP` through `procd_send_signal`: same PID, configuration reloaded.
- The static `x86_64` musl binary runs, serves UDP and TCP on the LAN address, and answers on the API and `/metrics`; `aarch64` also works (Raspberry Pi 3B+ report).

Two further checks were run later, one on a real router and one under emulation:

- The `fw4` rule above, applied unchanged on a real OpenWrt 25.12.6 `aarch64` router: `fw4 check` passes and the rule lands in `input_wan` (tcp and udp, ports 53, 8053 and 9153, before `jump reject_from_wan`), with `input_lan` untouched. This was a check of the generated ruleset only; no traffic from the WAN side was sent to confirm the drop.
- The v0.11.0 `armv7` binary (its checksum matched `SHA256SUMS`; its signature was not checked) starts and serves under QEMU user-mode emulation on an `x86_64` host, which is not OpenWrt: `config check` is OK, and a local record answers over UDP and TCP, the API returns 200 and `/metrics` returns Prometheus text. About 74 MiB RSS under emulation, which is not comparable with the figures in [Memory](#memory): treat it as indicative only.

Still unverified: a drop of real WAN traffic by the `fw4` rule, and the `armv7` binary on an actual router (real kernel, `procd`, timing and memory); nobody has reported an `armv7` device yet. It has not been tested across all OpenWrt releases or router hardware. If you run Wayline on OpenWrt—especially on another architecture, OpenWrt version, or `dnsmasq` / firewall setup—please share what worked or what needed adjustment in [issue #12](https://github.com/miguellzzz72-source/wayline/issues/12).
