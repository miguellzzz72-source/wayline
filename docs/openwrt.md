# Wayline on OpenWrt

A manual setup guide for running Wayline directly on an OpenWrt router as a static musl binary managed by `procd`, with `dnsmasq` kept for DHCP.

Back to [running.md](running.md).

> **Status:** community-supported, manual setup only. This guide is based on checks against the release binaries and configuration schema, together with a community report from a user running `wayline-aarch64-linux` on OpenWrt on a Raspberry Pi 3B+. It has not been tested on every OpenWrt release or router model; reports and corrections are welcome in [issue #12](https://github.com/miguellzzz72-source/wayline/issues/12).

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

- **Binary size:** about 30 MB uncompressed on disk (the compressed multi-arch container image is about 13 MiB, but the standalone binary written to router storage is about 30 MB). Routers with small flash need USB storage or overlay expansion.
- **Data directory:** `[node] data_dir` defaults to `/var/lib/wayline`. On OpenWrt, `/var` is a symlink into `/tmp` (RAM), so leaving the default loses everything on reboot—users, the setup token, devices named in the web UI, compiled filter snapshots, and the query log. Set `[node] data_dir` explicitly to persistent flash or a mounted USB drive.
- **Query log:** `[telemetry.qlog]` is enabled by default with `retention_days = 30` and `retention_bytes = "2GiB"`, and writes continuously. On internal flash, bound its size and age (for example `retention_bytes = "64MiB"` and `retention_days = 7`), turn it off (`enabled = false`), or place `[node] data_dir` on a USB drive. In a cluster, `[telemetry] mode = "ship"` can also send the query log to another node.

### Memory

Figures measured in this repository ([`docs/v1-gate.md`](v1-gate.md) and the project FAQ):

- **Idle (no blocklists):** about 14 MiB RSS.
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
- **Reloading vs. restarting:** `/etc/init.d/wayline reload` sends `SIGHUP` to hot-reload upstreams, routes, lists, groups, local records, `[access]`, `[ratelimit]`, and compatible listener changes without dropping queries ([Reload without restarting](running.md#reload-without-restarting)). Changes to `[node]`, `[cache]`, `[telemetry]`, or moving TCP listeners between wildcard and specific addresses require `/etc/init.d/wayline restart`.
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

## Device names

What Wayline can use for device names on an OpenWrt router today:

- **Names you give devices:** in the web UI (**Clients → Name this device…**, stored in `<data_dir>/state.db`; [Naming devices in the UI](running.md#naming-devices-in-the-ui)) or in config files via `[[client]]` entries matching by IP, CIDR, MAC address (`aa:bb:cc:dd:ee:ff`), or encrypted-DNS client ID (`id:<name>`).
- **Kernel neighbor table (ARP/NDP):** `[clients] neighbor_table` is on by default (refreshed every 60 seconds). Because Wayline runs on the router itself, it sees MAC addresses for LAN devices directly; a device named by its MAC in `[[client]]` or the UI keeps its name, groups, and rules if its LAN IP changes.
- **mDNS (`[clients] mdns = true`):** listens passively on UDP port 5353 for `<name>.local` announcements from phones, speakers, printers, and NAS devices on the LAN ([Names devices announce (mDNS)](running.md#names-devices-announce-mdns); requires a restart when changed). mDNS names label devices in the UI and query log only—they are not served as DNS answers, and host names never identify a device for policy rules.
- **Built-in `[[router]]` integrations:** today Wayline supports `unifi`, `opnsense`, `mikrotik`, and `fritzbox` ([Supported routers](running.md#supported-routers)). There is no OpenWrt router integration.

What is **not** available yet:

- **Wayline does not read `dnsmasq`'s lease file itself.** It does not do reverse-DNS (PTR) lookups to name devices or accept RFC 2136 dynamic DNS updates. When `dnsmasq` runs on another host, push its leases instead ([Pushing leases from another host](#pushing-leases-from-another-host)).

## Pushing leases from another host

`POST /api/v1/dhcp/leases` takes the full lease list of one DHCP server and names those devices in the query log and the clients list. Each push replaces what the same `source` pushed before, so ended leases drop out; an empty list clears the source. A source silent for an hour is forgotten, so push on every lease event and at least every 15 minutes. Leases of a `[[router]]` win over pushed ones for the same address. The set is held on the node that gets the push (it is not copied to other nodes). The token needs the operator role; agents are refused.

On the host that runs `dnsmasq` (`/etc/hotplug.d/dhcp/99-wayline`, plus a cron line every 10 minutes that runs it):

```sh
#!/bin/sh
# Pushes dnsmasq's whole lease file ("expiry mac ip name clientid" per line).
URL="http://wayline.lan:8053/api/v1/dhcp/leases"
TOKEN="your_api_token"
FILE=/tmp/dhcp.leases
BODY=$(awk 'BEGIN{printf "{\"source\":\"dnsmasq-main\",\"leases\":["}
  {gsub(/[^A-Za-z0-9._-]/,"",$4); printf "%s{\"mac\":\"%s\",\"ip\":\"%s\",\"hostname\":\"%s\",\"expiresUnixSeconds\":%d}", (n++?",":""), $2,$3,$4,$1}
  END{print "]}"}' "$FILE")
curl -s -m 5 -X POST "$URL" -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" -d "$BODY" >/dev/null ||
  logger -t wayline-sync "lease push failed"
```

`*` (dnsmasq's "no name") and empty names are taken as no name. Up to 4,096 leases per push.


## Updating

The web UI never updates the binary itself ([Versions and updates](running.md#versions-and-updates)). It checks the signed `releases.json` for your channel once a day and shows an update badge when a newer build exists (turn this off with `[updates] check = false`; through an egress proxy, set `[outbound] proxy`).

Because OpenWrt runs the static binary directly, Wayline detects the install type as `native`, so **Settings → System → Version and updates** displays `sudo wayline self-update --restart`. **Do not use `wayline self-update` on OpenWrt:**

- `wayline self-update --restart` calls `/usr/bin/systemctl` (or `/bin/systemctl`) to restart `wayline`, which does not exist on OpenWrt (`procd` uses `/etc/init.d/wayline`).
- `self-update` stages `.wayline.new` in the binary's directory and keeps the previous binary alongside it as `wayline.old`, doubling flash usage for the ~30 MB binary.
- `self-update` reads the existing binary into memory and downloads the new binary into memory before writing it out, briefly holding two ~30 MB binaries in RAM alongside the running resolver.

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

This guide reflects the project's own checks against the release binaries, configuration schema, and update code, along with a community report from a user running `wayline-aarch64-linux` on OpenWrt on a Raspberry Pi 3B+. It has not been tested across all OpenWrt releases or router hardware. If you run Wayline on OpenWrt—especially on another architecture, OpenWrt version, or `dnsmasq` / firewall setup—please share what worked or what needed adjustment in [issue #12](https://github.com/miguellzzz72-source/wayline/issues/12).
