# Running Wayline

> **Status:** stable releases are listed on the [releases page](https://github.com/miguellzzz72-source/wayline/releases). This page describes `main`; each release's notes say what it contains. Releases before 1.0 can still change configuration keys and APIs, and their notes call out every such change. What stands between 0.x and 1.0 is tracked in [`docs/v1-gate.md`](v1-gate.md).

## Start
```sh
wayline run                         # uses $WAYLINE_CONFIG, else /etc/wayline/wayline.toml, else defaults
wayline run -c wayline.toml        # explicit config file(s); later files override earlier ones
```
A minimal working config:
```toml
[[listen]]
proto = "udp"
addr = "127.0.0.1:5300"

[[listen]]
proto = "tcp"
addr = "127.0.0.1:5300"

[[upstream]]
name = "cloudflare"
url = "udp://1.1.1.1"

[[upstream]]
name = "quad9"
url = "udp://9.9.9.9"

[[upstream_group]]
name = "default"          # queries that match no route use this group
members = ["cloudflare", "quad9"]
strategy = "fastest"      # failover | round_robin | weighted | fastest | parallel
```
```sh
wayline run -c dev.toml
dig @127.0.0.1 -p 5300 example.com
```
Defaults without `[[listen]]`: UDP and TCP port 53 on `0.0.0.0` and `[::]`, with one worker thread per available CPU (container CPU limits are respected). Ports below 1024 need root or `CAP_NET_BIND_SERVICE`. DoT, DoH, DoQ, and DoH3 listeners are described in "[Encrypted DNS for your devices](#encrypted-dns-for-your-devices-dot-doh-and-doq)".

The first thing `wayline run` does is draw a few bytes from the operating system's random source, before it reads the configuration, locks its data directory or binds a port. If that source is not available (a sandbox that blocks `getrandom` or `/dev/urandom`, for example) the node stops there and not at its first TLS connection; where the cryptography library reports the error it is logged as "the operating system's random source is not available: ...; refusing to start", and the library may instead print its own `getrandom` line and abort the process. A source that fails only later can still stop the process at that point.

<!-- index:begin -->
## Where to find things
Some topics have a page of their own, listed here; the rest is on this page, below. The headings of a topic that moved stay on this page and point to its new place.

- [Running on Kubernetes](running/kubernetes.md): The Helm chart, scaling the resolver pods, and Kubernetes workloads as devices.
- [Monitoring and alerts](running/monitoring.md): Charts and maps, the query log, service-level objectives, checks, OpenTelemetry and dnstap, device anomalies and alerts.
- [Web UI, API and agents](running/web-ui-api-and-agents.md): The web UI and its health views, the API and the command line client, and the tools and plans for AI agents.
- [Users, roles and sign-in](running/users-and-sign-in.md): The first admin, roles, API tokens, two-factor and OpenID Connect sign-in, and the audit log.

**In trouble?**
- Port 53 is already in use: [Raspberry Pi and Linux](#raspberry-pi-and-linux)
- A node stops answering: [When a node stops answering (the watchdog)](#when-a-node-stops-answering-the-watchdog)
- You want to ask for help: [Support package](#support-package)
- What a client gets when a query can't be answered: [Error responses](#error-responses)
<!-- index:end -->

## Container image
`ghcr.io/miguellzzz72-source/wayline:latest` is the newest stable release (also `:X.Y.Z`, `:X.Y`, and `:X`; `:edge` is built from every commit on `main`), for `linux/amd64`, `linux/arm64` (Raspberry Pi 3/4/5 with a 64-bit OS), and `linux/arm/v7` (32-bit Pi OS). It contains one static binary, CA certificates, and time-zone data, about 13 MiB compressed, with no shell. It runs as user `65532:65532`.
```sh
docker run -d --name wayline --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  -p 53:53/udp -p 53:53/tcp -p 8053:8053 -p 9153:9153 \
  -v "$PWD/wayline.toml:/etc/wayline/wayline.toml:ro" \
  -v wayline-data:/var/lib/wayline \
  ghcr.io/miguellzzz72-source/wayline:latest
```
- The config is read from `/etc/wayline/wayline.toml` when it exists; otherwise the built-in defaults apply. `/var/lib/wayline` is the only path written to.
- With `-p` (bridge networking), port 53 works with every capability dropped: Docker lets unprivileged users bind low ports inside the container's own network namespace.
- With `--network host` (useful on a Pi, so the logs show real client addresses), that exception doesn't apply. Let unprivileged users bind port 53 on the host:
  ```sh
  echo 'net.ipv4.ip_unprivileged_port_start=53' | sudo tee /etc/sysctl.d/50-wayline.conf && sudo sysctl --system
  ```
  Alternatively, run the container as root with only that one capability: `--user 0:0 --cap-drop ALL --cap-add NET_BIND_SERVICE`. Adding `NET_BIND_SERVICE` while running as `65532` doesn't work, because Docker doesn't pass added capabilities to non-root users.
- Reload with `sudo kill -HUP "$(docker inspect -f '{{with .State.Pid}}{{.}}{{end}}' wayline)"` (not `docker kill -s HUP`, see [Reload in Docker](#reload-in-docker)); stop with `docker stop` (a graceful drain, see [Stop](#stop)).

Build it yourself with `docker buildx build -t wayline:dev .` (add `--platform linux/amd64,linux/arm64,linux/arm/v7` for all three). The build cross-compiles, so it doesn't need QEMU.

## Raspberry Pi and Linux
Two ways, both with real client addresses (host networking) and port 53 without running as a full root process. Native is the simplest on a Pi or any Linux machine, because it needs no Docker; use the Docker Compose bundle (described after the native steps) if you already run Docker. Pi 3, 4, 5, and Zero 2 W are supported (64-bit or 32-bit OS); ARMv6 boards (Pi 1, Zero W) aren't.

**Native (systemd), recommended:** `deploy/systemd/install.sh` downloads the static binary for your CPU, checks the release signature (minisign) and its SHA-256, creates a `wayline` system user, installs a sandboxed systemd unit (`ProtectSystem=strict`, only `CAP_NET_BIND_SERVICE`, `MemoryMax=256M`) and the starter config (an existing `/etc/wayline/wayline.toml` is kept), then starts the service and waits until it's ready.
```sh
curl -fsSLO https://raw.githubusercontent.com/miguellzzz72-source/wayline/main/deploy/systemd/install.sh
less install.sh                     # read before running as root
sudo sh install.sh                  # the latest release; --edge: builds from main
sudo -u wayline /usr/local/bin/wayline auth setup-token -c /etc/wayline/wayline.toml
```
**Guided setup.** Run in a terminal on a new machine, the installer asks one question first: press Enter for the recommended settings (the starter config: encrypted upstreams, one balanced blocklist, a 7-day query log), or choose **Walk me through the options**. Each step shows its default in `[brackets]`; Enter or `skip` keeps it:
1. **Builds:** releases or edge.
2. **Upstreams:** Cloudflare and Quad9 (encrypted, the default), one provider (Cloudflare, Quad9, Google, Mullvad, AdGuard), plain DNS for networks that block port 853, your own server, or Alibaba and Tencent together (AliDNS as plain DNS, which is how its provider documents the free service, and DNSPod encrypted; whichever is faster). Whichever you choose, each provider sees the names looked up through it, under its own terms, and the free public services have rate limits.
3. **Starting blocklists:** one or more of HaGeZi Pro (the default), Light, Pro++, Threat Intelligence, Steven Black's hosts, and OISD small, or none (add lists later on the Lists page).
4. **Where DNS listens:** every address, or one.
5. **systemd-resolved:** turn its stub listener off if it holds port 53.
6. **The first admin:** a setup token for the web UI (the default), or a username and password now.
7. **The query log:** how many days to keep, and how much it records (privacy level 0 to 3).

A summary comes before anything is installed. The answers become `/etc/wayline/wayline.toml`, checked with `wayline config check` before the service starts.
- **No guided questions** when stdin isn't a terminal (`curl … | sh`, automation), with `--yes`, or when `/etc/wayline/wayline.toml` already exists (a re-run upgrades the binary and keeps your config). One question can still come, in a terminal, even on a re-run or with `--yes`: when systemd-resolved is running with its stub listener on (Ubuntu and some Debian setups), the installer asks `[Y/n]` whether to turn the stub off. `--disable-resolved-stub` answers it in advance; without a terminal the installer leaves systemd-resolved as it is. To see the guided questions again on a machine that already has Wayline, run `sh install.sh --config-only /tmp/test.toml` (it changes nothing), or uninstall first (below).
- **Automation:** `--interactive` asks even without a terminal and reads the answers from stdin; `--config-only FILE` writes the config and stops (no root needed), to see what the answers produce. The menu numbers stay the same from one version to the next, so a fixed answer stream keeps its meaning: a new choice takes the next number (for the upstreams, 7 is plain DNS, 8 your own server, and 9 Alibaba and Tencent).
- **Language:** the installer's questions and messages, and the comments of a config the walk-through writes, are English, except with a Simplified Chinese locale (the starter config, which Enter, `--yes` and a piped run install, is the same in every language). With `LANG` or `LC_ALL` set to `zh_CN`, `zh_SG`, `zh_Hans` or `zh` the installer picks Chinese by itself, as the web UI does for a browser that asks for it (the installer lists the languages the web UI offers that it has a catalog for); any other locale, Traditional Chinese `zh_TW` and `zh_HK` included, stays English. `sudo sh install.sh --lang zh-Hans` (or `sudo WAYLINE_LANG=zh-Hans sh install.sh`: a variable set before `sudo` doesn't reach the installer) asks for Chinese on any machine, and `--lang en` or `WAYLINE_LANG=en` forces English on a Chinese one; the tag is case-insensitive and `--lang` wins. In Chinese, a yes/no question also takes `是` or `否` (or a full-width `ｙ` or `ｎ`) and asks again for anything it can't read. Other language tags are accepted as placeholders for now and print English. `--help` follows the same choice, with `--lang` before or after it.
- **The first admin "now"** is created on the service's first start from an Argon2id hash in a root-only systemd drop-in, which the installer removes once the service is up. The password itself isn't stored.

Re-running it upgrades the binary in place. `sudo wayline self-update --restart` does the same check-and-swap from the binary itself (`--channel edge` for builds from main, `--check` to only look): it verifies the signature with the release key built into the binary and the binary's SHA-256, test-runs the download, swaps it in atomically, and keeps the previous binary as `wayline.old`. In containers it refuses (pull a new image instead). `--to 0.8.0` installs that version only, from its own release page (older than the running one too: that's how to go back), and `--to 0.8.0-edge.393` an edge build while it is still the newest on the edge channel (edge binaries are replaced on every build, so an older one can't be downloaded); the release's signed `releases.json` must name the version and list the same checksum. To let the cluster upgrade the node for you, see [Upgrading from the cluster](#upgrading-from-the-cluster) (`install.sh --cluster-updates`).

**Uninstalling:** `sudo sh install.sh --uninstall` stops and disables the service and removes its unit and the binary (`wayline.old` too).
- **The system resolver:** if the install turned off systemd-resolved's stub listener, it asks to restore it (the default). `/etc/resolv.conf` is put back as the install found it (the install records the link it replaced, or keeps a copy of the file), and systemd-resolved is restarted, so the machine resolves names again without Wayline. Without a terminal or with `--yes` it restores without asking; `--keep-resolver` leaves it as the install set it. Installs from before this was recorded get the usual stub link (`/run/systemd/resolve/stub-resolv.conf`).
- **Config and data** (`/etc/wayline`, `/var/lib/wayline`: users, query log, lists) are kept, so a later install picks them up. It asks whether to delete them; `--purge` deletes them and the `wayline` user without asking.
- Point your router's DNS setting back at your previous server if it handed out this machine.

**Docker Compose:** `deploy/compose/` has `compose.yaml` and a starter `wayline.toml` (encrypted upstreams, one balanced blocklist, a 7-day query log).
```sh
mkdir wayline && cd wayline
curl -fsSLO https://raw.githubusercontent.com/miguellzzz72-source/wayline/main/deploy/compose/compose.yaml
curl -fsSLO https://raw.githubusercontent.com/miguellzzz72-source/wayline/main/deploy/compose/wayline.toml
docker compose up -d
docker compose exec wayline wayline auth setup-token     # then open http://<host>:8053/
```
Check port 53 before the first start: `sudo ss -Hultpn 'sport = :53'` should print nothing. If it shows a program (on Ubuntu, systemd-resolved), the container stops at start with "Address in use" and Docker restarts it in a loop, with the reason only in `docker compose logs`: see **Port 53 already in use**, below.

The container uses the host network, a read-only root filesystem, and only `NET_BIND_SERVICE`, as root inside the container by default. To run it as the image's unprivileged user, set `net.ipv4.ip_unprivileged_port_start=53` on the host (`echo net.ipv4.ip_unprivileged_port_start=53 | sudo tee /etc/sysctl.d/50-wayline.conf && sudo sysctl --system`) and switch `user:` in `compose.yaml`. Updates: `docker compose pull && docker compose up -d`. Reload the config without a restart: see [Reload in Docker](#reload-in-docker).

**Port 53 already in use:** the default listeners are on `0.0.0.0` and `[::]`, and on Linux a program that listens on port 53 on any one address of the machine is enough to block them (always for TCP; for UDP, a program that also sets `SO_REUSEPORT` and runs as the same user doesn't block the bind, and then shares the port with Wayline). The start then stops with, for example, `wayline: Udp 0.0.0.0:53: Address already in use (os error 98)`, followed on the same line by what to do. To see which program holds the port (`sudo` shows the processes of every user):
```sh
sudo ss -lunp 'sport = :53'    # UDP
sudo ss -ltnp 'sport = :53'    # TCP
```
The usual ones are systemd-resolved's stub listener on `127.0.0.53` (below), `dnsmasq` (including the one libvirt starts for its virtual machine network, on the bridge's address, often `192.168.122.1` on `virbr0`), another resolver or ad blocker, and the built-in DNS service of a NAS or router. Stop the program if Wayline replaces it. To run beside it with a native install or host networking (the Compose bundle), listen on this machine's own address instead of on every address:
```toml
[[listen]]
proto = "udp"
addr = "192.168.1.2:53"   # this machine's LAN address

[[listen]]
proto = "tcp"
addr = "192.168.1.2:53"
```
To bind by network interface name instead of a static IP (useful with DHCP, SLAAC, IPv6 prefix delegation, VPN tunnels such as `wg0` or `tailscale0`, or multi-homed hosts where you want kernel-level interface isolation), set `interface` on `[[listen]]` (Linux `SO_BINDTODEVICE`; unprivileged on Linux 5.7+ for non-VRF interfaces, zero restart on IP changes):
```toml
[[listen]]
proto = "udp"
addr = "0.0.0.0:53"
interface = "eth0"

[[listen]]
proto = "tcp"
addr = "0.0.0.0:53"
interface = "eth0"
```
You can also choose which interfaces this node's wildcard DNS listeners bind to in the web UI under **Settings → System → Network interfaces** (node-local, never replicated across a cluster; `[api]` stays unchanged so you cannot lock yourself out of the UI). With Docker Compose this goes into the bundle's `wayline.toml`, which `compose.yaml` mounts as `/etc/wayline/wayline.toml` and which has this example commented out. With `[[listen]]` set, only the listed addresses answer: the machine itself on `127.0.0.1` and a device that reaches the machine on another of its addresses (a second network, a VPN, a virtual machine network) get no answer, so list every address that should answer, IPv6 ones included. Each listed address must exist when Wayline starts (a static address, or a DHCP reservation in the router); if it isn't there yet, the start fails and systemd (`Restart=on-failure`) or Docker (`restart: unless-stopped`) tries again. With published ports (`docker run -p`, as in "Container image") the address doesn't exist inside the container, so leave `[[listen]]` as it is and publish on the one address instead: `-p 192.168.1.2:53:53/udp -p 192.168.1.2:53:53/tcp`. A reload applies listener changes, binding the new listeners before it closes the old ones; a listener other than plain UDP (tcp, dot, doh, doq, doh3) that moves between the wildcard address and one address on the same port therefore needs a restart, because the old listener still holds the port. If a listed address can't be bound on a reload (a typo, or an address that isn't up yet), the reload keeps every listener of that protocol it would have closed, so the old addresses, IPv6 ones included, keep answering until a reload where everything binds (see "Reload without restarting"). After a failed start, a restart is the simplest way anyway (`sudo systemctl restart wayline`, `docker compose restart`).

On Ubuntu and some Debian setups, systemd-resolved's stub listener holds `127.0.0.53:53`. `install.sh` turns it off with the recommended settings of a new install in a terminal, asks in the walk-through (step 5), and asks `[Y/n]` on a re-run or with `--yes` in a terminal; without a terminal it leaves it as it is, unless `--interactive` feeds the answers of a new install; `--disable-resolved-stub` turns it off without asking (the walk-through still asks, and its answer wins). The machine then resolves through Wayline. After turning it off the installer waits up to 15 seconds for port 53 to be free before it starts the service; if something still holds it, the installer prints what (the `ss` line, with the process) and the next step; for Compose, add `DNSStubListener=no` under `[Resolve]` in `/etc/systemd/resolved.conf.d/wayline.conf` and `sudo systemctl restart systemd-resolved`.

**Small Pis and SD cards:** the query log writes continuously; keep `[telemetry.qlog] retention_days` short (the starter config uses 7) or put `/var/lib/wayline` on a USB SSD. On a Pi Zero 2 W (512 MB) also set `[node] workers = 2` and `[cache] max_bytes = "16MiB"`, and prefer smaller blocklists.

Then point your router's DHCP DNS server setting at the Pi's address so every device uses it.

## Unraid
`deploy/unraid/wayline.xml` is a Docker template for Unraid 6.10 and later, contributed and tested on Unraid by a user. From the Unraid terminal:
```sh
curl -fsSL -o /boot/config/plugins/dockerMan/templates-user/my-Wayline.xml \
  https://raw.githubusercontent.com/miguellzzz72-source/wayline/main/deploy/unraid/wayline.xml
mkdir -p /mnt/user/appdata/wayline/config      # optional: the starter config from deploy/compose
curl -fsSL -o /mnt/user/appdata/wayline/config/wayline.toml \
  https://raw.githubusercontent.com/miguellzzz72-source/wayline/main/deploy/compose/wayline.toml
mkdir -p /mnt/user/appdata/wayline/data /mnt/user/appdata/wayline/secrets
chown -R 99:100 /mnt/user/appdata/wayline      # the container runs as nobody:users
```
Then **Docker → Add Container**, pick **Wayline**, give it a fixed IP address, and **Apply**. Sign in to the web UI with the setup token in `/mnt/user/appdata/wayline/data/setup-token`, or set the template's bootstrap admin variables.
- The container uses `br0`, so it has its own LAN address: each device shows up as itself and port 53 doesn't clash with the server. Enable **Settings → Docker → Host access to custom networks** if the Unraid server itself should use it.
- `appdata/wayline/config` is mounted read-only at `/etc/wayline`, `appdata/wayline/data` at `/var/lib/wayline`, and `appdata/wayline/secrets` read-only at `/run/secrets` for `*_file` settings.
- Router keys: one pasted in the UI is saved in `appdata/wayline/data/secrets/` (the UI takes the key itself, not a file name). Key files for routers in `wayline.toml` go in `appdata/wayline/config` (`/etc/wayline/...`) or `appdata/wayline/secrets` (`/run/secrets/...`).
- It runs as `nobody:users` (`--user 99:100`, the owner of Unraid's appdata) with every capability dropped, a read-only root filesystem, and `no-new-privileges`; on `br0` port 53 needs no capability. If the log says "Permission denied" for `/var/lib/wayline`, run `chown -R 99:100 /mnt/user/appdata/wayline` and restart it. The image has no shell, so use `docker exec Wayline wayline ...` from the Unraid terminal instead of the Docker page's Console.

[deploy/unraid/README.md](../deploy/unraid/README.md) has the details.

## OpenWrt
Wayline can run directly on an OpenWrt router with an `x86_64`, `aarch64`, or hard-float `armv7` CPU as a manual static-binary install managed by `procd` (MIPS and older ARM routers aren't supported, and there is no `.ipk`/`.apk` package feed or LuCI app).

- **Storage and memory:** allow about 30 MB for the static binary and set `[node] data_dir` to persistent flash or USB storage (on OpenWrt `/var` lives in `/tmp`, which is RAM). Bound `[telemetry.qlog]` (2 GiB by default) or turn it off on flash. Leave 256 MiB or more of RAM for compiling large blocklists.
- **Coexistence and WAN access:** keep `dnsmasq` for DHCP with its DNS port turned off (or forwarding `.lan` only), bind `[[listen]]`, `[api] listen`, and `[telemetry.metrics] listen` to the LAN address only, and keep ports 53, 8053, and 9153 blocked from the WAN zone.
- **Updates:** replace the verified binary and restart the `procd` service rather than running `wayline self-update` (which assumes `systemd` and keeps a second copy of the binary).

[docs/openwrt.md](openwrt.md) walks through the full manual setup, `procd` script, `dnsmasq` options, and firewall rules.

## Moving from Pi-hole
`wayline import pihole PATH -o pihole.toml` turns a Pi-hole setup into Wayline configuration. PATH is a Teleporter export (Settings → Teleporter → Export: a `.zip` from Pi-hole v6, a `.tar.gz` from v5), a `gravity.db`, or a copy of `/etc/pihole`. The output is checked to load before it's written.

| Pi-hole | Wayline |
|---|---|
| Upstream DNS servers (`IP#port`) | `[[upstream]]` `pihole-N` in the `default` upstream group, strategy `fastest` (Pi-hole also prefers the fastest server) |
| Conditional forwarding (rev servers) | an upstream, an upstream group, and a `[[route]]` for the local domain and every reverse zone of the network (a /23 is two /24 zones), with a DNSSEC negative trust anchor |
| Local DNS records, CNAME records | `[[record]]` A/AAAA and CNAME (with the CNAME's TTL) |
| Adlists (`https://`, `file://`) | `[[list]]` named `pihole-<id>-<file>`, with `url` or `path`; switched-off ones stay with `enabled = false`; v6 allowlists become `kind = "allow"` |
| Allowed / denied domains, exact and regex | inline lists `pihole-allow-exact`, `pihole-deny-regex`, ..., one per set of groups. Exact entries match only that name (`match = "exact"`). Regexes keep `;querytype=` and `;invert` |
| Groups (Default → `default`) | `[[group]]` with exactly the lists Pi-hole gave it. A switched-off group gets no lists |
| Clients (IP, CIDR, MAC) | `[[client]]` named by the Pi-hole comment, in the same groups. Clients in no group (nothing is blocked for them in Pi-hole) go to `pihole-no-group`, which has no lists |
| DHCP reservations | named devices: the MAC and IP join a matching client, or become a new one named by the host name |
| DNSSEC, rate limit, blocking mode (NULL, NXDOMAIN, NODATA) | `[dnssec] mode = "validate"`, `[ratelimit]`, each group's `block_mode` |

The header lists what has no equivalent, by setting name (values, such as password hashes, are never copied):
- clients matched by host name or network interface (add their IP or MAC instead);
- the DHCP server (Wayline leaves DHCP to your router);
- privacy level, web-server, and other Pi-hole-only settings. From v6, only settings marked as changed from their defaults are listed;
- the `IP` blocking modes, entries switched off, and domain entries our regex engine can't run (backreferences and lookaround).

Query history, the admin password, and API tokens aren't imported. The output is a complete starting configuration: on a fresh install, use it as is next to your node settings (`wayline run -c wayline.toml -c pihole.toml`). Into an existing one, merge by hand: both define the `default` upstream group and group. Upstreams on the Pi-hole machine itself (`127.0.0.1#5335`, usually unbound) are flagged: keep that resolver running next to Wayline (a built-in recursive resolver is on the post-1.0 list). CI imports real exports from the official Pi-hole v6 and v5 images and checks the answers (`deploy/pihole-import-e2e.sh`).

## Moving from Technitium
`wayline import technitium http://192.168.1.2:5380 -o technitium.toml` reads a running Technitium DNS Server through its API and writes Wayline configuration. In Technitium, create an API token (Administration → Sessions → Create Token). Pass it in `TECHNITIUM_TOKEN`, or in a file with `--token-file`; it's never a command-line argument, so it doesn't show up in `ps`. The output is checked to load before it's written, and the token never appears in it.

| Technitium | Wayline |
|---|---|
| Forwarders (UDP, TCP, TLS, HTTPS; `name (ip:port)` pins the address) | `[[upstream]]` `technitium-N` in the `default` group; concurrent forwarding becomes `parallel` with the same fan-out |
| Primary zones | `[[record]]` A, AAAA, CNAME, PTR, TXT, MX, SRV, with their TTLs (SOA and apex NS aren't needed) |
| Forwarder zones (conditional forwarding) | upstreams by priority, a group, and a `[[route]]` for the zone. A negative trust anchor applies unless every forwarder of the zone validated |
| Block list URLs (`!` = allow list), blocked and allowed zones | `[[list]]`; the zones become inline lists `technitium-blocked` / `technitium-allowed` (subtree, like Technitium) |
| Blocking type (NXDOMAIN, custom address) | each group's `block_mode` |
| Advanced Blocking app groups | `[[group]]` with the group's URL lists (shared when groups use the same URL), names, and regexes. The group for `0.0.0.0/0` becomes `default`; other networks become the group's `networks`. Server-wide lists apply to every group |
| Blocking bypass list | a `technitium-bypass` group with those networks and no lists |
| DHCP reservations | named devices (MAC and IP) |
| DNSSEC validation, per-address rate limit, saving the cache | `[dnssec]`, `[ratelimit]` (queries per minute), `[cache] persist` |

The header lists what isn't imported:
- secondary and stub zones;
- forwarders given only by name;
- record types we don't serve locally;
- groups chosen by listener or DoH host name;
- per-list blocking answers;
- the DHCP server;
- encrypted listeners (set them up under Encrypted DNS for your devices);
- recursion ACLs, TSIG, zone transfers, the outgoing proxy, and other apps.

Technitium's backup files use a private binary format, so the importer reads the documented API instead (ADR-062). CI runs it against the official Technitium image (`deploy/technitium-import-e2e.sh`).

## Versions and updates
Every build says exactly what it is, the same way on every architecture:
```
$ wayline --version
wayline 0.1.0-edge.64 (commit 3f46fd4, built 2026-10-05T12:00:00Z, channel edge, aarch64-unknown-linux-musl)
```

**Version formats:**
- releases are `0.1.0`;
- builds of `main` are `0.1.0-edge.<run>`;
- a local build is `dev` with its commit.

The same build identity, and how the node was installed (`native`, `container`, or `helm`), shows in the web UI's sidebar (with the node's name and, in a cluster, whether it's the **primary** or a **replica**: changes saved on a replica's UI go to the primary) and **Settings → System → Version and updates**, in `GET /api/v1/system/info` (`build`, `update`), in `wayline_build_info{version,commit,channel,target}`, and on the Cluster page for every node.

**Update checks:**
- **How:** once a day, a node reads its channel's `releases.json` (published with every release, signed with the release key) and compares versions: `up_to_date`, `available`, `newer` (a dev build), or `unknown` (not checked yet, or failing). An index whose signature doesn't verify is ignored.
- **When:** a minute after the node starts, then every 24 hours (an hour after a failed check). To look now, an admin clicks **Check now** under **Settings → System → Version and updates** (`POST /api/v1/system/update-check`). It's handy on the edge channel, which publishes several builds a day. Clicks less than a minute apart show the last result without fetching again. Nothing is installed.
- **Where it shows:** an **update** pill next to the version in the sidebar, the Version and updates panel (with the step for your install), the Cluster page (each node's version), and `wayline_update_available` (1 when an update exists).
- **Behind a proxy:** `[outbound] proxy = "http://proxy.example:3128"` (also configurable in the web UI under **Settings → System → Outbound proxy**, admin-only) sends the check and URL blocklist downloads through an HTTP CONNECT proxy, or `socks5://…` through SOCKS5; credentials go in the URL (`http://user:password@…`, sent verbatim without percent-decoding) and are never logged, shown back in the UI/API, or included in a support package. An `https://` URL stays TLS end to end, and the release index's signature and each list's checks are unchanged. `http://` proxies tunnel via `CONNECT`, so `https://` list URLs are recommended (or the proxy must allow `CONNECT` on the target port). The key covers the check, **Check now**, and every URL list fetch (first download, schedule, `SIGUSR1`, **Refresh now**), including redirects, and takes effect on reload and cluster sync without a restart; `wayline self-update` and the cluster's update service still download directly.
- **Air-gapped:** `[updates] check = false` means nothing leaves the node; `[updates] index_url` points at a mirror (still verified with the built-in key).

**Checking what you run** (NFR-005):
- **Binaries:** `SHA256SUMS` is signed with the release key (minisign; `install.sh` and `wayline self-update` check it for you). The public key is `deploy/release/wayline-release.pub`.
- **Images** are signed with [cosign](https://docs.sigstore.dev/) through GitHub's keyless signing: the signature names the repository's image workflow, and is in Sigstore's public log.
  ```sh
  cosign verify ghcr.io/miguellzzz72-source/wayline:0.5.0 \
    --certificate-identity-regexp '^https://github\.com/miguellzzz72-source/wayline/\.github/workflows/image\.yml@' \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com
  ```
- **What's inside:** each binary carries its dependency list (`cargo audit bin wayline` reads it), and every release has a CycloneDX SBOM per binary (`wayline-<arch>-linux.cdx.json`, listed in the signed `SHA256SUMS`).
- **Rebuilding:** a release builds the same bytes from the same commit. The build date in `--version` is the commit's time. To compare, build the Dockerfile's `bin` stage with the build arguments `--version` shows (`WAYLINE_BUILD_VERSION`, `WAYLINE_BUILD_COMMIT`, `WAYLINE_BUILD_DATE`, `WAYLINE_BUILD_CHANNEL`) and `SOURCE_DATE_EPOCH` set to the commit's Unix time, then compare checksums. A nightly job builds every commit twice from scratch and fails if the two differ.

The UI never replaces a node's binary itself. The panel shows the step for your install:
- **Native:** `sudo wayline self-update --restart` (`--channel edge` for edge).
- **Container:** `docker compose pull && docker compose up -d`.
- **Helm:** `helm upgrade`, or bump the chart version in your GitOps values.

In a cluster, upgrade replicas first. A cluster can do this for its native nodes: see [Upgrading from the cluster](#upgrading-from-the-cluster).

## Backups and moving to a new machine
```sh
wayline backup create -o pi.ttbk               # safe while Wayline runs
wayline backup create --include-qlog -o pi.ttbk # also the query log (can be large)
wayline backup show pi.ttbk                     # check it and list what's in it
wayline backup restore pi.ttbk                  # on the new machine, Wayline stopped
```
Admins can also download one in the web UI after signing in (**Settings → System → Download a backup**), or with `GET /api/v1/backup` from a signed-in session (the session cookie). A backup holds the user database, so downloading one needs a signed-in session, like the other account changes: an API token or HTTP Basic gets `403`. For scripts and cron, run `wayline backup create` on the node. Each download is recorded in the audit log as `backup.create`. Downloads leave out the query log; use the command for that.

**In a backup:**
- the config files the node was started with;
- users (password hashes, two-factor secrets) and API tokens;
- devices, names, and forwarded domains made in the UI;
- the audit log, statistics history, and anomaly baselines;
- the query log, with `--include-qlog`.

**Left out:**
- sign-in sessions (everyone signs in again);
- downloaded lists, compiled snapshots, and the cache, which are rebuilt;
- the cluster identity and its CA key. A restored cluster member starts on its own: run `wayline cluster init` or join it again;
- router keys pasted in the UI (`secrets/` in the data folder): after a restore, each such router says **key missing: enter it again** until an administrator pastes it again. A copy of the whole data folder, a volume snapshot, or a Kubernetes PVC snapshot does hold those keys in plain text: keep `secrets/` at mode 0700 and its files at 0600, keep such copies private, and encrypt the volume or the snapshot storage.

The file is zstd-compressed tar with a manifest of BLAKE3 checksums, written owner-only (`0600`); keep it private.

**Restore:**
- Every file is checked before anything is written, so a damaged or truncated backup changes nothing.
- Existing files are only replaced with `--force`.
- Data goes back to the directory it came from, or `--data-dir`. Config files go back where they were, or `--config-dir`.
- It refuses while Wayline is running on that data directory (it can't take the directory's lock): stop the service first.
- Files are given the data directory's owner, so a restore run as root works for the `wayline` service user.
- If you restore into a different data directory, the restored config still names the old one: restore says so, and you set `data_dir` (or add a small file that does).

### Exporting settings
A backup moves a whole node. To carry only the settings a person made by hand (in the web UI or through the API) to another install, export them to one text file. It is read back with [`wayline ctl import-settings`](#importing-settings) (a preview first, then one change that cannot be undone).

```sh
wayline ctl export-settings -o settings.toml                      # the usual kinds
wayline ctl export-settings --kind client --kind record -o devices.toml
wayline ctl export-settings --kind anomaly_mute -o mutes.toml     # mutes only when asked for
wayline ctl export-settings --all-kinds -o everything.toml
```
It runs against a running node like the other `wayline ctl` commands (`WAYLINE_TOKEN` or `--token-file`, `--url`), needs an operator's or an administrator's API token, and writes the file owner-only (`0600`); it refuses to replace a file without `--force`. With `--force` the file is written next to the target (in the same directory, which must be writable) and renamed over it, so a failed write leaves the old file as it was and a symlink at the path is replaced, not followed; a process killed between the two steps leaves a file named `.NAME.PID-N.tmp` (owner-only, with the export in it) next to the target: delete it. The API call is `GET /api/v1/settings/export` (see [the API](running/web-ui-api-and-agents.md#changing-the-configuration-in-the-ui)). Each export is recorded in the audit log as `settings.export`, with counts only.

**Not a backup.** The file has no users, API tokens, sessions, audit log, statistics, query log, router keys, or cluster identity: `wayline backup` is the tool for a whole node.

**What it holds,** by kind: devices (`client`: their names, match keys and groups), local names (`record`), forwarded domains (`forward`), quick rules (`rule`, without who made them or when), upstreams (`upstream`), upstream groups (`upstream_group`), lists (`list`), groups (`group`), schedules (`schedule`), and, only when you ask for the kind, anomaly mutes (`anomaly_mute`: they are about particular devices). An upstream group is written with its `backup` list, in its order (see [Backup upstreams](#backup-upstreams)). Alert destinations and rules, the rate limit, the exclusions, the simulation and rollout settings, Kubernetes maps, routers, the outbound proxy and the listening interfaces are not in it, and neither are the sections of a node's own configuration file that name a path on that node: the lease files of `[[dnsmasq_leases]]` ([Names from dnsmasq's lease file](#names-from-dnsmasqs-lease-file)) are node-local, so the file holds neither their paths nor their names.

**Treat the file like a backup.** It has no login in an address, no query value and no header value, but it still names your devices with their MAC addresses and client IDs (`id:...`), local names, addresses, networks, and the notes people typed. The rest of an address is written as it is: its host, port and path, and a DNS stamp (`sdns://...`) whole, so a token or profile ID that stands in a path or in a stamp (a chat webhook's address, a resolver profile ID) is in the file. Keep it private, do not post it in an issue or a chat, and delete it when it has been used.

**Credentials are taken out, not marked.** The whole user part of an address (the user name and the password, or a token used as either: `https://user:password@host/`, `https://TOKEN:@host/` and `https://TOKEN@host/` are all written `https://host/`), every value of an address's query, an address's fragment (`#...`) and every header's value are left out of what is written: `https://dns.example/q?token=abc#frag` is written `https://dns.example/q?token=`, and a header is written with an empty value. This holds for an upstream's `url`, `proxy` and `relay`, a list's `url` and a forwarded domain's servers (a server written without `scheme://` is plain DNS and is read that way). An address that cannot be read well enough to tell where its credentials are (text before a `://` that is not a scheme, or a text with no scheme but with a `@`, `?` or `#`) leaves its whole entry out as `invalid`: it is never written as it is. The header of the file lists the entries and fields that were treated this way (`values_removed`), so you know what to supply again. The file never holds the `(hidden)` marker the web UI and the API show.

**Defaults are written.** An entry has all its fields, defaults included (an upstream's `weight`, `timeout_ms` and so on): the file says explicitly what the version that wrote it would do, and it pins those defaults. A later version may leave default values out of a newer format.

**Left out, and said so.** The header lists every entry that is not in the file, with its reason (`left_out`), and the command prints the counts:
- `file`: a config file defines the name, so it travels with the files. On a primary that was promoted from a replica, a row it stored under a name the cluster's earlier version defines counts as defined by files too: that entry was not "made here". The entries it inherited and never stored a row for are not rows at all, so nothing names them: its header says `inherited_left_out = true` and the command prints "entries inherited from the cluster version are not in this file". Export from a node that made those entries if you need them, or copy them by hand.
- `path`: it names a file on this machine (a list's `path`; an upstream's `tls_ca`, `tls_client_cert` or `tls_client_key`). A path means nothing on another install, and a file may not ask the install that reads it to read a path.
- `plugin`: an upstream that runs a program or uses a local socket (`exec://`, `unix://`), or a forwarded domain with such a server: these are defined in the config file only.
- `node_only`: it belongs to this node alone.
- `expired`: a quick rule or a mute whose end time has passed.
- `hidden`: a marker that hides a config file's entry on this install.
- `invalid`: the entry holds a value the file cannot carry: a control character in a local name's or a forwarded domain's text, an address in which the credentials cannot be told from the rest (see above; this includes an address whose host is empty or ends in a colon that is not part of an IPv6 address, and a program, socket or recursive-resolver address (`exec://`, `unix://`, `recursive://`) that has an `@` in it), or a rule's or mute's end time that is not a time.

**Where it runs.** On a standalone node or on the primary of a cluster, from the entries stored there. A replica refuses and says which node to ask: what a replica shows is the primary's, and it cannot tell which entries were made by hand. An agent token can read it only with `config:read` plus any other scope that gives the operator role (a `config:write:*` scope, an `ops:*` scope or `dhcp:push`; the cluster administration scopes give the administrator role), and with no group restriction: a token that has only `config:read` is refused, and so is a viewer's.

### Importing settings
The file `export-settings` wrote can be read back on another install (or on the same one after a clean start). An import is **a preview first, then one change**, and it **cannot be undone**: take a backup first (`wayline backup create`).

```sh
wayline backup create -o before-import.ttbk                 # first: an import has no undo
wayline ctl import-settings settings.toml                   # preview: says what it would add, changes nothing
wayline ctl import-settings settings.toml --apply          # shows the preview again, asks, then imports in ONE change
wayline ctl import-settings settings.toml --apply --yes    # the same without the question (for a script)
wayline ctl import-settings settings.toml --kind client --kind group   # only some kinds
```
Without `--apply` the command only checks the file against this node and prints what an import would do ("Nothing was changed"). With `--apply` it checks again and prints the same list. When you are at a terminal (standard input and standard error are both terminals) it then asks "Apply these changes? This cannot be undone: run `wayline backup create` first. [y/N]" and imports only on `y` or `yes`; anything else, an empty answer included, changes nothing. `--yes` skips the question. A script, a pipe, a CI job or a cron job (either stream is not a terminal) is never asked: it gets the list and the line "This cannot be undone: run `wayline backup create` first." and imports, as it did before the question existed. The import is made with the configuration version the check was made at: if anything changed on the node in between, nothing is stored and you preview again. The command needs an operator's or an administrator's API token (an agent's token is refused, see below) and reads a regular file of at most 2 MiB. It exits non-zero when an entry is refused or the node says no; a file with nothing new to add is not an error. The API call is `POST /api/v1/settings/import` (see [the API](running/web-ui-api-and-agents.md#changing-the-configuration-in-the-ui)).

**What happens to each entry.** The kinds are read in the order they depend on each other (upstreams, upstream groups, lists, schedules, groups, devices, local names, forwarded domains, quick rules, mutes), and each entry gets one of these:
- `add`: the name is new here and it passes the same checks as a change made in the web UI or the API (the same planners, unchanged), on top of what the entries before it add. An entry that refers to another one the file adds (a device in a group the file adds) works.
- `unchanged`: the same entry is already stored here (compared after names are normalised: case, a trailing dot, the order of match keys, and with every credential left out of both sides: the user part of an address, query values, fragments and header values, which the export never writes). Nothing is done, and a credential the file holds for it is not compared and not imported (the entry says so).
- `conflict`: an entry of that name exists and is not the same, or **a config file defines the name**, or, on a primary that was promoted from a replica, the cluster's earlier version defines it. **An import never replaces an entry**, whatever its origin (`stored`, `file`, `inherited` is shown), and there is no option that makes it. Change the entry by hand, or remove it first and import again.
- `refused`: it can't be imported. While any selected entry is refused, nothing is stored. The reasons: a path on this machine (a list's `path`, an upstream's `tls_ca`, `tls_client_cert` or `tls_client_key`: a path is **never imported, for anyone, an administrator included**: a file may not make the node that reads it read a path); a program or socket upstream or forwarded server (`exec://`, `unix://`, `args`); a list address that is not `http://` or `https://`; a rule that says who made it; a time that is not a time; and whatever the checks of its kind refuse (an unknown name it refers to, a value out of range). A file that names one entry twice, or has more than the limit below, is refused as a whole (`422`) before any entry is looked at.
- `needs_value`: the file was written with a user name, password, header value or query value taken out (its header lists them in `values_removed`) and the entry has none now. It is **not created**: the file cannot hold the credential, and an upstream that works only with it would be created broken. Put the credential into the entry (an address with its user part, a header value) and import again, or create the entry in the web UI.
- `left_out`: an expired quick rule or mute is not created.

**What an import does not read.** Only the ten kinds of the export are read, and each entry only as a new one: no file, no path and no program comes in through an import. A table that is not one of them is an unknown table and the whole file is refused: `[[dnsmasq_leases]]` is a node's own configuration (a path on that node's disk, node-local) and is never read from a settings file, so a file that holds one is refused before any entry is looked at, and the lease files the node has configured are not touched by an import. An import takes only what the file holds, and the export never writes a credential, so a file you did not edit brings none; one you put into the file yourself (an address with its user part, a header value) is stored with a new entry as you wrote it, and is never compared with, or written over, what an entry that is stored here holds. Mutes (`anomaly_mute`) are read only when you ask for them with `--kind anomaly_mute`, as in the export.

**References.** A reference that resolves to nothing once the import is done (a device in a group that is neither stored here, nor defined by a config file, nor in the file; an upstream that an upstream group names as a member or in its `backup`) makes that entry `refused`, with the reason: upstreams are read before upstream groups, so a group may come before the upstreams it names in the file, but a group asked for without the upstreams it names (`--kind upstream_group` alone) is refused when this node has none of them. A reference that resolves only to something a config file on this node defines stays `add`, with a warning that names it: the entry then relies on that file keeping the definition. An upstream group's `backup` list follows the same rules as in the web UI (every name an upstream, listed once, not also a member of the group, no `ecs = "client"` upstream): a group that breaks one is `refused` with that reason, and a group that differs from a stored one of its name only in its `backup` (another list, none, or the same names in another order) is a `conflict`, never replaced. A write of a group with `backup` warns when a node of the cluster is on an earlier version, as it does from the web UI: the warning is in the preview and in the answer to the apply.

**One change.** Every entry to add is stored in a single transaction with a single configuration version, then the node reloads once. It is all or nothing for what is stored. If the reload fails after the entries were stored (rare: disk or memory trouble), the node answers with an error that names the entries and says they are "saved but couldn't be applied": they apply at the next reload or restart. On a node whose configuration comes from Git (`config_source = "gitops"`) the answer also holds the TOML to add to Git, one block per entry, so the import survives the next sync.

**Limits.** A file has at most 500 entries of the kinds read (more is refused: split the file or read some kinds at a time), and checking one takes at most 20 seconds. The checking cost grows faster than linearly with the number of entries, because each entry is checked on top of the ones before it: for a file with many local names the 20 seconds, not the 500 entries, is the limit, and the answer says so (split the file, or read some kinds at a time). A node checks one import at a time (a second request gets `503` and `Retry-After`), a preview included. A cluster's replica refuses and names the primary, a cluster whose configuration authority is Git refuses (change the repository), and a node whose configuration is pinned by a rollout refuses to apply. Every applied import is audited as `settings.import` with the counts and the names by kind, never the file.

**Who can import.** An operator or an administrator, as a person. **No agent token can import**, whatever its scopes, and there is no MCP tool for it: moving settings between installs is for a person at a keyboard.

**Treat the file like a backup** (see above): an import brings its device names, MAC addresses and local names into the node it is read on. Delete the file when it has been used.

## Support package
When something goes wrong, the most useful thing to attach to an issue is a **support package**: one `.tar.gz` with what a maintainer needs to see, and nothing that identifies you. It holds build and platform facts; your settings without secrets; the cluster view and its timeline; health checks and listener checks; upstream state; list names and counts (no domains); a snapshot of the metrics; aggregate statistics; this node's recent log; and the newest [watchdog dump](#when-a-node-stops-answering-the-watchdog), if the node wrote one (without its log lines at the `strict` level). Nothing is uploaded: you make it, look it over, and attach it yourself.

**Making one**
- In the web UI: **Settings → System → Support package** (admins). **Preview what it holds** lists every file with its size and what would be replaced; **Make the package** downloads it.
- From a shell: `wayline support-package` (it asks the running node, with an admin's API token in `WAYLINE_TOKEN` or `--token-file`). Add `--list` to see what it would hold and write nothing.
- With no token, or with `--offline`, it is made from the configuration files and the log files instead, without asking a running node: use that when the node won't start. It has no live state (no cluster, health, upstreams, or metrics), and says so.
- Over the API: `POST /api/v1/system/support-package` with `{"level": "strict"}` (admin; `?dryRun=true` answers with the manifest only; `"cluster": true` for every node's part). It isn't an MCP tool and no agent scope covers it.

```sh
wayline support-package                               # strict (the default): ./wayline-support-<node>-<time>.tar.gz
wayline support-package --level standard --query-sample 200 --reveal pi
wayline support-package --keep-map map.txt            # also write what each pseudonym stands for (keep it private)
wayline support-package --offline -c /etc/wayline/wayline.toml
wayline support-package --cluster                     # every node's part, in one package
```

**A package for the whole cluster** (`--cluster`, or "Every node in the cluster" on the page)
- The node you ask makes a key for this one package and sends it to every reachable node over the cluster's own authenticated connection (it is never stored). **Each node makes and redacts its own part**, so no real name or address crosses the network, and sends it back compressed. The package holds `nodes/<node>/` for each, laid out like a package from that one node, and a `MANIFEST.json` that lists every node and whether it answered.
- A device, group, or host has **the same pseudonym on every node** (`device-a3f9c2e1`: a few bytes of a keyed hash, so the nodes agree without comparing notes), and addresses are permuted the same way everywhere. A single-node package numbers its names instead (`device-3`).
- A node that doesn't answer in 45 seconds, is older than this feature, is busy making another package, or has no open connection is listed as missing, with a fixed reason; the rest of the package is complete. Ephemeral members (pods that come and go) are asked like the others but can't ask.
- The 20 MiB cap is shared: each node's part gets an equal share, the largest files are cut first, and a part is also cut to fit what the cluster connection carries (about a mebibyte compressed). The manifest says what was cut.
- Not with `--keep-map` (there is no map: the names never leave their nodes), and not with `--offline`.

**Levels** (`--level`, or the choice on the page)
| Level | What it does |
|---|---|
| `strict` (default) | IP and MAC addresses, host, device, client, group, node, pod and namespace names, e-mail addresses, URL hosts, and home paths become pseudonyms (`device-1`, `group-2`, `10.4.7.9`). No query names, no local zone contents, no free text; the log has warnings and errors only. |
| `standard` | As strict, plus the log's INFO lines, top lists with pseudonymized names, and (with `--query-sample N`, up to 1,000) a sample of recent queries with their names pseudonymized. |
| `none` | Real values. Secrets are still removed. Read it before you share it. |

In every level **secrets are removed**: passwords and hashes, API and session tokens, two-factor secrets, OIDC client secrets, private keys, the bootstrap secret, and credentials in URLs. A setting that holds a secret (an OIDC `client_secret`, an upstream's extra headers) is dropped, a `*_file` setting keeps its path and never the file's content, and a setting nobody classified is dropped and named in the manifest. `--reveal NAME` (repeat for several) keeps one name readable.

**Pseudonyms** are the same inside one package (`device-3` is one device in every file) and can't be turned back into the real value from the package. They keep what triage needs: two addresses on one /24 (or /64) stay on one, a private address stays private and a public one stays public, loopback, link-local and the well-known public resolvers (1.1.1.1, 8.8.8.8, 9.9.9.9, ...) stay as they are, and a MAC keeps its maker (its first three bytes) unless it is a randomized one. A public domain name keeps its last label (`site-4.com`); URL paths keep their words (`/dns-query`) and lose anything with a digit or a capital. `--keep-map FILE` writes the pseudonym map (`pseudonym<TAB>real value`) to a file only you hold; in the web UI **Let me download the key to the pseudonyms** keeps it in the node's memory for one download within ten minutes (never on disk). It has your real names: don't attach it.

**What's inside**
- `MANIFEST.json` lists every file, which part wrote it, whether it is whole (`ok`, `truncated`, or `missing`, with the reason), and how many values of each kind were replaced or removed (counts, never the values); `README.txt` says what the level means.
- A part that is slow or fails (each has five seconds; the whole run, 30) is marked `missing` and the rest is complete. The package is at most 20 MiB: over that, the largest files are cut first (the newest log lines are kept). It runs on a worker thread and never touches the query path.
- Free text (log lines, error messages) is redacted by pattern: the names and secrets your settings hold are replaced wherever they appear, then addresses, MACs, e-mail addresses, URLs, host names, home paths, PEM blocks and long token-looking strings are caught by shape. That is best effort, not a guarantee: look it over.

**The log.** No platform lets a process read its own stderr back (a systemd unit has no journal access, a container's log is outside it, the Helm chart's root file system is read-only), so Wayline keeps its own small log: the last 2,000 lines at INFO and above in memory from the first line it logs, whatever `WAYLINE_LOG` says, and two rotating files of about 1 MiB under `<data_dir>/logs/` (directory `0750`, files `0640`), so lines from before a restart reach the package. About 21 KB a day on a quiet node. The files are **not** redacted (they hold client addresses): the package redacts when it is made. `[support] persist_logs = false` keeps only the in-memory lines (read at start); a read-only data directory does the same on its own and the manifest says so. Writing the log never blocks DNS: a full queue drops the line and counts it.

**Who can, and the record.** Admins only. Each package is recorded in the audit log as `support.package` (the level and counts, never the content) and each map download as `support.package.map`. One package at a time per node (a second request gets 409).

## When a node stops answering (the watchdog)
Rarely, a process can hang with its service still `active`: DNS, the web UI, the metrics and the cluster port all go quiet and nothing exits, so nothing restarts it. A **watchdog** looks for that. A thread of its own, outside the runtime that serves everything, makes two checks every 5 seconds: the runtime can run a task, and this node's own first UDP listener answers a question (`probe.wayline.invalid`, the name the listener checks use; it is answered without asking an upstream and kept out of the query log and analytics). When a check hasn't passed for `stall_secs` (60 by default), the node is called stuck. The watchdog then writes a **dump** and, by default, ends the process with exit status 70 so its supervisor starts it again: systemd (`Restart=on-failure`, which the unit has), Docker or Podman Compose (`restart: unless-stopped`), or Kubernetes (a container restarts). A node started by hand in a terminal just exits. With `unless-stopped`, Docker doesn't start a container again once it has marked it as manually stopped, and a reload signaled through Docker sets that mark: see [Reload in Docker](#reload-in-docker).

```toml
[watchdog]                  # restart-only; each node has its own
enabled = true
stall_secs = 60             # 20 to 600
action = "restart"          # "dump": write the dump and keep running
max_restarts_per_hour = 6   # past it, no restart: the dump and the log say so; 0 never restarts
```

It watches only whether the node answers. A node that is slow, or busy for a few seconds, still passes; one that is stuck never does. A restart is limited to `max_restarts_per_hour` (counted from `<data_dir>/watchdog/restarts`), so a false alarm can't become an endless loop.

Know its limits. Past `max_restarts_per_hour` (6) restarts in an hour, a node that is still stuck stays stuck: it is not restarted again, and the watchdog says so. The dump's first line reads `Wayline watchdog dump: restart cap reached; not restarting`, the log gets one error line with the words `restart cap reached; not restarting` (again every hour while the node stays stuck, with no new dump) and one line when the node answers again by itself, and `wayline_watchdog_restart_cap_reached_total` counts these stalls since the process started (it starts again at 0 when the node restarts, so the log and the dump are the record, not the counter). A stuck runtime can't answer a scrape, so the counter shows after the node recovers, or while only its UDP listener is stuck; otherwise alert on the node's scrape failing, and read the log and the newest dump. A partial stall, where one worker of several is blocked and the others still run tasks, isn't seen, because the runtime check still passes. And recovery takes about a minute (`stall_secs` plus the restart), during which TCP, DoT, DoH, DoQ and every query the cache can't answer go unanswered. It is the backstop for a hang nobody has found yet. One cause is closed: a cluster read, such as a replica's read of its primary, can no longer wait on a stuck runtime for ever; it gives up at its deadline (ADR-174).

**The dump** is `<data_dir>/watchdog/hang-<UTC time>.txt` (directory `0750`, files `0640`, the newest five kept). It says which check failed and for how long, the build, the uptime, memory and load, every thread (its name, state, what the kernel has it waiting on, its CPU time), **each thread's stack as raw addresses**, the executable's mappings, and the last 200 lines of the log (see Support package). It holds no client data and no settings. A support package includes the newest dump. The log says at start when the previous run ended by the watchdog, and `wayline_watchdog_last_action_timestamp_seconds` holds the time.

**Reading the stacks.** The release binary is stripped, so the dump has addresses, not names. Every release and edge build publishes the matching debug file next to the binary, `wayline-<arch>-linux.debug.zst` (`x86_64`, `aarch64`, or `armv7`), covered by the signed `SHA256SUMS`. Take the one from the same release or edge build as `wayline --version` shows, then:

```sh
zstd -d wayline-x86_64-linux.debug.zst -o wayline.debug
addr2line -e wayline.debug -f -C -i 0x4a1b2c3 0x4a1b2d4      # function and file:line for each address
```
The addresses are the ones in the dump, as they are in a static (non-relocated) binary; if the mappings show the binary loaded at a base other than `00400000`, subtract that base first. The first frame of each thread is the call it is stuck in, and the next ones are who called it. A thread that shows "no answer" couldn't run the handler at all, which means it is stuck inside the kernel. Attach the dump (or the support package) to an issue.

**Metrics:** `wayline_watchdog_enabled`, `wayline_watchdog_check_age_seconds{check="runtime"|"listener"}` (seconds since each check last passed: near `stall_secs` means the node is about to be called stuck), `wayline_watchdog_last_action_timestamp_seconds`, and `wayline_watchdog_restart_cap_reached_total` (stalls that found the restart limit used up).

<!-- stubs:begin Kubernetes (Helm) -->
## Kubernetes (Helm)
Moved to [Running on Kubernetes](running/kubernetes.md#kubernetes-helm).

### Scaling in Kubernetes
Moved to [Running on Kubernetes](running/kubernetes.md#scaling-in-kubernetes).

### Kubernetes workloads as devices
Moved to [Running on Kubernetes](running/kubernetes.md#kubernetes-workloads-as-devices).
<!-- stubs:end Kubernetes (Helm) -->

## Seeing real client IPs
Per-device statistics, groups, and rules need each query's real sender. Wayline checks this continuously: when more than 90% of the last 10 minutes' queries (at least 100) came from 3 or fewer *infrastructure* addresses, the UI shows a "Client IPs appear masked" banner, `GET /api/v1/system/info` includes `clientIpsMasked` with the evidence, the metric `wayline_client_ips_masked` is 1, and the log says so once.

Infrastructure addresses are loopback, this host's default gateways (a Docker bridge or a Kubernetes pod's gateway; on the LAN, a router), the node addresses the Helm chart passes in `WAYLINE_NODE_IPS`, and any networks in `[clients] infrastructure`:
```toml
[clients]
infrastructure = ["10.42.0.0/16"]   # e.g. your cluster's pod network
```
Common causes and fixes:
- **Kubernetes, `externalTrafficPolicy: Cluster`**: the node rewrites the sender. Use `Local` (the chart's default) or `hostNetwork: true`.
- **Docker with a userland proxy** (IPv6 or `127.0.0.1` port publishing): run with `network_mode: host`, or publish on the LAN address.
- **A router that forwards DNS** (its own resolver points at Wayline and clients use the router): hand out Wayline's address in DHCP instead. If you can't, enable the router's EDNS MAC option (dnsmasq `add-mac`) and list the router in `[clients] trust_edns_mac_from` so devices are recognized by MAC.
- **CoreDNS or another forwarder that can send ECS**: let its clients ask Wayline directly. If they can't, have it send each client's whole address and list it in `[clients] trust_edns_ecs_from` ([conditions](#groups-and-devices)).

## Upstream presets
Instead of looking up addresses, start from a preset:
```sh
wayline presets list                                   # Cloudflare, Google, Quad9, AdGuard, Mullvad, Control D, NextDNS, AliDNS, DNSPod, ...
wayline presets show quad9 --proto tls,https --group default >> wayline.toml
wayline presets show nextdns --param profile=abc123    # templated presets need your account ID
```
`show` prints explicit `[[upstream]]` entries plus a `fastest` group. Your config always lists exactly what's used and never depends on the catalog, which only helps you write it. The catalog covers every Pi-hole preset plus the common encrypted resolvers; a nightly job checks that every entry still answers. That includes the DoQ (`quic://`) endpoints.

`alidns` (AliDNS, Alibaba Cloud) and `dnspod` (DNSPod Public DNS, Tencent) are free public recursive services. No filtering is documented for either, and the `FILTERS` column of `presets list` reads `none`. `alidns` lists the plain DNS addresses its provider documents for the free service, IPv4 and IPv6, and no encrypted endpoint: queries sent to it are not encrypted, and `wayline presets show alidns --proto tls,https` ends with the error `no usable endpoints for the chosen options` instead of printing plain DNS entries. `dnspod` adds DNS over TLS (`dot.pub`) and DNS over HTTPS (`doh.pub`), and its documentation places its first-level cache nodes in mainland China. `wayline presets show dnspod` without `--proto` puts the plain UDP addresses in the group next to those two; `--proto tls,https` gives only the two encrypted endpoints. Both are free services with limits and no availability commitment: AliDNS limits concurrent requests per source address and per resolver node, and DNSPod limits a single domain to 20 queries per second. A busy network can meet those limits, so give the group a second provider (`strategy = "fastest"` or `"failover"`). The `DNSSEC` and `ECS` columns of `presets list` follow what each provider documents: AliDNS states neither, DNSPod states ECS only.

A group's `strategy` decides which members a query goes to:
- `failover`: the first healthy member, in the order of `members`.
- `round_robin`: each healthy member in turn.
- `weighted`: in turn, in proportion to each upstream's `weight`.
- `fastest`: the healthy member with the lowest recent response time, plus another one for 5% of queries so its time stays current.
- `parallel`: the `parallel_fanout` healthy members with the lowest response time at once (2 by default; between 2 and the number of members), and the first good answer wins. The rest start later, like hedges: each after about 3 × the last started member's usual time + 10 ms (at least 20 ms; 100 ms for a member that hasn't been measured yet, and never more than its attempt timeout), or as soon as an attempt fails. To ask every member at once, set `parallel_fanout` to the number of members.

With every strategy, a member that is slow to answer is hedged: the next one is asked as well, and the first good answer wins (see [How a query is answered](#how-a-query-is-answered)). That holds for `failover` too: when the first member has not answered after its hedge delay (about 3 × its usual response time + 10 ms, never under 20 ms and never more than its attempt timeout; 100 ms for a member that hasn't been measured yet), the second is asked as well, so it sees that name even though the first member is healthy. Any answer other than NOERROR or NXDOMAIN (SERVFAIL, REFUSED, FORMERR, ...) from a member also sends the query on to the next one at once. There is no setting to turn either off.

### Backup upstreams
A group's `backup` lists upstreams that are asked only while no regular member of the group has a closed circuit breaker:
```toml
[[upstream_group]]
name = "default"
members = ["home-recursive"]
backup  = ["quad9-dot", "cloudflare-dot"]   # in the order they are asked
```
No backup gets a name while a regular member's breaker is closed (decided when the query starts): not as a hedge behind a slow member, not after a SERVFAIL or a timeout, not for a name the member can't resolve, not for a second opinion, not for the DNSSEC retry at another member, and `parallel` never races one. A name the members can't resolve gets the answer the members give. When every member is benched (its breaker is open or half-open), the backups are asked in the order listed; the strategy applies to the members only. When every member and every backup is benched, all of them are asked at once, a benched backup too, so a group always tries everything it has before it gives up. The group goes back to its members when a health check, or a query's probe, closes a member's breaker. A query's attempt order is built once, when it starts: one that started while every member was benched can still reach a backup, by a hedge or a probe up to its 2 s budget later, after a member's breaker has closed meanwhile.
- **What it costs.** A backup isn't asked until a member's breaker opens, and what opens it depends on how the member fails. A member that stops answering is benched by three timeouts or transport failures in a row (a connection or TLS error, an answer that doesn't match the query or doesn't parse), and each of those queries can wait for its 2 s. A member that is up and answers with error codes (SERVFAIL, REFUSED, FORMERR, NOTIMP, ..., or a `recursive://` member's lookup that fails after some server replied) isn't counted by that rule: those answers count only toward "more than half of its last 50 attempts, once at least 10 are recorded". That takes ten of them when its window holds no earlier successes (the window starts empty whenever a breaker opens or closes), and 26 in a row when its last 50 attempts were all good; the clients get those answers meanwhile, and no backup is asked. Where the second resolver has to answer at once, make it a member. A member that answers its health check but fails real names is benched, closed again by the check after its backoff (10 s, doubling up to 5 minutes) and benched again, by three timeouts or transport failures in a row or, for error codes, by the "more than half" rule: the group runs on its backup for about the backoff each time. A client can do that too: one that keeps sending names a member times out on (three one after another, with the member answering nothing else in those three windows) benches even a healthy member, and its group then runs on the backup until a health check closes the member again. `wayline_upstream_group_on_backup{group}` and `wayline_upstream_group_backup_answers_total{group}` show it, and the Health reason `group_on_backup` says which group runs on which backup.
- **What a backup sees.** Its health checks are the same as any upstream's: `. NS` to the root (a stub zone's SOA), about once a minute while it is idle, and no client name. It learns this node's address from them.
- **Rules.** Every name must be an upstream, listed once, and not a member of the same group; an upstream with `node_only = true` can be a backup only of a `node_only` group; an upstream with `ecs = "client"` can't be a backup. An upstream may be a backup of several groups and a member of others. Deleting an upstream takes it out of the groups' `backup`; a backup is never promoted to a member.
- **To another install.** [Exporting settings](#exporting-settings) writes a group with its `backup`, in order, and [importing](#importing-settings) checks it by the rules above.
- **In a cluster.** Set `backup` only after every node runs a version that has it: a node on an earlier version refuses the shared configuration that carries it, keeps serving its last version, and takes none of the changes made after it (the Cluster page shows it behind), and it refuses its own file with the key at start-up. A write that sets it through the web UI, the API, an agent's plan or an [import of a settings file](#importing-settings) warns about the nodes on an earlier version; a change made in a file, in Git or in Helm values gets no warning.
- **Going back to an earlier version.** Remove `backup` from every group, and let the change replicate, before a node is rolled back. An earlier version doesn't know the key, so it can't read what still carries it:
  - A group made in the web UI or the API that carries `backup` is skipped, with a warning in the log. If it changed a group of the files, that group is the files' again; if it exists only as a stored entry (for example `default`), it is gone, and a query that no route matches is then refused.
  - A stored client group or route that names a skipped group the files don't define makes everything made in the web UI or the API invalid. The node then runs on its configuration files only, answers from them, and ignores all of what was made in the UI or the API until that is fixed (it logs `ignoring config made in the UI until this is fixed; using the config files only`).
  - A node that starts on an earlier version while the cluster version it last applied carries `backup` can't use that version (it logs `cluster configuration seq N unusable`) and runs on its own configuration instead of the cluster's.

## Encrypted DNS for your devices (DoT, DoH, and DoQ)
Phones, laptops, and browsers can reach Wayline over DNS over TLS (Android's "Private DNS", RFC 7858), DNS over HTTPS (browsers, iOS and macOS profiles, RFC 8484), or DNS over QUIC (RFC 9250; AdGuard and other apps, some routers), so nobody on the network path can read or change their lookups:
```toml
[[listen]]
proto = "dot"
addr = "0.0.0.0:853"
tls = { cert = "/etc/wayline/tls.crt", key = "/etc/wayline/tls.key" }

[[listen]]
proto = "doh"
addr = "0.0.0.0:443"
path = "/dns-query"                     # default; /dns-query/<client-id> also works
tls = { cert = "/etc/wayline/tls.crt", key = "/etc/wayline/tls.key" }

[[listen]]
proto = "doq"
addr = "0.0.0.0:853"                    # UDP 853 (DoT uses TCP 853: both fit)
tls = { cert = "/etc/wayline/tls.crt", key = "/etc/wayline/tls.key" }

[[listen]]
proto = "doh3"                          # DoH over HTTP/3: UDP 443 next to the TCP one
addr = "0.0.0.0:443"
tls = { cert = "/etc/wayline/tls.crt", key = "/etc/wayline/tls.key" }
```
- **Certificate:** a PEM chain (leaf first) and key, valid for the name devices use, e.g. `dns.example.com` from Let's Encrypt (DNS-01 works for internal names). Both files are re-read within 10 seconds of changing, so renewals (certbot, cert-manager) need no restart; a broken renewal keeps the old certificate and logs a warning.
- **Post-quantum key exchange:** every encrypted listener (DoT, DoH over HTTP/2 and HTTP/3, DoQ) and the API's HTTPS port offer the hybrid X25519MLKEM768 key exchange (classic X25519 combined with ML-KEM-768) first. For clients that offer the hybrid group (TLS 1.3), a recording of the traffic is not expected to be recoverable later by a quantum computer (certificates and their signatures are unchanged). A client that supports it uses it; any other client is served with the first classic group of its own list that the listener has (X25519, P-256 or P-384), in the same handshake and with no retry for a client that sends a key share for its first group, as clients do. TLS 1.2 clients are unaffected. The hybrid ClientHello is about 1.2 KiB larger, so it may no longer fit one packet: a middlebox that drops a ClientHello it can't reassemble breaks the handshake for clients that offer it, and is the thing to update or exempt. When the middlebox can't be changed, `[node] post_quantum_key_exchange = false` takes every ML-KEM group out of every TLS and QUIC handshake of the node (these listeners, the API's HTTPS port, the cluster channel, and everything the node dials, `wayline self-update` included; four short commands that talk to something else keep the built-in default, hybrid on: the setting is described under *Encrypted upstreams* below). The log then says so once at start-up, and not otherwise.
- **DoH** speaks HTTP/2 and HTTP/1.1, `GET ?dns=` and `POST application/dns-message`, and answers with `Cache-Control: max-age` set to the answer's smallest TTL. DoT uses ALPN `dot` with RFC 7766 pipelining, like plain TCP. With a `doh3` listener, DoH also speaks HTTP/3 (ALPN `h3`, the same paths and client IDs), and HTTP/2 answers carry `Alt-Svc: h3=":443"` so browsers and apps that support it switch. DoQ uses ALPN `doq`: each query has its own QUIC stream, so a slow answer never holds up the others, and a connection with no query open closes after about 30 s (even if it answers PINGs). 0-RTT is off (an early query could be replayed).
- **Devices identify themselves:** with a wildcard certificate (`dns.example.com` and `*.dns.example.com`), a device configured with `kids-tablet.dns.example.com` (Android Private DNS, DoT, DoH, or DoQ) or the URL `https://dns.example.com/dns-query/kids-tablet` gets the client ID `kids-tablet`, which `[[client]] match = ["id:kids-tablet"]` recognizes wherever the device is, even on mobile data. The path wins over the name.
- **Behind a load balancer:** `proxy_protocol = true` on a `tcp`, `dot`, or `doh` listener makes it read the client's address from a PROXY protocol v2 header (HAProxy, Traefik, AWS NLB, ...). Every connection must then start with one, so only enable it when the balancer sends it, and don't let clients reach the listener directly. `LOCAL` connections (the balancer's health checks) keep the socket address, and so do headers whose address family is `AF_UNSPEC` or `AF_UNIX` (no client address). Those connections are counted in `wayline_proxy_protocol_no_address_total{kind="local"|"unspec"|"unix"}`. When the socket address is loopback (a proxy on the same host), the log also says so, at most once a minute per listener (at info for `AF_UNSPEC` and `AF_UNIX`; for `LOCAL`, the health checks, at debug). Such a connection keeps the socket address, and the settings for that address apply. A `doh` listener with `trusted_proxies` refuses such headers instead (below).
- **Behind a reverse proxy** (Caddy, nginx, Traefik, HAProxy) in front of a `doh` listener: list the proxies in `trusted_proxies`, and the listener takes each client's address from them, from the PROXY header or from `X-Forwarded-For`; on the same host, `plain_http = true` also accepts loopback or a `unix:` socket without a second TLS hop. See [Behind a reverse proxy](#behind-a-reverse-proxy).
- **Slow and silent clients:** on `tcp` and `dot` listeners a connection that sends nothing for the idle timeout (10 s) is closed, and so is one whose client stops reading answers, so a stalled client can't hold one of the 1,024 connection slots. A query longer than 4,096 bytes (the UDP receive buffer's size; real queries are a few dozen bytes) closes the connection. Closures are counted in `wayline_tcp_idle_closed_total` and `wayline_tcp_stalled_closed_total`. On `doh` listeners (HTTP/2 and HTTP/1.1) a POST has 10 s to send its whole body, or it is answered 408 (Request Timeout) and the connection's other requests go on (on HTTP/1.1 the connection then closes). An answer has 10 s to find room for each next part of it (up to 16 KiB) to be handed to the connection. An HTTP/2 connection with no open request (a request is open from its headers until the last part of its answer is handed over) closes after 30 s even if it answers every PING; an HTTP/1.1 one closes after 10 s without a request. When an answer's next part waits past 10 s, or an HTTP/2 connection has had no open request for 30 s, the listener sends GOAWAY, gives the connection's other requests 10 s to finish, and closes it (ADR-215). Those closures are counted in `wayline_doh_stalled_closed_total` and `wayline_doh_idle_closed_total` (HTTP/1.1's 10 s idle close isn't), and a 408 in `wayline_doh_bad_requests_total`. On `doq` and `doh3` listeners a connection holds one of the `max_connections` places only once its handshake is done: until then it is one of at most 128 unfinished handshakes (one more is refused and counted with the connections refused at the cap; an address that is not yet validated is first asked for a Retry, below, and is refused only when it comes back to a pool that is still full), and a handshake that takes longer than 10 s is given up (counted in `wayline_doq_handshake_timeouts_total` on `doq` and in `wayline_tls_handshake_failures_total` on `doh3`). While at least half of those places are in use, a connection from an address the listener has not validated is first answered with a QUIC Retry (one more round trip, counted in `wayline_doq_retries_total` and `wayline_doh_retries_total`) and takes a place only when it comes back with the token (every new connection, while the places are busy); below half there is no Retry. A connection that finds no `max_connections` place after its handshake, or no place for its address, is closed with the excessive-load code (DoQ 0x4, HTTP/3 0x107). An established connection with no query or request open is closed, however many PINGs it answers, at an idle check (one per 30 s): normally about 30 s after its last query or request was opened. A query or request that is open at a check gives the connection another 30 s, so it can stay up for up to about 60 s after its last one ended, and a slow one that ended just before a check can be followed by a close at that check (counted in `wayline_doq_idle_closed_total` on `doq` and in `wayline_doh_idle_closed_total` on `doh3`). On `doq`, a stream whose query has not arrived in full after 30 s closes its connection (a protocol error), and an answer the client does not take within 30 s has its stream reset. A `doh3` request has the `doh` deadlines: 10 s for its headers, 10 s for the rest of a POST body (else 408), and 10 s for each next part of an answer (up to 16 KiB) to be taken. Its header list is at most 16 KiB (a request with more gets 431), but the HTTP/3 library reads a header block to its end before it checks that, so what bounds a header block is the 10 s, not its size. A request stream that the client resets before its body ends is not resolved: it is answered 400 and its stream is stopped (ADR-259).
- **Connection limits, per listener** (`tcp`, `dot`, `doh`, `doh3`, `doq`): `max_connections` (default 1,024) is how many connections it holds open at once, and `max_connections_per_address` (default 32, `0` = no limit) is how many one client address may hold, so a single host can't take every slot. An IPv6 client counts per /64, and with `proxy_protocol = true` the client's address is the one in the PROXY header. Connections over a limit are refused (counted in `wayline_tcp_rejected_per_address_total`, `wayline_doh_rejected_per_address_total`, `wayline_doq_rejected_per_address_total`, next to the `*_rejected_total` counters for the overall limit). **Behind a load balancer that hides client addresses** (no PROXY protocol, source NAT, or Kubernetes `externalTrafficPolicy: Cluster`), every client looks like the balancer, so raise `max_connections_per_address` or set it to `0`. Changing a limit restarts that listener (open connections finish first; a `doh` listener's get up to 10 s). A `doh` listener sets its main HTTP/2 limits itself rather than leaving them to its HTTP library, and they aren't keys: up to 200 queries at once on one connection, request headers up to 16 KiB (a request with more gets 431), and a connection is closed when it has more than 20 requests at once that it cancelled before they were read, or by the 1,025th of its requests that the listener has to refuse or reset (malformed ones, or ones over the 200 limit; a 431 doesn't count) (ADR-212).
  ```toml
  [[listen]]
  proto = "dot"
  addr = "0.0.0.0:853"
  tls = { cert = "/etc/wayline/tls.crt", key = "/etc/wayline/tls.key" }
  max_connections = 2048
  max_connections_per_address = 64
  ```
- Metrics: queries are counted per transport (`wayline_queries_total{proto="dot"|"doh"|"doq"}`), plus `wayline_doq_connections_total`, `wayline_doq_rejected_total` and `wayline_doh_rejected_total` (connections refused at the 1,024 cap, which `doq` and `doh3` enforce like `tcp`, `dot`, and `doh`), `wayline_doq_protocol_errors_total`, `wayline_doq_handshake_timeouts_total`, `wayline_doq_idle_closed_total`, `wayline_doq_retries_total`, `wayline_doh_retries_total`, `wayline_doh_requests_total`, `wayline_doh_bad_requests_total`, `wayline_doh_stalled_closed_total` and `wayline_doh_idle_closed_total` (slow and silent clients, above), `wayline_tls_handshake_failures_total`, `wayline_proxy_protocol_rejected_total`, `wayline_proxy_protocol_no_address_total{kind}`, and `wayline_doh_forwarded_refused_total` (behind a reverse proxy, below).
- In Kubernetes, enable `encrypted.dot` / `encrypted.doh` (plus `encrypted.doh.http3`) / `encrypted.doq` in the chart with a certificate from an existing Secret or cert-manager (`encrypted.tls.certManager`); the ports join the DNS LoadBalancer, so client addresses survive (`externalTrafficPolicy: Local`).

### Behind a reverse proxy
A reverse proxy in front of a `doh` listener (to share port 443 with other sites, to handle certificates, or to rewrite the path) makes every query look like it comes from the proxy: one client for the access list, the rate limit, groups and device statistics. Configure the listener to take each client's address from the proxy (ADR-194, GitHub issue #91). Across a network, the listener keeps its TLS (the proxy re-encrypts to it); on the same host, `plain_http = true` skips the second TLS hop over loopback or a Unix domain socket.

**A proxy on the same host, plain HTTP over a Unix socket or loopback** (Caddy, nginx, HAProxy — no second TLS hop):
```toml
# Caddy on the same host with PROXY protocol v2 over a Unix socket (preferred: file mode limits who connects)
[[listen]]
proto = "doh"
addr = "unix:/run/wayline/doh.sock"
plain_http = true
proxy_protocol = true
unix_mode = "0660"                                    # default; set after bind and before listen
```
With Caddy: `reverse_proxy /dns-query* unix//run/wayline/doh.sock { transport http { proxy_protocol v2 } }`. Or on loopback: `addr = "127.0.0.1:8053"` with `reverse_proxy /dns-query* 127.0.0.1:8053 { transport http { proxy_protocol v2 } }`. For nginx on the same host using `X-Forwarded-For`:
```toml
[[listen]]
proto = "doh"
addr = "127.0.0.1:8053"
plain_http = true
x_forwarded_for = true
trusted_proxies = ["127.0.0.1/32"]
max_connections_per_address = 0
```
With `plain_http = true`:
- Allowed only on loopback (`127.0.0.0/8`, `::1`) or an absolute `unix:` socket path (`config check` refuses any network-reachable address, relative `unix:` paths, or combining `plain_http` with `tls`).
- Requires `proxy_protocol = true` or `x_forwarded_for = true` (never neither, never both). On a Unix socket with `x_forwarded_for`, `trusted_proxies` is optional (it only skips intermediate hops).
- Speaks HTTP/1.1 only (no h2c, no upgrade). With `proxy_protocol = true`, each connection serves one request so a proxy's connection pool can never mix clients.
- On a Unix socket, `unix_mode` (default `0660`) is set after `bind` and before `listen`; an existing path is replaced only if it is a stale socket with no listener (a regular file, symlink, directory, or live socket is a bind error), and the socket file is removed on shutdown. `0666` (or any world-writable mode) is warned about. On loopback, any local process on the host can connect like the proxy — prefer a Unix socket with group permissions (`SupplementaryGroups=` in systemd, or a shared group in Compose).

**A proxy that sends `X-Forwarded-For`** (nginx, Caddy, Traefik, HAProxy, on this host or on other machines, over TLS):
```toml
[[listen]]
proto = "doh"
addr = "0.0.0.0:443"
tls = { cert = "/etc/wayline/tls.crt", key = "/etc/wayline/tls.key" }
x_forwarded_for = true
trusted_proxies = ["10.0.5.20/32", "10.0.5.21/32"]   # the proxies' own addresses
max_connections_per_address = 0                       # every connection is a proxy's
```
The client is the rightmost `X-Forwarded-For` entry that isn't one of the listed proxies, as for the web UI's `[api] trusted_proxies`; proxies in front of proxies work when each is listed. `X-Real-IP` and `Forwarded` are not read. The proxy must append the address it sees, not pass on what the client sent: in nginx, `proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;`, never `$http_x_forwarded_for`.

**A proxy or balancer that sends a PROXY protocol v2 header over TLS** (TLS passed through, or re-encrypted as Caddy's `reverse_proxy https://127.0.0.1:8443` with `transport http { proxy_protocol v2 }` does): keep `proxy_protocol = true` and add `trusted_proxies`, so that only that proxy connects:
```toml
[[listen]]
proto = "doh"
addr = "127.0.0.1:8443"
tls = { cert = "/etc/wayline/tls.crt", key = "/etc/wayline/tls.key" }
proxy_protocol = true
trusted_proxies = ["127.0.0.1/32"]
```
On a TLS listener, a proxy that sends PROXY headers on pooled connections must keep a connection per client (Caddy does), since the header names the connection's client. `X-Forwarded-For` names each request, so pooling and HTTP/2 are fine there.

What changes once `plain_http`, `trusted_proxies`, or `x_forwarded_for` is set:
- **Only the listed proxies connect** (on TCP listeners with `trusted_proxies`). A connection from any other address is closed at once, before anything is read. On a Unix socket, the socket file's mode controls who connects.
- **Nothing is answered without a client's address.** A PROXY header that is `LOCAL` or carries no address, an `X-Forwarded-For` that is missing or unreadable where the client should be (a port, brackets or a word such as `unknown` in that entry, only listed proxies, more than 16 entries), and an unspecified or loopback client (`0.0.0.0`, `::`, `127.0.0.0/8`, `::1`) are refused: the connection is closed, or the request gets `403` (on HTTP/1.1 its connection is closed; an HTTP/2 connection, which carries the proxy's other clients, stays). So a device on the proxy's own host can't use DoH through the proxy (it can use the local listeners), and a health check that sends `LOCAL` or asks the DoH path fails: point the proxy's health check at a TCP connect, or at the web UI's `/livez`.
- **The real client is the client everywhere:** `[access] allowed_networks`, the rate limit, groups and devices, the query log, analytics and dnstap. Clients outside your allowed networks are refused (EDE 18), where before they shared the proxy's address.
- **List only your proxies, never a whole network:** each listed address can name any client, so it chooses whose policy and rate budget a request uses. `config check` refuses a prefix of 0 (`0.0.0.0/0`) and warns about a network wider than one address, about an address a loopback listener can never see, and about `max_connections_per_address` left at 32 with `x_forwarded_for` on TCP (every connection is a proxy's; raise it or set 0).
- **Behind `plain_http` or `x_forwarded_for`** the listener sends no `Alt-Svc` (clients reach the proxy, not this node), takes client IDs from the URL path only (no SNI client IDs), and isn't probed: add the proxy's public URL to `[probe] targets` instead, which tests the whole path. `https://dns.example.com/dns-query/kids-tablet` still identifies the device through a proxy that keeps the path.
- **Refusals** are counted in `wayline_doh_forwarded_refused_total{reason="unlisted_peer"|"no_client_address"}` and logged at most once a minute per listener and reason, without the header's contents. The line carries the same `reason`, and a `no_client_address` line also its `kind`: `xff_missing`, `xff_unusable` (the entry that counts isn't a bare address: make the proxy write bare addresses), `xff_only_proxies`, `xff_too_many_entries`, `xff_not_a_client` (unspecified or loopback), or for a PROXY header `proxy_local`, `proxy_unspec`, `proxy_unix`, `proxy_not_a_client`. The line names the kind of the first refusal in that minute; the counter counts them all. A refused PROXY header is not counted in `wayline_proxy_protocol_no_address_total`, which counts only the connections that keep the socket address. The Grafana dashboard shows `wayline_doh_forwarded_refused_total` and `wayline_proxy_protocol_no_address_total` in its Transports row.
- **In a cluster,** listener settings stay on each node and are never shared: set them on every node's `[[listen]]`. An older version refuses a configuration file that has these keys (at start it doesn't run; on a reload it keeps the running configuration), so remove them before going back to one, including through the cluster's upgrades.
- **In Kubernetes,** passing TLS through with PROXY protocol v2 stays the recommended way. An HTTP ingress that re-encrypts needs the ingress controller's addresses in `trusted_proxies`; they change with its pods, so list them only with a NetworkPolicy that lets nothing but the ingress reach the listener. A TLS-terminating proxy sidecar in the same pod can talk to `plain_http = true` on `127.0.0.1` or a Unix socket on an `emptyDir`.

A listener without these keys behaves exactly as before.

## Recursive resolution (no forwarder)
Wayline can resolve names itself, from the root servers down, like `unbound` next to a Pi-hole, so no public resolver sees your lookups:
```toml
[[upstream]]
name = "recursive"
url = "recursive://"

[[upstream_group]]
name = "default"
members = ["recursive"]

# Optional (these are the defaults):
# [upstream.recursive]
# qname_minimization = true    # each server sees only as much of the name as it needs (RFC 9156)
# case_randomization = false   # 0x20: random letter case, checked in answers (spoofing defense)
# ipv6 = false                 # also ask servers over IPv6 (needs an IPv6 route)
# stub_zone / stub_servers     # start one zone at its own servers: see Stub zones
```
- **Private by default:** with QNAME minimization the root servers see only `com`, the `com` servers only `example.com`, and only `example.com`'s own servers see `www.example.com`. If a server mishandles the shortened question, the full one is sent (relaxed mode).
- **Safe:** a random port and ID per query; records are only accepted from servers responsible for them, and server addresses ("glue") only from the zone that delegates to them. With `case_randomization` (off by default), each query asks for a random mix of upper and lower case, and only an answer that echoes it exactly is accepted: it adds about one bit of entropy per letter to the 32 bits of ID and port an off-path spoofer must guess, so it is worth turning on for a recursive resolver. An answer with the case changed is ignored like any other stray packet while the real one is awaited; only a server that never echoes the case is remembered (after one timeout) and asked without it.
- **Fast after the first time:** zone cuts and server addresses are remembered (bounded, by their TTLs), answers go to the normal cache, and servers are picked by measured response time. A first lookup in a new zone takes a few round trips (about 30 to 400 ms); after that, one.
- **Hedged:** when a server is slower than usual (1.5 times its usual response time, at least 150 ms), the next server is asked too, and the first good answer wins, so one sluggish server doesn't hold up a lookup.
- **Root priming** (RFC 8109): on first use, the built-in root server addresses are only used to ask for the root's current list, which is then remembered for a day. A root server that changes address doesn't need a new Wayline.
- **DNSSEC:** with `[dnssec] mode = "validate"` the signatures come along and are checked from the root's trust anchor, as for forwarded answers.
- It's an upstream like any other: mix it into a group with forwarders (for example `strategy = "failover"` with a public resolver as the fallback), or route only some domains through it. A forwarder in the same group is asked about a name even while the recursive upstream is healthy: when the recursive upstream is slower than about three times its usual response time plus 10 ms (never under 20 ms; a first lookup in a new zone often is) or does not resolve the name. So a public resolver in the group sees those names: to keep every name away from public resolvers, don't put one in the group. To ask one only while the recursive upstream's breaker is open, list it as a `backup` of the group instead (see "Backup upstreams" above): no backup gets a name while a regular member's breaker is closed.
- Limits that stop loops and broken zones: 16 CNAME hops, 32 referrals, 96 queries per question; servers get at most 1.2 s each.
- Non-existent names that validated NSEC records already cover are answered without asking (RFC 8198; see DNSSEC below).
- Moving from Pi-hole with unbound, or from Technitium without forwarders: the importers note it (Technitium's import uses `recursive://` directly).

## Encrypted upstreams
```toml
[[upstream]]
name = "cloudflare-dot"
url = "tls://1.1.1.1"                       # DNS over TLS, port 853
tls_server_name = "cloudflare-dns.com"      # name on the certificate

[[upstream]]
name = "quad9-doh"
url = "https://dns.quad9.net/dns-query"     # DNS over HTTPS (HTTP/2)
bootstrap = ["9.9.9.9", "149.112.112.112"]  # how to look up dns.quad9.net itself

[[upstream]]
name = "google-h3"
url = "h3://8.8.8.8/dns-query"              # DoH over HTTP/3 (or https:// with http_version = "3")
tls_server_name = "dns.google"

[[upstream]]
name = "adguard-doq"
url = "quic://94.140.14.14"                 # DNS over QUIC, port 853
tls_server_name = "dns.adguard-dns.com"
```
- **Post-quantum key exchange:** outbound TLS and QUIC connections (DoT, DoH, DoQ, DoH over HTTP/3), list downloads, webhooks, mail and syslog over TLS, and node-to-node cluster connections offer the hybrid X25519MLKEM768 key exchange first, then X25519, P-256 and P-384 (the earlier release's order, behind the hybrid group), with key shares for the hybrid group and for X25519. A server that has X25519 (every node of the earlier release does) completes the handshake at once, with the hybrid group when it has it and X25519 when it doesn't, so nothing needs configuring and a cluster of mixed versions keeps working while it is upgraded. A server that has only P-256 or only P-384 costs one extra round trip (a HelloRetryRequest), once, and completes with that group. A network that drops large ClientHello packets would break the hybrid handshake: if an upstream stops connecting only after an upgrade, check that path first.
- **Turning the hybrid key exchange off:** `[node] post_quantum_key_exchange = false` (default `true`) removes every ML-KEM group (`X25519MLKEM768` and the other hybrid or pure ML-KEM groups the library has) from every TLS and QUIC provider of the node, listeners and clients alike, and one line in the log at start-up says so. The groups left are X25519, P-256 and P-384, in that order, and the ClientHello is as small as it was before the hybrid group was offered. It is a node setting (it isn't replicated, so each node of a cluster chooses for itself) and is read when the node starts: a change takes a restart, and the config reload says so. Of the commands, `wayline run`, `wayline cluster` and `wayline lists fetch` follow it with the configuration they are given, and `wayline self-update` (by hand, and as the root update service `wayline-update.service`) reads the default config file for it (`WAYLINE_CONFIG`, else `/etc/wayline/wayline.toml`; with no readable file it keeps the built-in default and still updates). Four commands that talk to something else always use the built-in default, with the hybrid group on, whatever the setting says, and there is no switch for them: `wayline ctl`, `wayline mcp` and `wayline support-package` (clients of the node's own API) and `wayline import technitium` (a Technitium server). The cost is real: the keys of a session recorded today are then no longer protected against a quantum computer later (certificates and their signatures are the same either way). A client that offers the hybrid group first and P-384 before X25519 (the library's own order; browsers offer X25519 right after the hybrid group) takes one extra round trip with a listener that has the setting off, because its key shares are for the hybrid group and X25519 (a `HelloRetryRequest`); it completes with a classic group. Turn it off only when a path can't be fixed.
- Certificates are verified against the built-in Mozilla root set, so no CA files are needed, even in a minimal container. `tls_insecure_skip_verify = true` turns verification off (a warning is logged; don't use it on untrusted networks).
- **Hostname upstreams** are looked up through `bootstrap` servers, or the system resolvers from `/etc/resolv.conf` when `bootstrap` is empty (never through Wayline itself), and the result is cached for its TTL. To skip the lookup, put the IP in the URL and set `tls_server_name`.
- Connections are kept open and reused: many queries share one DoT connection (`pool_size`, default 4; closed after `idle_timeout_ms`, default 30 s), and DoH multiplexes every query over a single HTTP/2 connection. A new connection finishes its handshake even when the query that started it runs out of time, so the next query finds it ready. A connection that stops answering altogether (queries waiting 3 s with nothing coming back, as when something along the way drops it silently) is closed, and its queries retry at once on a new one. The `wayline_upstream_connections_*` metrics show how often connections open, why they close, and whether TLS sessions resume. DoQ keeps one QUIC connection per upstream with a stream per query, reconnects when it closes, and never uses 0-RTT; DoH over HTTP/3 does the same with a request per query.
- **DoQ and DoH over HTTP/3 retries:** a query that finds the connection it reused already closed or reset by the server (or timed out) is sent once more on a new connection, within its own time; with `WAYLINE_LOG=debug` that logs one line. A query on a connection it just opened isn't sent again (a server that refuses a handshake isn't asked twice), and neither is one whose stream the server reset or stopped (for example `stream reset by peer: error 5`): that's the server's answer to that query, and the connection stays in use. A connection the server closes for excessive load (DoQ error 4, HTTP/3 `H3_EXCESSIVE_LOAD`) isn't answered with a retry either. A new DoQ connection finishes its handshake even when the query that started it runs out of time, so the next query finds it ready. The handshake gets 3 s, counted after the upstream's address is known (a bootstrap lookup has its own timeouts); one that takes longer is given up and the next query starts a new one. The pre-save check of a draft upstream and the synthetic probes give it their own, longer timeout (5 s, and `probe.timeout_ms`).
- **DoQ connection metrics:** DoQ connections are counted in the `wayline_upstream_connections_*` metrics like DoT's. `wayline_upstream_connection_retries_total` counts the queries that found the connection they reused gone (closed or reset by the server, timed out, or closed for silence) and were sent once more on a new connection, whether or not that one answered; `wayline_upstream_connections_closed_total{reason="server"}` counts closes and resets from the server. When a DoQ connection stops receiving anything at all from the server (no answers, no resets, and no QUIC ACKs across two non-overlapping timeouts spanning at least 1 s, or when `consecutive` opens the breaker), it is closed synchronously (at most once every 10 s, backing off up to 300 s while silent replacements do not answer), counted as `reason="unanswered"`, and in-flight queries retry once on a new connection; a QUIC idle timeout while queries went unanswered is counted as `reason="unanswered"` too, while quiet idle closes stay `reason="idle"`. A live connection whose server still acknowledges packets keeps serving even on slow names. With `WAYLINE_LOG=debug`, timeouts and connection closes log the connection's QUIC frame and path counters (never query names). Failed or slow new connections show in `wayline_upstream_connections_opened_total{outcome="failed"}` and `wayline_upstream_connect_seconds_total`. In one report, quiet DoQ upstreams to a public resolver failed far less often with `idle_timeout_ms = 600000` than with the default 30000, which keeps a connection open instead of opening new ones; whether that helps depends on the server and the network path, so compare these metrics before and after.
- `http_version = "3"` on an `https://` upstream uses HTTP/3 only; `"auto"` (the default) and `"2"` use HTTP/2.
- `doh_method = "get"` sends DoH queries as `GET /dns-query?dns=…` (RFC 8484 §4.1) instead of POST, for providers or HTTP caches that prefer it. The query ID is 0 either way, so identical questions make identical URLs.
- **Credentials are not shown back.** A header's value (`headers`), a plugin's `args`, and the password and the query values of an address (`socks5://user:password@host:1080`, `https://host/dns-query?token=…`; in `url`, `proxy` and `relay`) are kept in the config file and in the UI's stored entries, and read `(hidden)` everywhere the API, the MCP resources, the audit log, an agent's plans and an alert show the definition, for an administrator too. The host, port and path stay, so the address still says where it goes. Writing the definition back as it was read keeps what is stored (the UI's editor does this) while the definition still goes where it went (the same address, resolver, proxy, relay and TLS settings); to change a credential, write the new value, and to remove it, leave the field out. A `(hidden)` that has nothing stored to keep (a new name, another header, another host, a changed `bootstrap`, `proxy` or `tls_*` field) is refused with `422`. The same holds for a list's `url`, an alert destination's `url` and the servers of a forwarded domain. See [Configuration](configuration.md#credentials-in-definitions).

### DNSCrypt and DNS stamps
Use a DNSCrypt server (as dnscrypt-proxy does next to a Pi-hole), or any server from a DNS stamp list (the public list at dnscrypt.info), by pasting its `sdns://` stamp as the URL:
```toml
[[upstream]]
name = "adguard-dnscrypt"
url = "sdns://AQMAAAAAAAAAETk0LjE0MC4xNC4xNDo1NDQzINErR_JS3PLCu_iZEIbq95zkSV2LFsigxDIuUso_OQhzIjIuZG5zY3J5cHQuZGVmYXVsdC5uczEuYWRndWFyZC5jb20"
```
- **DNSCrypt stamps** become a DNSCrypt v2 upstream: the server's certificate is fetched and checked against the provider key in the stamp, then every query is encrypted (X25519 with XChaCha20-Poly1305 or XSalsa20-Poly1305, whichever the certificate offers) and padded, over UDP with TCP for large answers. Certificates are refreshed hourly and when they expire. The fetch has one deadline, the upstream's `timeout_ms` (or the query's, if that is longer), so a server that does not answer it (including over TCP, for a certificate set too large for UDP) fails that query at that time instead of holding up the others. While a refresh is under way, a certificate that has not expired is still used; when a refresh fails, the query that made it is answered with that certificate too, and the next refresh is tried after 30 seconds.
- **DoH, DoT, and DoQ stamps** become the matching `https://`, `tls://`, or `quic://` upstream, with the stamp's host name as the TLS name and its address (if any) pinned, so no bootstrap lookup is needed.
- **Certificate hashes in stamps are enforced:** when a DoH, DoT, or DoQ stamp lists hashes, some certificate in the chain the server presents (usually an intermediate CA) must match one of them, on top of the normal certificate check (and even with `tls_insecure_skip_verify`). If a provider changes CAs before its published stamp is updated, the upstream fails with "no certificate in the server's chain matches the stamp's hashes": take the newer stamp, or use the plain `https://` / `tls://` URL, which checks the certificate the usual way.
- Tested against AdGuard, OpenDNS, CleanBrowsing, Comodo, and cryptostorm's DNSCrypt servers. *Not supported:* DNSCrypt over IPv6-only paths without an IPv6 route.

**Anonymized DNSCrypt.** Add a relay, and the queries go through it: the relay sees your address but can't read the queries, and the resolver reads the queries but sees only the relay's address. Pick a relay run by someone other than the resolver (the public relay list at dnscrypt.info has stamps):
```toml
[[upstream]]
name = "adguard-anon"
url = "sdns://AQMAAAAAAAAAETk0LjE0MC4xNC4xNDo1NDQzINErR_JS3PLCu_iZEIbq95zkSV2LFsigxDIuUso_OQhzIjIuZG5zY3J5cHQuZGVmYXVsdC5uczEuYWRndWFyZC5jb20"
relay = "sdns://gQ8yMDMuMC4xMTMuNzo0NDM"     # a relay stamp (this one is 203.0.113.7:443), or "ip:port"
```
- Everything goes through the relay, the certificate fetch included, over UDP and over TCP for large answers.
- `relay` is only valid on a DNSCrypt (`sdns://`) upstream.

### Client subnet (ECS)
Some CDNs pick a server near the client by the subnet a resolver sends along (EDNS Client Subnet, RFC 7871). Wayline never sends your devices' subnets. When a far-away public resolver gets you slow CDN answers, you can send a subnet of your choice instead, for example your ISP's public block:
```toml
[[upstream]]
name = "quad9-ecs"
url = "tls://9.9.9.11"            # Quad9's ECS-enabled service
tls_server_name = "dns11.quad9.net"
ecs = "203.0.113.0/24"            # sent with every query (default: "strip", nothing sent)
```
- The same subnet goes with every query, so cached answers stay valid for everyone and no device's address leaves your network.
- ECS options from your devices are never forwarded, and an upstream's ECS reply never reaches them.

When Wayline serves clients on public addresses (a hosted resolver, or a VPS for a family spread over several ISPs), `ecs = "client"` sends each client's own subnet instead:
```toml
[[upstream]]
name = "quad9-ecs"
url = "tls://9.9.9.11"
tls_server_name = "dns11.quad9.net"
ecs = "client"                    # each client's /24 (IPv4) or /56 (IPv6)
```
- Only the subnet goes out: the address cut to /24 or /56, the privacy defaults RFC 7871 recommends.
- Clients on private, loopback, link-local, CGNAT (100.64.0.0/10), or ULA (fc00::/7) addresses send nothing, since their subnet would tell a CDN nothing. On a home network that's every device, so `"client"` only matters for public clients.
- Answers from an upstream group with a `"client"` member are cached per subnet, so one subnet's answer never reaches another. They're also left out of the cache file kept across restarts.
- The subnet comes from the client's address (after PROXY protocol, if enabled; for a forwarder in `[clients] trust_edns_ecs_from`, the address of the client it names). ECS options your clients send are still never forwarded.

### Forwarding loops
Every query Wayline forwards to an upstream carries an EDNS option (code 65429, from the range RFC 6891 keeps for local use) with a random tag the node picks when it starts. A query that arrives with the node's own tag has come back through an upstream that forwards to Wayline: it's dropped and an error is logged (`forwarding loop detected`), so it doesn't go round until it times out. If the log reports one, fix the upstream that sends queries back. The tag doesn't catch two Wayline nodes that forward to each other (directly, or through forwarders in between): a node never passes a client's EDNS options on, so a query that one node forwards reaches the other and comes back carrying only the other node's tag, and neither node recognizes it as its own; don't make two nodes each other's upstream.

A few resolvers drop every query that carries an EDNS option they don't know (RFC 6891 asks them to ignore it), so every query to them times out (over DoH, fails with an HTTP error) and their breaker stays open, while `dig` from the same host gets answers. Leave the option out for such an upstream:
```toml
[[upstream]]
name = "strict-resolver"
url = "udp://198.51.100.53"
loop_tag = false                  # default: true
```
- Its queries and health checks go without the option, and so do the lookups of its host name through its own `bootstrap` servers. The system resolvers that look up host names for upstreams without `bootstrap` are shared, and keep it: if they drop it too, give the upstream its own `bootstrap`.
- **`loop_tag = false` doesn't fix a loop, it hides one**: a query that comes back is no longer dropped, and goes round. Keep the option on for any upstream that can reach this node: a router or another resolver that forwards to Wayline, or this node's own address. Don't turn it off to quiet `forwarding loop detected`.
- The configuration refuses `loop_tag = false` toward this node, as far as it can tell, when a URL or a `bootstrap` server is:
  - a loopback address (127.0.0.0/8, `::1`, or one mapped into IPv6);
  - an unspecified address (`0.0.0.0`, `::`);
  - the name `localhost`, or a name under it;
  - or an address a `[[listen]]` entry uses, **on any port**, so a forwarder on another port of this host (say `127.0.0.1:5353`) is refused too.

  It's also refused on a `recursive://` upstream, which never sends the option.
- It still accepts, because it doesn't check them:
  - a DNS stamp (`sdns://`) whose address is this node;
  - this node's `[api]`, `[metrics]` and `[cluster]` addresses;
  - the machine's other addresses (a node listening on `0.0.0.0` doesn't name its LAN address, and nothing reads them from the host);
  - another name for this node;
  - a resolver that forwards back.

  **Test it** (`POST /api/v1/checks/upstream`) asks a draft without these checks, so it can say "Works" for an upstream that saving refuses. In a cluster each node checks against its own listeners: see [Setting `loop_tag` in a cluster](#setting-loop_tag-in-a-cluster).
- A domain forwarded in the UI or the API keeps the option. To forward a domain to such a resolver, define an `[[upstream]]` with `loop_tag = false`, an `[[upstream_group]]` for it, and a `[[route]]` with its `match_suffix`.

#### Setting `loop_tag` in a cluster
- **Upgrade every node before you set `loop_tag` on a shared upstream.** A node on an earlier version can't read a shared configuration that has the key (only `false` is written there). It refuses that version and keeps serving the configuration it has. It refuses every later version too while the key is in it, so it stops following the cluster's changes until it's upgraded or the key is removed. An earlier build also refuses the key in its own file, so don't write it, `true` or `false`, in a file such a build reads. An upstream that doesn't set the key is shared exactly as before.
- **Each node checks the shared upstreams against its own listeners.** The primary accepts `loop_tag = false` on an upstream at a replica's `[[listen]]` address. That replica refuses the version in the same way, and every later one while the upstream stays.
- **A node that refuses a version** logs `cluster configuration not applied`, shows the error in its sync status, and adds a `sync_failed` event to the cluster's timeline. After setting the key, check on [the Cluster page](#clusters) that every node is on the new version.

### Through a proxy (Tor)
Send an upstream's traffic through a SOCKS5 or HTTP proxy, for example Tor, so the resolver never sees your address:
```toml
[[upstream]]
name = "quad9-tor"
url = "tls://dns.quad9.net"                 # the proxy resolves the name: no bootstrap, no leak
proxy = "socks5://127.0.0.1:9050"           # or "http://127.0.0.1:3128", with optional user:pass@
```
- Works with `tcp://`, `tls://`, and `https://` upstreams, and with `udp://` through a SOCKS5 proxy that supports UDP ASSOCIATE (RFC 1928 §7, e.g. Dante). A truncated UDP answer is asked again over TCP through the same proxy. A few associations are kept open and reused.
- Tor and HTTP proxies don't carry UDP: use `tcp://` (or `tls://`) with them.
- A hostname in the URL is passed to the proxy as a name, so the lookup happens at the proxy's end (with Tor, at the exit).
- Credentials in the proxy URL (`socks5://user:pass@host:port`) never appear in logs.

### Pinning and client certificates
```toml
[[upstream]]
name = "office-dot"
url = "tls://10.0.0.53"
tls_server_name = "dns.office.example"
tls_ca = "/etc/wayline/office-ca.pem"      # trust this CA for this upstream only
tls_client_cert = "/etc/wayline/client.pem" # servers that require a client certificate (mTLS)
tls_client_key = "/etc/wayline/client.key"
spki_pins = ["kXbB2F3...base64...="]        # the server's key must be one of these
```
- **Pins** are the base64 SHA-256 of the server certificate's public key (SPKI), checked after the usual verification. With `tls_insecure_skip_verify = true` only the pin is checked, which suits a self-signed server you pin. List two pins (current and next key) to rotate keys without an outage. To get a server's pin:
  ```sh
  openssl s_client -connect 10.0.0.53:853 -servername dns.office.example </dev/null 2>/dev/null \
    | openssl x509 -pubkey -noout | openssl pkey -pubin -outform der \
    | openssl dgst -sha256 -binary | base64
  ```
- The files are read when the configuration loads (and on every reload); a missing or unreadable file is a configuration error.

### Plugin upstreams
Anything that can answer DNS can be an upstream, in any language, without linking into Wayline: a plugin speaks plain DNS messages over a stream (a 2-byte length, then the message, as DNS over TCP does) on a Unix socket.
```toml
[[upstream]]
name = "magicdns-bridge"
url = "unix:///run/magicdns.sock"           # a socket another service listens on

[[upstream]]
name = "consul"
url = "exec:///usr/local/bin/consul-dns-plugin"
args = ["--datacenter", "home"]
```
- With `exec://`, Wayline starts the program and tells it where to listen in `WAYLINE_PLUGIN_SOCKET` (under `<data_dir>/plugins/`; `WAYLINE_UPSTREAM` has the upstream's name). If it exits, it's restarted after 1 s, then 2, 4, ... up to 60 s (back to 1 s once it has run for a minute). Its output goes to Wayline's log. It's stopped when the configuration changes or Wayline stops.
- A plugin can't hurt the resolver: it's another process, every exchange has the upstream's timeout, and a dead plugin is a failing upstream like any other (health, breaker, the group's other members).
- Queries carry the AD bit (RFC 6840 §5.7): build the answer's header rather than copying the query's, and set AD only on data the plugin validated. With [validation](#dnssec-validation) off, clients that set DO or AD see the plugin's AD bit.
- **The health check asks a plugin the root's NS records (`. NS`)** about once a minute while no query uses it, so a plugin passes it only by answering that question with NOERROR (no records needed) or NXDOMAIN: a REFUSED or SERVFAIL counts as a failure, and on a node that sends it few queries the plugin then stays benched for longer (a plain server that refuses `. NS`, such as an authoritative-only one, belongs in a [stub zone](#stub-zones-the-zones-own-servers) instead, `"stub": true` through the API).
- **Plugin upstreams are defined in the config file** (`wayline.toml`, the Helm values, or Git), since they name a program the node starts or a socket it connects to. The UI and the API refuse an upstream with `exec://`, `unix://` or `args`, and a forwarded domain with such a server, for every role, an administrator included (422, saying which field), and **Test it** (`POST /api/v1/checks/upstream`) refuses such a draft before anything is started (ADR-180).
- **After upgrading,** a plugin upstream made earlier in the UI or the API isn't used: nothing is started for it, and an upstream of the same name in the config files is the one in effect. A forwarded domain made there keeps its other servers, under the same names (`forward:<domain>#<n>` counts a server's place among the domain's servers); with none left it isn't used, and its names go to the `default` upstream group (or a route that matches them). What named such an upstream is adjusted, so everything else made in the UI or the API stays in effect: an upstream group made there loses it as a member (left with none, the group isn't used, and the config files' group of that name, if any, is back; a `parallel` group races the members it has left, or with one uses `failover`), and a client group made there that sent its queries to a group that isn't used now goes to the config files' choice or the default. The node logs one warning for each of these, naming it, and a new change that names one of them (an upstream group's member, a client group's upstream group) is refused (422). The entries stay until you remove them (`DELETE /api/v1/upstreams/{name}` or `/api/v1/forwards/{domain}`); define the plugin in the config file instead. In a cluster, **upgrade the primary first**: a replica can't tell an entry an older primary made through the API from one in that primary's config files. On a primary that was promoted from a replica, such an entry can come with the configuration it was promoted with; `DELETE` answers 404 there, and you replace the upstream with a plain one of the same name instead (`PUT /api/v1/upstreams/{name}` with, say, a `udp://` URL).
- **In a cluster, each node decides whether it runs the plugin upstreams the cluster shares** (ADR-251). A plugin upstream in the shared configuration (the primary's config files, or the Git source) is published to every node, but a node starts its program, or connects to its socket, only when its own configuration file defines the same upstream (the same name, `url` and `args`, and not `node_only`), or its configuration has `[cluster] accept_shared_plugins = true` (default `false`; a setting of that node, never sent to the others). **To run a plugin on every node, put the same definition in every node's file, or set `accept_shared_plugins = true`.** A plugin for one node only is `node_only = true` in that node's file (see "Upstreams and routes for one node only" under the cluster's per-node settings). Otherwise the node leaves the upstream out and adjusts what named it: an upstream group loses it as a member (a `parallel` group races the members it has left, or with one uses `failover`); a group left with no member is left out, with the routes to it, so **the names of those routes are answered by the `default` upstream group** (or another route that matches them; if `default` itself was only plugin upstreams it is left out too, and a name that no route matches then has no upstream, which the log line shows by naming `default` among the groups left out), a client group that sent its queries to it uses the default group, and `[upstream_check] reference` naming it is unset; the entries made through the API are adjusted the same way. The rest of the configuration applies as usual, so the node keeps following the cluster; it logs one warning for each version, naming the upstreams left out, the route suffixes that went with them (the first ten and how many more) and what would allow them. The identical definition decides only whether the plugin may run on that node: the entry that runs is the cluster's, so its other fields (timeout, ECS, headers, and the groups, routes and client groups that name it) still come from the cluster; of the entry, only the program path (`url`), the `args` and the `name` reach the plugin process, and the rest shapes the DNS exchange over its socket. The gate decides what a node runs, never what it publishes: a replica promoted to primary keeps publishing the plugin upstreams, groups and routes of the version it inherited, whether or not it runs them. The plugin upstreams of the node that is the source of the shared configuration (a single node, a primary reading its own files, or its Git source) run as before (a Git primary that has not fetched yet runs the last version the cluster published, which is another node's, as a replica does). The program has to be installed on each node that runs it. **After upgrading,** a replica whose file doesn't define the same plugin upstream and doesn't set the key stops running a shared one: define it in the file, or set the key once every node runs a version that knows it (an older version refuses a key it doesn't know, so a rolling upgrade or a Helm rollout sets it after the last node is upgraded, and going back to an older version means removing it first).

## How a query is answered
```mermaid
flowchart LR
  Q[query] --> P{parse}
  P -- malformed --> E[FORMERR / NOTIMP / BADVERS]
  P --> C{cache}
  C -- fresh hit --> A[answer, TTLs counted down]
  C -- miss / expired --> U[upstream group]
  U -- answer --> S[cache + answer]
  U -- slow or failing, have stale data --> ST[stale answer + EDE 3]
  U -- all failed --> SF[SERVFAIL + EDE 22]
```
- **Cache:** answers are cached for their TTL (clamped by `[cache] min_ttl`/`max_ttl`). Negative answers are cached when the upstream includes an SOA. SERVFAIL is cached for 5 seconds, and never served stale afterwards: an expired failure is asked again. Hot entries are refreshed in the background just before they expire.
- **Upstreams:** if an upstream is slow, the next one is tried *in parallel* rather than after a timeout, and the first good answer wins. The last healthy upstream left to try (the only one, in a group of one) may wait for its answer for the rest of the query's 2 s (not just `timeout_ms`, 400 ms by default), so a name the upstream has to look up itself (often several hundred milliseconds) isn't cut short and answered SERVFAIL. With `strategy = "parallel"`, each healthy upstream in the race (`parallel_fanout`, 2 by default) may wait the same way, so the faster one's answer isn't thrown away. The price: one of them that stops answering is benched only after three of those waits, one after another, instead of almost at once (attempts that run at the same time count once: about 6 s under a slow steady stream for a group of one or a `parallel` race, about 1.2 s for one of several that others can take over from, and the first three queries when they come one after another; a faster stream, once ten of its attempts have ended, benches it through the "more than half" rule after about 2 s, or about 0.4 s for one of several), and until then a client whose other upstream answered SERVFAIL waits for it, up to the same 2 s (then up to its `timeout_ms`). An upstream that never answers costs each query up to those 2 s until three timeouts one after another bench it (every query started in those windows waits the full 2 s), and then up to its `timeout_ms` for each query for as long as it still doesn't answer. Attempts still running when the client gets its answer finish in the background, each within its own timeout, so that their failures are counted: how many are in flight depends on the cache-miss rate and the 2 s budget. An upstream that fails 3 times in a row that its own answers don't explain (or more than half the time) is benched for 10 seconds, doubling up to 5 minutes, then probed again by the node's own health check, within a quarter of a second of the time running out whether or not queries reach it (a query is the trial only if that check hasn't started within 3 seconds, or if the check was answered with a refusal: see "When an upstream is benched" below). A SERVFAIL, a REFUSED or any other error code from the upstream (FORMERR, NOTIMP, ...), and a `recursive://` upstream's lookup that fails for the name's own sake, count toward "more than half the time" but not toward "3 in a row", so a client retrying one broken domain can't bench a healthy upstream, forwarder or recursive. A recursive upstream counts as down only when nothing replied at all during the lookup: a lookup that fails after at least one server replied (the servers for a name answered without one of them answering usefully, which is a lame delegation: an error code, a referral that points back up, an empty answer that isn't authoritative; the servers of the name's zone don't reply after the root and its parent did; a delegation has no server address; a loop or a chain of referrals or aliases that is too long; or the lookup's own time, the attempt's, ran out after a server had replied) counts like a forwarder's SERVFAIL. A lookup that begins at a zone cut the resolver learned earlier (nearly every lookup, on a resolver that has run for a while) reserves up to 250 ms, a tenth of its time, at the end of its time for one more question: if the cut's servers say nothing, nothing has replied yet, so it asks the cut's parent once, when it ends or in that reserved time, and a reply there counts as a reply. A lookup that would have finished in that last tenth is stopped, and its attempt fails; clients see no other change. A recursive upstream in whose lookup nothing replied (timeouts, a network that reaches neither the root nor anything below it, a cut's parent that is silent too or too slow to answer in the time left) still counts a failure toward the three, as a forwarder's timeout does. A name an upstream takes longer than the 2 s to answer does count as a timeout, but only while the upstream answers nothing else in that time: a timeout during which it answered another query doesn't count toward the three, and attempts that ran at the same time count once. Three of them one after another, with no answer from it in any of the three windows (one lookup that is retried window after window, on a node nothing else uses), bench even a healthy upstream for 10 seconds, and while it's benched, names it takes longer than its `timeout_ms` to look up get SERVFAIL until it's probed successfully. The converse holds too: an upstream that times out on up to half of what it is asked and answers the rest is never benched by these rules (the "more than half" rule needs more than half), and a burst of fewer than ten timeouts that ended together, followed by silence, counts as one: the upstream is benched on the third window of later traffic, or after a minute or two through its health checks, when nothing else uses it. Ten or more that ended together are more than half of a fresh window and bench it through the "more than half" rule, as before. (Before 0.8.0 every attempt was cut at the shortest of `timeout_ms`, 3 × the upstream's usual time + 50 ms, and 1 s, often about 70 ms, so slower names counted the same way.) Identical concurrent questions share one upstream request.
- **When a shared request gets no answer,** every question waiting on it gets what a failure gets (a stale answer where one may be served, otherwise SERVFAIL). If one of them still has at least 100 ms left (its 2 s plus the 100 ms a client waits beyond it, counted from when it arrived), the request is tried once more within that time, and a question that arrives meanwhile gets that try's outcome. A request is never tried a third time.
- **Serve-stale:** if upstreams don't answer within 1.8 s (`[cache] stale_answer_client_timeout_ms`) and an expired answer is still in the cache (up to a day old by default), it's served with TTL 30 and Extended DNS Error 3 ("Stale Answer"), while the refresh continues in the background.
- **Answering recently expired names at once:** devices keep answers themselves, so most repeat questions reach the resolver just after the answer expired, and a plain cache misses them. With `stale_answer_client_timeout_ms = 0` an expired answer is given at once (TTL 30, EDE 3) while it's refreshed in the background, the way Pi-hole's cache optimizer works by default. `stale_max_age` bounds how old it may be (an hour matches Pi-hole), and `min_ttl` keeps short-lived answers a little longer (Technitium's default is 10 s):
  ```toml
  [cache]
  min_ttl = 10
  stale_answer_client_timeout_ms = 0   # answer an expired name at once, refresh it in the background
  stale_max_age = 3600
  ```
  These answers have the status `refreshed`, so `stale` keeps meaning "upstreams failed or were slow" (or the resolver was too busy to start the refresh). They cost about as much as a fresh cache hit. The trade-off is that a name whose address changed within the hour is answered once with the old address (for 30 s) while the new one is fetched. `[cache]` is per node: set it on every node of a cluster.
- **What the dashboard counts:** the **Cache hits** tile is every answer given from the cache: fresh, `refreshed`, or `stale`, out of the answers that weren't blocked or local. In the Advanced view its second line splits it ("41% fresh · 22% refreshed") and the status chart shows `refreshed` on its own. The Cache page's "Answered from the cache" is the same number per node, with the fresh share beside it. Prometheus counts a refreshed or stale answer as a cache miss plus one `wayline_cache_stale_served_total`; the Grafana dashboard's **Answered from cache** panel shows both lines.
- **Privacy:** queries to upstreams carry a fresh random ID and source port, and none of the client's EDNS options (no client subnet, cookies, or MAC addresses are forwarded).
- **Loop protection:** outbound queries carry a random per-process tag. If one comes back to us (an upstream that forwards to Wayline), it's dropped and an error is logged instead of looping forever. An upstream that drops queries carrying it can go without it: see [Forwarding loops](#forwarding-loops).

## Local records
Names on your network, answered by Wayline itself (authoritatively, before cache and upstreams):
```toml
[[record]]
name = "nas.home.arpa"
type = "A"                      # A, AAAA, CNAME, PTR, TXT, MX, SRV
value = "192.168.1.10"

[[record]]
name = "*.dev.home.arpa"        # wildcard: every name below dev.home.arpa
type = "A"
value = "192.168.1.20"

[[record]]
name = "_sip._udp.home.arpa"
type = "SRV"
value = "0 5 5060 pbx.home.arpa" # priority weight port target (MX: "preference exchange")

[local]
hosts_files = ["/etc/wayline/hosts"]   # "IP name [alias...]" lines
auto_ptr = true                          # reverse lookups for every A/AAAA (default)
default_ttl = 300
```
- A name with no record of the requested type gets an empty authoritative answer (NODATA). Names that aren't local go to the upstreams as usual.
- CNAMEs are followed within local data; if the target is elsewhere, the client follows it.
- Hosts files skip `0.0.0.0`, `::`, and loopback entries (those are blocklists or this machine, not network hosts).
- `wayline config check` validates record values and reads the hosts files.
- **In the web UI:** **Names on my network** lists every local name grouped by domain. Operators can add, edit, and remove names (A, AAAA, and CNAME in Simple; every type in Advanced), run **Set up my home domain** (home.arpa by default) for a first device, and **Send a domain to another server** (conditional forwarding). Each change is previewed in a sentence and a diagram before it's saved, and every name has a **Test** link to Explain. Names from the config files are shown read-only. Through the API: `GET /api/v1/records`, `PUT`/`DELETE /api/v1/records/{name}` with `{"records": [{"type": "A", "value": "192.168.1.10"}]}`, and `GET /api/v1/forwards`, `PUT`/`DELETE /api/v1/forwards/{domain}` with `{"servers": ["10.0.0.53"]}` (add `"stub": true` for a [stub zone](#stub-zones-the-zones-own-servers)); all take `?dryRun=true`, `If-Match`, and `Idempotency-Key` like devices.
- **Moving from another DNS server:** `wayline import zone exported.zone > records.toml` converts a zone file (Technitium's Zones → Export Zone, BIND, PowerDNS) into `[[record]]` entries for your config. The header lists anything with no local equivalent (SOA and NS aren't needed: Wayline answers these names itself). Names under the zone that you don't import still resolve normally, so a split-horizon domain keeps working: internal names answer locally, everything else publicly.

### Local zones
A zone makes Wayline the authority for a whole domain: names in it are answered from it, and names it doesn't have get NXDOMAIN (instead of going to the upstreams, as names not in `[[record]]` do).
```toml
[[zone]]
name = "lab.example.com"
file = "/etc/wayline/lab.example.com.zone"   # an RFC 1035 zone file (BIND, Technitium, PowerDNS)

[[zone]]
name = "corp.example.com"
groups = ["office"]                 # split horizon: only these groups see this zone
negative_ttl = 300
[[zone.record]]
name = "intranet.corp.example.com"
type = "A"
value = "10.10.0.5"
```
- Answers are authoritative (AA). The zone's apex and names that only have names below them exist (no data, not NXDOMAIN). Negative answers carry the zone's SOA, owned by its apex, with `negative_ttl`.
- **SOA and NS at the apex** (`dig SOA home.example`, `dig NS home.example`) answer with the zone file's own records. Without a file, or a file without them, they're made up as resolvers serving local zones do: `localhost.` as the name server, `hostmaster.<zone>` as the contact, and `negative_ttl` as the SOA minimum.
- **Split horizon:** with `groups`, only those groups' devices see the zone; everyone else resolves the domain normally (the public answer). Several zones for the same domain can serve different groups.
- The most specific zone wins (`a.corp.example.com` over `corp.example.com`). Zones are answered before filtering, like local records.
- Zone files use the record types local records support (A, AAAA, CNAME, PTR, TXT, MX, SRV), plus the apex's SOA and NS. Changes need a reload (`SIGHUP`).

## Filter lists
> **Status:** lists are downloaded, compiled, and **enforced** per client group, including names reached through a CNAME.

Open **Lists → Manage lists → Suggested lists** to browse the starter blocklists, or pick one from **Start from a suggested list** inside the **Add list** drawer. Choose **Add** to enforce a list, **Add in shadow mode** to count what it would block, or **Customize…** to pre-fill the **Add list** form before checking and applying. The picker recognizes configured lists by name or URL, including lists added in a file. Each choice saves a normal list configuration with its own URL. In a GitOps cluster, add the displayed URL to a `[[list]]` entry in Git (or use **Add list** to generate the TOML snippet).

```toml
[[list]]
name = "hagezi-pro"                     # ID: lowercase letters, digits, - and _
url = "https://raw.githubusercontent.com/hagezi/dns-blocklists/main/adblock/pro.txt"

[[list]]
name = "family-allow"
kind = "allow"                          # block (default) or allow
match = "exact"                         # subtree (default: the name and everything below it) or exact
path = "/etc/wayline/allow.txt"        # a local file, re-read on every refresh

[[list]]
name = "manual"
rules = ["||ads.example.com^", "@@||cdn.example.com^"]

[filter]
refresh_secs = 86400                    # every 24 h (per-list `refresh_secs` overrides; minimum 900)
fetch_concurrency = 4
fetch_timeout_secs = 120                # per attempt, including the download
fetch_retries = 3                       # network errors, HTTP 5xx, and 429 are retried with backoff
max_list_bytes = "64MiB"                # per-list `max_bytes` overrides
max_invalid_percent = 50                # refuse a download if more than this % of its rule lines are invalid
max_shrink_percent = 50                 # hold a download that lost more than this % of the list's lines (100 = off)
compile_threads = 0                     # 0 = auto (first compile: half the cores, 1-4; recompiles: 1)
compile_memory = "128MiB"               # sort budget before spilling to disk
fsync = true                            # sync a compiled snapshot to disk before publishing it
max_regexes = 1000                      # regex rules kept per snapshot (0 = no limit); the rest are reported
allow_link_local_urls = false           # true: allow list URLs on 169.254.0.0/16 or fe80::/10
```
- **Link-local and cloud-metadata addresses are refused** (169.254.0.0/16, fe80::/10, AWS's fd00:ec2::254), whatever name or redirect leads there, so a list URL can't read what a cloud instance serves there. Private LAN addresses are fine. When an agent's pre-save check can't reach a list or an upstream, it's told only that it was unreachable; the UI and the audit log show why.
- **Downloads are polite:** after the first download, a refresh sends `If-None-Match`/`If-Modified-Since`, so an unchanged list costs one small request. Redirects are followed, except from `https` to `http`.
- **Behind an egress proxy:** `[outbound] proxy` (also under **Settings → System → Outbound proxy**) carries URL list downloads and the update check through an HTTP CONNECT or SOCKS5 proxy, with credentials in the URL if needed (sent verbatim, not percent-decoded, and never shown back in the UI/API). It is one setting for both, updates on reload without a restart, and leaves inline rules and local files unaffected. `http://` proxies tunnel via `CONNECT`, so `https://` list URLs are recommended (or the proxy must allow `CONNECT` on the target port). The list's size, invalid-line and shrink checks are unchanged.
- **A failed refresh never loses a list.** The last good copy stays in use. A failing list is retried after 5 minutes, then 10, 20, and so on up to hourly, instead of waiting a whole day. Inline rules that are refused (blank, or mostly not rules) have nothing to download again, so they're tried once and shown as failing until you change something: edit the rules, switch the list off and reload and then on and reload (the node has to see it off), restart, use **Refresh now** on the list, or send `SIGUSR1` (see below). An inline list that can't be stored (a full or read-only disk) isn't held: it's retried on the same 5-minute-to-hourly ladder. Responses that can't be a list are rejected: an empty body, an HTML page from a captive portal, a compressed body (`Content-Encoding` other than `identity`), or text that is mostly not rules (a JSON error from a CDN, a mirror that changed format). "Mostly" is `[filter] max_invalid_percent` (default 50: more invalid lines than rules); cosmetic and unsupported rules don't count as invalid, and `100` turns the check off.
- **A list that suddenly shrinks waits for a second look.** When a URL list's new download has lost more than `[filter] max_shrink_percent` of the stored copy's lines (default 50: a list of 2 million names arriving with fewer than 1 million), it isn't used yet: a truncated mirror or a source caught mid-rewrite would otherwise drop half your blocking. The previous copy keeps answering, the Lists page says why, and the next scheduled refresh accepts the smaller list if the source serves the same content again. **Refresh now** on the Lists page (or `SIGUSR1`, below) accepts it at once while the source still serves that content; **Check now** says first what a refresh would do. Lists under 1,000 lines, local files, and inline rules are never held; `100` turns the check off.
- Lists are stored compressed in `<data_dir>/lists/` (`<name>.src.zst` plus `<name>.meta.json`). Removing a list from the config deletes its files; `enabled = false` keeps them.
- **A list read from a local file (`path`) is an administrator's to set** when it's made in the UI or the API: a write that points a list at a file it didn't read before needs an admin's sign-in or an admin API token (no agent token, whoever owns it); others get 403. The operator role still covers URL lists, inline rules, a file list's other settings (on, off, kind, mode) while it reads the same file, and deleting any list. Lists in the config files are unaffected, and their files can be anywhere. When a local file can't be used, the Lists page and `GET /api/v1/lists` show an administrator the whole message and everyone else a generic one, and the health reason and the `list_failing` alert name the list without the message; the node's log always has it (ADR-180).
- List hostnames are looked up through the system resolvers (minus Wayline's own listeners). If the system resolver *is* Wayline, the lookup goes through it, which is safe because DNS is answering before downloads start.
- Downloads run in the background. DNS starts and answers without waiting for them, and a failing download never affects answers.
- Adding, removing, or editing lists applies on reload (`SIGHUP`). `[filter]` changes need a restart.
- **Check now and Refresh now, for one list** (the buttons on each row of the Lists page, for an operator; ADR-206):
  - **Check now** checks the saved list (**Test it** in the form checks a draft): it downloads the list's source once, the way its refresh would (the same size limit, timeout and refusal of link-local addresses; one attempt; without `If-None-Match`, so the whole list comes back), or reads its file or inline rules, then makes a refresh's checks and parses it. It shows, under the row, whether it works, what a refresh would do with it now (store new content, nothing because it is the same as the stored copy, hold it for a second look, or refuse it, with why), the rules, up to 10 lines it can't use, the time it took, and the node that ran it. It changes nothing: no stored copy, no state, no retry schedule.
  - **Refresh now** is the list's own refresh, at once and for that list only: a conditional request (an unchanged list costs one small request), stored and compiled into the filter only when the content changed. A success is recorded like a scheduled one: it clears the list's error, its failure count and its retry backoff. A failure (or a download held after shrinking) shows why at once, on the Lists page, in the health reason and in the `list_failing` alert, and counts no failure: the failure count, the retry ladder and the stored copy stay as they were, so pressing it while the source is down never pushes the next retry further out. After a failed press on a list that was fine until then and isn't held for a second look, the schedule refreshes it again 5 minutes later (sooner than its next refresh would have been, never later): that refresh clears the error if the source is back, and counts as a failure if it isn't. A held press schedules nothing, and cancels a refresh an earlier failed press brought forward; nor does a failed press on a list the schedule held: the held download's second look stays the next scheduled refresh, or another press. It makes one attempt (the schedule's refreshes keep `fetch_retries`). A list held after shrinking is taken while the source still serves the content that was held. A file list is read again and inline rules are taken again, as a scheduled refresh does. If a refresh of that list is already running (the schedule's, or `SIGUSR1`'s), Refresh now waits for it and shows its result instead of downloading the list a second time; that refresh counts as the schedule's.
  - **A Refresh now that waits too long** (a refresh of the list already under way, on a slow source) is answered 503 `unavailable` with `Retry-After: 30` after a download's time limit and a minute (180 seconds at the defaults); the refresh goes on, and its place among the two at once is held until it ends. A reverse proxy or ingress in front of the API with a shorter read timeout ends the request first: the refresh still goes on, and the Lists page shows its result.
  - A list that is off is checked and refreshed too (its copy is kept for when it's switched on), and the answer says it is off.
  - **In a cluster** both run where lists are downloaded: the primary (a replica that has synced takes the primary's compiled lists and downloads none; the cluster's lists always come from the primary). On a replica, the request goes to the primary over the cluster channel, and the answer names the primary as the node that ran it; with the primary unreachable it's refused with 503 `node_unreachable`, and with a primary on an older version (which doesn't know the request) with 503 `unavailable`.
  - **Limits:** one check and one refresh of a list every 10 seconds (counted apart, so Refresh now can follow a check at once), and two at once, per node (429 `rate_limited`, with `Retry-After`).
  - **API, agents and CLI:** `POST /api/v1/lists/{name}/check` and `POST /api/v1/lists/{name}/refresh` (404 for a list that isn't configured), audited as `list.check` and `list.refresh` (on a replica's request the primary's audit log names the user and the entry node). They need the operator role. An agent token may run Check now with `config:write:lists`, as for the pre-save check, and gets how many lines couldn't be used and why, never their text, nor why a check's download failed (the audit log has it); the MCP tool `check_configured_list` runs it. Likewise in `GET /api/v1/lists`, `GET /api/v1/system/health` and `GET /api/v1/alerts` (and the MCP tools `list_effectiveness` and `health`, which read them), an agent reads why a list's download was refused without the text of the line the reason quotes; people see the whole message, and so do the alerts sent to the destinations. Refresh now is an operator's button: agent tokens are refused (403), and it has no MCP tool. For a list read from a local file, only an administrator sees its lines and what went wrong reading it; anyone else is told only whether it worked (ADR-180). `wayline ctl lists check <name>` and `wayline ctl lists refresh <name>` do the same from a shell. The counter `wayline_list_manual_total{op,result}` counts them by `op` (`check`, `refresh`) and `result` (`updated`, `unchanged`, `held`, `failed`, or `refused` by the limits).
- To refresh every list now instead of waiting for `refresh_secs` (like `pihole -g`), send `SIGUSR1` (`kill -USR1 <pid>`, in Docker the same way as a [reload](#reload-in-docker), with `-USR1`). Unchanged lists cost one conditional request each, and the filter is recompiled only if something changed.

Fetch now, outside the server (same config and data directory):
```sh
wayline lists fetch -c wayline.toml
# list                     result            bytes      lines  note
# hagezi-pro               updated         5049934     227434
# manual                   unchanged            39          2
```
### List syntax
Every common format works, and formats can be mixed in one list:

| Line | Meaning |
|---|---|
| `0.0.0.0 ads.example.com` (any IP, several names allowed) | hosts file: block `ads.example.com` (`localhost` and similar lines are skipped) |
| `ads.example.com` | the name and everything below it (or only the name, with `match = "exact"`) |
| `*.example.com` or `.example.com` | everything below `example.com`, but not `example.com` itself |
| `\|\|ads.example.com^` | AdBlock: the name and everything below it |
| `\|ads.example.com^` | AdBlock: only the name |
| `@@\|\|cdn.example.com^` | exception: allow, even in a blocklist |
| `\|\|ads.example.com^$important` | wins over ordinary allow rules |
| `\|\|example.com^$dnstype=AAAA\|~A` | only for these query types (`~` excludes) |
| `\|\|example.com^$client=192.168.1.0/24\|'Kids tablet'` | only for these clients (`~` excludes) |
| `\|\|example.com^$denyallow=mail.example.com` | block `example.com` except these names below it |
| `\|\|ads.example.com^$badfilter` | cancels the same rule without `$badfilter` |
| `\|\|nas.example^$dnsrewrite=192.168.1.20` | answer with this address instead (also an IPv6 address, a name for a CNAME, `NXDOMAIN`/`REFUSED`, or the full `NOERROR;A;…`, `NOERROR;AAAA;…`, `NOERROR;CNAME;…`, `NXDOMAIN;;` forms) |
| `@@\|\|nas.example^$dnsrewrite` | turns rewrites off for these names |
| `/^ad[0-9]+\./` | AdBlock regex |
| `(^\|\.)doubleclick\.net$` | Pi-hole regex; add `;querytype=A,AAAA` (or `=!A` to exclude) or `;invert` |
| `# ...`, `! ...`, `[Adblock Plus 2.0]` | comments |

**Rewrites in lists** (`$dnsrewrite`, AdGuard's syntax): a matching rewrite wins over blocking, and `$client`, `$dnstype`, and `$denyallow` narrow it as for other rules. Several address rewrites for one name answer together. A name rewritten only to IPv4 answers an IPv6 question with an empty NOERROR (and the other way round). A CNAME rewrite is resolved like any name. The query log shows the list. Rewrites of other record types (MX, TXT, HTTPS, …) are counted as unsupported. Rewrites in the configuration (`[[group.rewrite]]`) are per group, and come after list blocking.

Names are lowercased, internationalized names are converted to punycode, and a trailing dot is ignored. Regexes match the lowercase query name and can't use backreferences or lookaround: the regex engine runs in linear time, so a pattern can't stall a query.

Rules that only make sense in a browser are counted as *unsupported* and skipped, not treated as errors: cosmetic rules (`##`), URL paths (`||example.com/ads.js`), wildcards inside names (`ads*.example.com`), IP rules (`||192.0.2.1^`, which filter answers rather than names), and modifiers such as `$third-party` or `$ctag`. A rule with a modifier Wayline doesn't support is skipped entirely. Applying it without the modifier would block more than the list author intended.

See what a list contains and which lines were skipped:
```sh
wayline lists check -c wayline.toml
# adguard-dns: 179561 lines, 177414 rules, 1658 comments, 0 ignored, 489 unsupported, 0 invalid
#   L79 unsupported: IP address rule (response IP filtering): ||194.63.143.96^
wayline lists check -c wayline.toml --list manual --rules   # every rule in canonical form
```
It exits non-zero if any list has invalid lines.

### Compiling
Whenever a list's content changes, a list is added or removed, or a list's `kind`/`match` changes, Wayline compiles every enabled list into a new **filter snapshot** in `<data_dir>/snapshots/<version>/`. The three newest snapshots are kept. A restart with unchanged lists reuses the newest snapshot instead of compiling again, and a failed compile keeps the previous one.

- Compiling runs in the background at the lowest CPU priority (`SCHED_IDLE` on Linux), and never pauses or locks query handling. The new snapshot replaces the old one atomically: queries in flight finish with the old one, and the old one is freed on a background thread.
- **A list change answers before the snapshot is written.** Once the lists are parsed and merged, the new rules start answering ("filter active (new rules from the merge; writing the snapshot)" in the log), and the snapshot's files are written after that; the finished snapshot then takes over with the same lookup index. If writing it fails (a full disk), the previous rules answer again, so a node never serves rules it has no snapshot of. Cluster replicas get the finished snapshot, as before.
- Thread count, `[filter] compile_threads`: the default, `0`, uses half the cores (between 1 and 4, so 2 on a Pi 4) when nothing is filtering yet, so blocking starts quickly on a first start. Once a filter is serving, a recompile (list refresh, reload) uses **one** thread: it takes longer, but nobody waits for it, and more threads compete with queries for cores and memory bandwidth even at the lowest priority. Set a number to use it for every compile.
- **Regex rules are capped.** `[filter] max_regexes` (default 1,000) is the most regex rules a snapshot keeps; the ones past it, in list order, are left out, counted per list on the Lists page ("N regex rules left out"), and named in the log (the first 20) and by `wayline lists compile`. Every query that no exact or suffix rule settles is tried against all the regexes, about a microsecond per thousand (200 cost 0.4 µs at the median, 1,000 cost 1.1 µs). The matcher's automaton does not scale past a few thousand patterns that share a prefix: in a synthetic test, 1,500 cost 1.6 µs per query and 41 MiB, but 2,000 grew past 5 GiB of memory within two minutes. Raise the limit only after measuring your own lists (`matcher_bench`), and prefer plain domain rules where a list offers both.
- **Power cuts.** A snapshot's files and its directory are synced to disk (`fsync`) before it counts as published, so a power cut can't leave a snapshot whose files are short; on an SD card that adds a few hundred milliseconds to a large compile, off the query path. `[filter] fsync = false` skips it. If the newest snapshot can't be opened at a start anyway (a snapshot made with `fsync = false` before a crash, say), it is renamed `<version>.broken`, the next newest is used, and the `.broken` directory is deleted after the next successful compile. Without an older snapshot, the resolver starts unfiltered until lists compile.
- Memory stays bounded. List entries are sorted within `[filter] compile_memory` (default `"128MiB"`), and anything beyond that spills to temporary files in the snapshot directory. Each list's text is read only while it's being parsed.
- **Sizing memory limits.** Steady state, the filter costs about 20 bytes per blocked name on top of a ~17 MiB base: 30–35 MiB with HaGeZi Pro + OISD big + StevenBlack (430k names), about 70 MiB with 2.7M names. Compiling needs much more for a few seconds: about 110 MiB peak for those three lists, and about 300 MiB for 2.7M names. If you set a container memory limit, leave room for that peak (at least 256 MiB for list sets over ~1M names), or the process can be killed mid-compile. Limiting compile memory automatically is planned (ADR-025).
- Size and speed: about 9 bytes per blocked name. On a Raspberry Pi 4, a recompile of 2 million names on one thread (the default) answers with the new rules after about 4.7 s and finishes writing the snapshot at about 12.8 s. A laptop-class machine makes 2.7M names answer in about 2 s on one thread.

```sh
wayline lists compile -c wayline.toml     # compile now and show per-list numbers
# snapshot 1 in /var/lib/wayline/snapshots/1
#   names 2597518 (subtree 2597518, exact 0, subdomains 0), regexes 0, modifier rules 0, list sets 7, $badfilter removed 0
#   8.98 bytes/name; 4.56s total (parse 2.03s, merge 2.49s, tables 9.10ms) on 1 thread(s); 0 sort runs spilled
#   hagezi-tif               entries   2376001  unique   2213895  unsupported      0  invalid      0
#   hagezi-pro               entries    227420  unique    102069  unsupported      0  invalid      0
#   oisd-big                 entries    244348  unique     55809  unsupported      0  invalid      0
```
`unique` counts the names no other list has. A list with few unique names adds little beyond your other lists.

The **Lists** page and `GET /api/v1/lists` show the same per list: `unique`, `hits` (queries it decided since each node started; in a cluster, every node's added up), and `overlap` (the lists it shares names with, and how many). A list that's 95% or more inside another is marked, and one with no hits is marked "none yet".

### Blocking
A query is checked against the filter after local records and before the cache, so a blocked name never reaches an upstream:
```
$ dig @192.168.1.53 ads.example.com
;; ->>HEADER<<- opcode: QUERY, status: NOERROR
; EDE: 15 (Blocked): (blocked by list hagezi-pro)
ads.example.com.   60   IN   A   0.0.0.0
```
How blocked names are answered is set per group (the client's highest-priority group decides):

```toml
[[group]]
name = "kids"
block_mode = "null_ip"      # default: A → 0.0.0.0, AAAA → ::, other types → no records
                            # or "nxdomain", "nodata", "refused", "custom_ip"
block_ips = ["192.168.1.2", "fd00::2"]   # for "custom_ip", e.g. a "blocked" page
block_ttl = 60              # how long clients may cache the block
ede = "filtered"            # "blocked" (EDE 15, default) or "filtered" (EDE 17: parental controls)
ede_text = true             # name the list in the EDE text (set false to hide list names)
```
`null_ip` is the default, as in Pi-hole and Technitium. Apps treat it as "unreachable" and give up quickly, while NXDOMAIN makes some apps retry or fall back to another resolver.

**CNAME inspection:** if an answer leads through a CNAME to a blocked name (`www.microsoft.com` → `…edgekey.net` → `….akamaiedge.net`), the answer is replaced with the client's block answer, with EDE text `CNAME target blocked by list …`. This also applies to answers served from the cache, which is shared by every group, so one group's policy never leaks into another's.

**Pause:** blocking can be paused for everyone or for one group, for a set time, and resumes on its own. Pause and resume through the API or `wayline ctl pause --minutes 10` (`ctl resume`); the metric `wayline_filter_paused_until_seconds{group}` shows active pauses. A pause is kept in each node's memory (in a cluster, every node that serves DNS is asked): a reload keeps it, and a restart ends it on the node that restarted, which blocks again while the others are still paused.
When rules disagree, the most important one wins:

| Wins | Rule | Example |
|---|---|---|
| 1 | important allow | `@@\|\|cdn.example.com^$important` |
| 2 | important block | `\|\|ads.example.com^$important` |
| 3 | allow (allowlists, `@@` rules) | `@@\|\|cdn.example.com^`, or a `kind = "allow"` list |
| 4 | block | everything else |

Among rules of the same kind, the one reported is an exact-name rule first, then the longest matching domain, then a regex, then the list listed first in the config.

Lookups take well under a microsecond: about 0.3 µs typically and under 1 µs at p99 on an x86 server with 2.6M blocked names. They use an in-memory index built from the snapshot (about 10 bytes per name, on top of the snapshot's 9). A new snapshot is served the moment it's loaded, and the index is swapped in about a second later, without pausing queries. Memory with HaGeZi Pro + TIF + OISD big + StevenBlack + AdGuard (2.7M names): about 85 MiB in total; HaGeZi Pro alone (227k names): about 10 MiB.

Metrics: `wayline_queries_total{status="blocked"}` (including CNAME blocks), `wayline_filter_paused_until_seconds{group}`, `wayline_filter_lookup_index_bytes` (0 while the index is being built), `wayline_filter_snapshot_version`, `wayline_filter_rules`, `wayline_filter_compile_seconds`, `wayline_list_entries{list}`, `wayline_list_source_bytes`, `wayline_list_last_success_timestamp_seconds`, `wayline_list_last_change_timestamp_seconds`, and `wayline_list_fetch_consecutive_failures`, each labeled `{list}`, and `wayline_list_manual_total{op,result}` (Check now and Refresh now run on the node). Inline lists (`rules = [...]`) are never fetched, so they have no `wayline_list_last_success_timestamp_seconds`. A list that is **disabled** (`enabled = false`) isn't exported at all: its fetch state is kept, so enabling it again brings the values back, but nothing alerts for a list nobody is fetching. The Helm chart has two alerts for a list that fails to refresh. `WaylineListStale` is for a list whose last good copy is over two days old and whose latest refresh failed:
```
(time() - wayline_list_last_success_timestamp_seconds > 172800)
  and on(instance, list) (wayline_list_fetch_consecutive_failures > 0)
```
Age alone isn't enough: a list with `refresh_secs` over two days is legitimately older than that between refreshes. `WaylineListNeverLoaded` is for a list that has never succeeded, which has a failure count but no last-success time:
```
(wayline_list_fetch_consecutive_failures > 0)
  unless on(instance, list) wayline_list_last_success_timestamp_seconds
```

What these alerts cover, so you know when to rely on them:
- `WaylineListStale` fires (after 30 minutes, with the chart's `for: 30m`) when the last success is over 48 hours ago **and** the latest refresh failed. It isn't a literal "failing for 48 hours": with the default `refresh_secs` (one day) it fires about a day after the first failed refresh, and for a list refreshed less often than every two days, shortly after its first failed refresh. The last good copy keeps blocking meanwhile.
- `WaylineListNeverLoaded` fires after an hour of failures (`for: 1h`) for a list that has never succeeded on that node: a new list with a mistyped URL, or a list whose data directory was empty (a pod restarted without a persistent volume) and whose source can't be reached. The failure count starts only once the first refresh, with its download attempts, has failed, so a node still on its first fetch doesn't count. After that a failing URL or file list is retried 5, 10, 20, and 40 minutes after its previous refresh started, then hourly. With fast failures the refreshes start about 0, 5, 15, 35, and 75 minutes after the first one (refreshes that time out stretch the gaps), so an hour of failures is four failed refreshes in a row. A network that is back in time for the refresh at about 35 minutes never alerts; one that returns later can start the alert at the hour, and it clears by itself when the next refresh (about 75 minutes after the first) succeeds. An inline list whose rules can't be loaded is reported the same way (it never exports a last success either); the retry times above are not promised for it.
- A list that succeeded once, however long ago, has a last-success time: it belongs to `WaylineListStale` and never to `WaylineListNeverLoaded`, so the two don't fire for the same list.
- A list **held** by `max_shrink_percent` isn't a failed refresh (its failure count stays 0), so neither alert covers it. The in-app alert rule `list_failing` reports it, and a list that has never loaded too, without the hour's wait.
- A **Refresh now** that fails isn't counted either: the failure count, and the retry times above, are what the scheduled refreshes made of them, so pressing it can't start, hasten or delay these alerts. Its error shows at once on the Lists page, in the health reason and in `list_failing`. After a failed press on a list that was fine and isn't held, the schedule refreshes it again 5 minutes later, so an error with a failure count of 0 ends within about 5 minutes of the press (plus the time that refresh takes): that refresh clears it if the source is back, or counts the failure, and the ladder above starts. A Refresh now that works clears the error and the failure count, and with them these alerts.
- A list that was failing when you disabled it stops alerting at once, since its metrics are no longer exported. If you enable it again and it still fails, the alerts start again.
- They are unrelated to the in-app `list_stale` (content unchanged for 30 days, see [Lists that stopped changing](#lists-that-stopped-changing)): that one is about a source that keeps answering with the same content.

### Lists that stopped changing
A list whose maintainer gave up can keep answering HTTP 200 with the same content forever: it downloads fine, so nothing fails, but it stops keeping up. A URL list whose content hasn't changed in 30 days is called **stale**:
- the **Lists** page says *unchanged for N days*, the health icon shows `list_stale` (degraded), and the alert rule `list_stale` can tell you;
- `GET /api/v1/lists` has `staleDays` for it.

Change the limit for every list, or for one that rarely changes on purpose (0 = never stale):
```toml
[filter]
stale_after_days = 30

[[list]]
name = "my-small-list"
url = "https://example.com/rarely-changes.txt"
stale_after_days = 0
```
Files and inline rules change when you change them, so they're never stale. The days count from the last time the content changed (identical downloads don't count), which is also `wayline_list_last_change_timestamp_seconds`.

### Trying a list first (shadow mode)
Not sure a list is safe for your network? Add it in **shadow mode**: it's downloaded and checked like any other, but never blocks.
```toml
[[list]]
name = "hagezi-ultimate"
url = "https://cdn.jsdelivr.net/gh/hagezi/dns-blocklists@latest/wildcard/ultimate.txt"
mode = "shadow"          # enforce (the default) or shadow
```
- **What you see:** the **Lists** page marks it *shadow*, and **Would have blocked** shows, per shadow list, how many queries it would have blocked, from how many devices, the names most often, and the last one. When those are names you want gone, change `mode` to `enforce` (or edit the list on the Lists page). `GET /api/v1/analytics/shadow-lists`, the MCP tool `shadow_lists`, and `wayline_list_shadow_hits_total{list}` have the same.
- **How:** shadow lists sit in the compiled snapshot but in no group's enforcing set. For each query answered normally, the telemetry thread asks the filter again with the device's group's lists plus its shadow lists; a block by a shadow list is counted. It respects groups (a shadow list only counts for groups that would use it), allow lists, and `$client`-style rules. It never runs on the query path; with no list in shadow mode it does nothing. A very busy server may skip some (dropped events are counted), never slow down. Counts start at each restart. In **explain**, a shadow list's rules say *shadow*.
- **Likely over-blocking** (on the same page, `GET /api/v1/analytics/overblocking`, the MCP tool `overblocking_suspects`): blocked names that someone seems to want. *Allowed soon after* counts devices that got the name answered within 10 minutes of a block (you paused blocking, or allowed it); *retry bursts* count devices asking for it 10 or more times within a minute while it was blocked (apps that break retry; ad libraries do too, so it's the weaker sign). With the lists that blocked them: candidates for an allowlist, or a sign a list is too aggressive.
- Names follow the query log's privacy level (hashed at 1 and above); devices aren't counted at 2 and above.
- Like every list, a shadow list is checked once the snapshot is compiled (a few seconds after start or a change): queries answered before that aren't counted. `wayline explain` marks its rules with `~`.

## Groups and devices
Decide which lists apply to which devices:
```toml
[[group]]
name = "kids"
lists = ["hagezi-pro", "family-extra"]   # omit `lists` to use every list
priority = 10                            # highest-priority group's settings win

[[group]]
name = "default"                         # optional: what unknown devices get
lists = ["hagezi-pro"]                   # (without it, unknown devices get every list)

[[client]]
name = "Kids tablet"
match = ["aa:bb:cc:dd:ee:01", "192.168.1.50", "id:kids-tablet"]
groups = ["kids"]

[[client]]
name = "Office"
match = ["10.0.5.0/24"]                  # no groups: its network's group, else "default"
```
- A device in several groups gets every list of all of them. Other settings, such as block mode, come from its highest-priority group.
- **How a query's device is recognized,** first match wins: client ID (`id:…`, from the DoH URL path `/dns-query/<id>` or the DoT/DoH server name `<id>.dns.example.com`) → MAC address, from a trusted router's EDNS option or from the MAC table (the kernel's neighbor table, then the MAC addresses your routers report: see below) → exact IP → the most specific CIDR → `default`.
- **MAC addresses** survive DHCP changes and IPv6 privacy addresses, which makes them the most dependable key for a home network. Where a query's MAC address comes from, in this order (the first that has one for the address wins):
  1. **The kernel's neighbor table** (ARP and IPv6 NDP), read every 60 s (`[clients] neighbor_refresh_secs`) while `[clients] neighbor_table` is on (the default). It only holds devices on the node's own subnets, and only with host networking (as on a Pi): in a container's bridge network or a Kubernetes pod, every query appears to come from the gateway.
  2. **The MAC addresses this node's routers report** ([Names from your router](#names-from-your-router-unifi-opnsense-mikrotik-fritzbox)): UniFi's connected clients, OPNsense's DHCP leases, MikroTik's bound leases, a FRITZ!Box's active hosts in its `client_subnets`.
  3. **The ones another full cluster member's routers report.** Every node asks the members it has a direct stream to for what their routers know (once a minute, and every 5 seconds, for two minutes at most, until a member that reads a router has answered). A full member is one the cluster's member registry lists and that is not a resolver pod: what a node says about itself doesn't count. Replicas connect to the primary; under automatic failover (`failover = auto`, with three or more voters) the nodes that can be promoted also connect to each other, and in the default `manual` mode they don't. **A resolver pod connects to the primary alone**, so a pod gets the primary's own router view, not a replica's. A router read only by a replica reaches the primary (and, under automatic failover, the other voters), not the pods: **put the router's key on the primary** (and on the node a failover would promote).

  With a router on this node or on a member it hears, a device is also recognized by MAC where the kernel can't see it: in Docker's bridge network (rootful Docker on Linux, which keeps the device's address; rootless Docker, Podman and Docker Desktop hide it), in Kubernetes with `externalTrafficPolicy: Local` (the Helm chart's setting, which keeps the device's address; a pod through the primary's router), and on other VLANs. A device that has no entry in either table is recognized by its address, network or `default`, as before.
- **When a router's MAC doesn't count.** The kernel's table always wins over a router for an address. The routers' lists are IPv4 only (a device's IPv6 queries are recognized by MAC only through the kernel's NDP table). A router's MAC for an address is left out, and the address recognized as it would be without it (by address, network or `default`), when:
  - the client is offline;
  - the router or two of its rows give the address more than one MAC, or one MAC at two or more addresses (a range extender or bridge that shares its MAC: its devices can't be told apart, so a device named by that MAC is recognized at none of them);
  - UniFi gives only the address the client had before, not the one it has now, or MikroTik a bound lease without its active address or MAC;
  - the row's MAC is empty, all zeros, or a multicast one;
  - the router hasn't answered for 15 minutes. While a device is named by its MAC, each router is read at least every 10 minutes whatever its `interval_secs` says, so an answer is never much older than that, and a read that fails is tried again every 15 seconds, well before the 15 minutes are up (a FRITZ!Box whose reads fail in its host entries, and a MikroTik router that refuses a read, wait longer between tries, 15 seconds growing to 4 minutes, and still get five tries inside the 15 minutes: see [Names from your router](#names-from-your-router-unifi-opnsense-mikrotik-fritzbox)). Another node's answer counts for 15 minutes too, and only if the node is listed in the member registry as a full cluster member (not a resolver pod, and not a node that merely says it is the primary) and runs this version.

  A router never makes a device: a binding only identifies a `[[client]]` that lists that MAC in `match`. This node's own routers come first: an address they bind is theirs. For an address they don't bind, another member's answer is used only if every member that has one agrees and none of them withholds it. A MAC a member withholds still counts toward "one MAC at two addresses". The rows of a router that has gone silent for 15 minutes do not: they never veto fresh data on any node, so a device that moved while such a router stays configured is recognized at its new address; the node that reads that router keeps the stale row's own address withheld, and no other node does. The kernel's table has no such rule: behind a MAC-translating extender it holds one MAC at every address behind it, and a device named by that MAC is recognized at all of them; the naming dialog flags such a MAC as shared (several IPv4 addresses with one MAC: a device's IPv6 addresses are its own, not an extender's) and doesn't preselect it.
- **A block on a device named by its MAC applies only while the MAC is vouched for.** A private address that changes, an extender, 15 minutes of router silence, a restart, or a pod that doesn't hear the router all send the device back to its address, network or `default`, and a block on its name stops applying (an allowance is just as lost). A restriction you must enforce belongs on its network's group (**Groups for your networks**), not on a MAC alone.
- **`[clients] router_macs`** (default `true`) turns the routers' MAC addresses off, leaving the kernel's table and EDNS MACs only. It's shared by the cluster and applied on reload. Set it to `false` only after every node is upgraded: an older replica refuses a shared configuration that has it (`shared configuration: unknown field …`; it keeps serving the last one it had), and an older build won't start with it in its own file. At the default the setting isn't written into what the primary shares, so older nodes aren't affected.
- **Mixed versions.** A node on an earlier version recognizes a MAC-only device through its kernel table alone. During a rolling upgrade, devices are recognized by router data once the node that reads the router (usually the primary) runs this version.
- If devices are named by MAC and no router MAC reaches a node, its log says so once, after a minute, and again only after MACs have come and gone: `devices are named by their MAC address, but no router MAC reaches this node: no router of its own is read here ... and no other full cluster member passes one on` (on a resolver pod: `... no router MAC reaches this resolver pod: a pod hears only the primary ...`). The text also names the other causes, because the same message comes from each of them: its router (or a member's, or the primary's) is silent, the members or the primary run an earlier version or haven't sent the member list yet, or the node refuses its configuration (a replica that refuses a configuration, with invalid files or a newer schema, keeps no member's bindings: it never writes the member list). A node whose configuration has no `[[router]]` is never told, in a cluster too (routers are shared settings, so a cluster with none gives every node nothing to read). The log also says when router MACs start and stop being used (`client identification: N addresses recognized by the MAC their routers report`).
- If your router forwards queries with dnsmasq's `add-mac`, trust it explicitly. Any device could send that option and impersonate another, so it's ignored by default:
  ```toml
  [clients]
  trust_edns_mac_from = ["192.168.1.1/32"]
  ```
  Set `strip-mac` in dnsmasq too: without it, an option a device sends goes through unchanged.
- If CoreDNS (or another forwarder that can send each client's address in EDNS Client Subnet, ECS) asks Wayline for its clients, trust its addresses explicitly. Any device could send that option and impersonate another, so it's ignored by default:
  ```toml
  [clients]
  trust_edns_ecs_from = ["192.168.1.10/32"]
  ```
  In CoreDNS, replace the option with the client's whole address, and leave `cache` out:
  ```
  . {
      rewrite edns0 subnet set 32 128
      forward . 192.168.1.53
  }
  ```
  In dnsmasq, set `strip-subnet` next to `add-subnet`: without it, an option a device sends goes through unchanged.
  ```
  add-subnet=32,128
  strip-subnet
  ```
  A client is named by one ECS option with a whole address (/32 for IPv4, /128 for IPv6) and scope 0. That address then selects the device, group, filters and Kubernetes workload, and is the one in the query log and statistics. If the option is missing, partial, repeated or invalid, or names an address that can't be a client (unspecified, loopback, multicast, `0.0.0.0/8`, `240.0.0.0/4`, `::/96`, or one the analytics keep for keys: `100::/64`, `100:0:0:1::/64` and `100:0:0:ffff::`), the query is the forwarder's own. So is every query of a forwarder outside `[access] allowed_networks`: it is refused under its own address. Before you turn it on:
  - **Trust goes by the sender's address.** On UDP, a host that can forge the forwarder's address can name any client, without seeing the answers. TCP or DoT from the forwarder (CoreDNS `force_tcp`), or a firewall rule that lets only the forwarder reach the port, is the stronger setup.
  - **What listing a forwarder allows:** that address can take any device's group, rules and zones, spend its rate-limit budget, and put false clients in the query log.
  - **List only the forwarders' own addresses**, and only forwarders that replace the option their clients send. Every address listed can claim to be any client: with a pod network in the list, every pod can, by asking Wayline directly. A network is a warning in `config check`, and `0.0.0.0/0` or `::/0` is refused. CoreDNS pods whose addresses change need fixed ones (`hostNetwork`, for example), or a NetworkPolicy that lets only them reach Wayline.
  - **Turn off CoreDNS's `cache` for what it forwards here.** It caches by name and type, not by client, so one client would get the answer filtered for another, and a cached answer never reaches the query log. Wayline caches anyway.
  - **Give the forwarder's own address the strictest group.** CoreDNS replaces only the first ECS option of a query. A client that sends two is treated as the forwarder, with the forwarder's group.
  - **The forwarder's address still decides** the access list, trust in `add-mac`, and the peer in dnstap. Its clients needn't be in `allowed_networks` themselves: for one that isn't, `explain` gives the answer through the forwarder and notes that the client is refused when it asks directly.
  - **Each client has its own rate limit**, the same one as when it asks directly. The forwarder has one for all the clients it names, ten times `[ratelimit] queries`, so that a new name for every query doesn't escape the limit. With more than about ten busy clients, raise `[ratelimit] queries`. Adding the forwarder to `exempt` lifts the shared limit too, and with it the limit on how fast the forwarder can name new clients; each client keeps its own limit either way.
  - **`ecs = "client"` sends the client's subnet**, not the forwarder's, and nothing for a client on a private address ([Client subnet](#client-subnet-ecs)).
  - **Test it from a device.** Through the forwarder, `dig +subnet=203.0.113.9/32 example.com`: the query log must show the device's own address, not 203.0.113.9, because the forwarder replaces the option.
  - **A client ID and a trusted EDNS MAC still come first.** List a forwarder in both `trust_edns_mac_from` and `trust_edns_ecs_from` only if it replaces both options.
  - The list is shared by the cluster and applied on reload. Set it only after every node is upgraded: an older replica refuses a shared configuration that has it (it keeps serving the last one it had), and an older build won't start with it in its own file. An empty list isn't written into what the primary shares.
- `$client=` rules match the device's name (`$client='Kids tablet'`), its client ID, or its IP or CIDR.
- A group can also send its questions to its own upstream servers (for example, a family-filtering resolver): see [Upstream servers per group](#upstream-servers-per-group).
- Changes apply on reload (`SIGHUP`). Metrics: `wayline_neighbors` (entries from the kernel's neighbor table, 0 while it isn't read), `wayline_router_macs{source="router"|"peer"}` (the bindings in use that this node's routers, and other full members' routers, report: 0 until a device is named by its MAC), and `wayline_router_macs_unsure` (bindings withheld, each address once).

### Devices recognized by client ID in the per-device views
A device with a client ID in its `match` (`id:…`) is one device in every per-device view, under its name, wherever its queries come from: behind a reverse proxy or a tunnel, every such device used to be one row (the proxy's address), and a phone that roams a row per network.
- **Where it shows:** the dashboard's top clients, **Clients → Last hour** (with a **client ID** tag), the heatmap, the rhythm, anomalies, new devices and new domains, the reliability attribution's clients, and `wayline_client_queries_total`. It is shown by its name, never by its ID: the IDs stay in the configuration views (`GET /api/v1/clients`, which needs `config:read`), while the analytics need only `analytics:read`. `wayline config check` warns when a device's name shows a client ID: one of its own or another device's (in any case, with or without `id:`, with Unicode hyphens for `-`), or an ID of 4 characters or more inside the name.
- **Every query of such a device counts under it,** whatever recognized it: its ID, its MAC address, or its address. Its queries recognized by an address no longer count under that address's row. A client ID nobody configured is recognized as before (by MAC, address, network), so made-up IDs add no rows.
- **A device with a client ID and a network** (a CIDR wider than one address in its `match`) keeps its addresses: each host of the network stays a row of its own, as before, so one ID can't merge a whole network into one row. `wayline config check` says so; to count the ID's queries as one device, give the ID a device entry without the network.
- **Give it by its name** wherever an address is taken (`client=Kids%20phone` for its top domains, the heatmap's `key`, `/api/v1/clients/{name}/rhythm` and `/identity`, MCP's `top_items`, `activity_heatmap` and `get_client_profile`). A client ID itself (`id:…`) is never accepted there: the answer (`422 client_id_given`) is the same whether or not a device has that ID.
- **The query log names the device on this node's own rows, and keeps the address each query came from** (the proxy's, for many of these devices). A row shows the device's name (`clientName`, with `byClientId` true in the API; a **client ID** tag on the Queries page) and, beside it, the address the query came from; that is where you check what the device row adds up. The name is found when the row is read, from the node's own history of which device each number was (see *After a restart* below), so nothing is stored in the log and nothing is added to a query. The tag says the device has a client ID: a row of such a device that was recognized by its address or its MAC is named too. Not named, so showing addresses as before: rows another node shipped here (the node that wrote a row names it, so a row that is named there shows an address once it has shipped), rows from before the history or from before the device had a client ID, the second around a change of the device list, and every row read at query-log privacy level 2 and above (a row written at a lower level and read at 2 shows its address; a row written at level 2 holds none). A device is its name: after a rename, or when a device is removed, its old rows are unnamed; when two devices swap names, old rows show under the name the other device holds now; and a new device that takes an old device's name shows that device's old rows. A `qlog/` that is restored or copied onto a node is read through that node's own history. A token restricted to a group sees a device's name on its group's old rows after the device has left the group (a row keeps the group it was logged with). The live view, dnstap, the event sinks and the exports keep addresses only. The reads from the log that take a device by name still refuse a device recognized by client ID, with the reason (`422 client_id_device_unsupported`; at privacy level 2 and above `privacy_level`): searching the query log by its name, the live view's client filter, a vqlog `client` condition, its day, a device's query flow, and the profile's recent queries; to search the log, give the address its queries came from, and read the name off the rows. Explain and drills act on an address and can't take such a device yet: an explanation asked for the address its queries come from describes the device and groups that address is recognized as, and a drill by that address leaves these devices' queries out of its report (they count under the device; a drill is refused when nothing else comes from that address).
- **Why? on such a row** doesn't explain the query: the row says the device has a client ID, not how the query was recognized, and the address in the log may be a proxy's or a tunnel's, so the drawer says that and shows the address the query came from. **Make a quick rule** stays, filled in for the device by its name; it isn't tried on the query log, whose addresses don't say which queries were the device's. A rule for the proxy's address would apply to every query from it, whatever the device is, and an allow beats a block at the same rank; if you type that address as the device (in any spelling of it), the form says so. This covers the rows that are named. The Live view's rows carry no device, and neither does any row that isn't named (shipped to another node, older than the history, in the second around a change, from an older node), so there **Why?** still starts from the address, with the note that a rule for an address applies to every device that connects from it.
- **Links that end in that refusal for now:** on the Anomalies page, a finding's **Show these queries** and **See the day**, and a new domain's link; the rhythm strip's domain links; and the Clients drawer's **Timeline**. These views don't mark such a device yet.
- **It is only as sure as the ID is secret:** whoever uses the ID is counted as the device (and gets its group). Keep IDs like passwords, and check the query log's addresses when a row looks wrong.
- **Privacy:** at query-log privacy level 2 and above no device is kept in the analytics, these included, and no row of the query log is named (a row written at level 2 holds no address and no number); reads by its name answer `privacy_level`. [Exclusions](running/monitoring.md#keeping-names-and-devices-out-of-the-log) leave queries out by domain or by the address they came from, so they can't leave one such device out yet; privacy level 2 is the way to keep none.
- **Renaming such a device** starts its per-device history afresh under the new name; the old name's rows leave the lists (a top list can then return fewer rows than its `limit` for a while). After the upgrade that brings this, and after each rename, each such device is a new device once: expect one new-device finding (and alert) per device.
- **Groups:** a device with a client ID and no `groups` of its own shows `default` in the last hour, even when its queries get their network's group; the last hour's group filter follows that label.
- **`wayline_client_queries_total`** names such a device by its name; a renamed device's earlier count is shown in `client="other"`, and its old slot stays taken until a restart. Don't name such a device `other`: it would share that label with the rest.
- **After a restart** the last two hours come back under these devices too: each node keeps `client-refs.json` in its data directory (which device each of its queries was, by time: numbers, times and keys, no IDs and no names; never copied to other nodes, backups or support packages). Without it, or with a file it can't read (said once in the log), those rows come back under their addresses. So do the rows logged after a start whose clock was behind the time the file last recorded (a board without a real-time clock that starts before NTP), until a start whose clock is past it. The node also holds this history in memory, and it is what names the query log's rows: a write that fails (said in the log) leaves the file behind, never the names, and the next change, or the next start, writes the whole history. A restart after a failed write names the rows since the unsaved change by the last saved span, as it does for the top lists, so a device that changed place meanwhile can show under the other device's name for those rows. After a crash, or after a run of a build that doesn't keep this history, the last span stays open over that time, and the rows of the last minutes can be named through the list that was last recorded.
- **A query whose source address is in `100::/64` or `100:0:0:1::/64`** (the prefixes the analytics use for Kubernetes workloads and for these devices; no real device has such an address) is counted under `100:0:0:ffff::`, never under a workload or a device.
- **In a cluster** a device's row adds up every node's queries. During a rolling upgrade, a node on an earlier version still counts the device's queries under the address they came from, so both rows show until every node runs this version; a node on an earlier version that serves the page shows the device's row by its name, without the tag. The rhythm and the identity ask the other nodes by the device's name: a node on an earlier version answers for the device's first configured address instead (its identity may then show a classification, and the rhythm adds that address's part) until it is upgraded.
- **An anomaly mute** that names such a device (or a group it is in) covers its row, even when its `match` has no address.

### Groups for your networks (VLANs)
A group can own networks: every device on them belongs to it, with no per-device setup. That
makes groups a way to see *which kinds of devices* make which traffic:
```toml
[[group]]
name = "IOT"
networks = ["192.168.2.0/24"]
color = "#22c55e"                        # optional: its color in charts and chips

[[group]]
name = "Surveillance"
networks = ["192.168.7.0/24"]

[[group]]
name = "Trust"
networks = ["192.168.10.0/24"]
```
- **Which group a device gets:** the group of the most specific matching network. A
  `[[client]]` entry with its own `groups` still wins. Naming a device (in the UI or with a
  `[[client]]` entry without `groups`) keeps it in its network's group. Devices outside every
  network are in `default`.
- **Filtering doesn't change** unless you give the group `lists`: a group without `lists` uses
  every list, like `default`.
- **A network belongs to one group:** the same CIDR in two groups is a configuration error,
  unless both groups apply at different sites (see [Several sites on one cluster](#several-sites-on-one-cluster)).
  Nested networks are fine; the most specific wins.
- **Where it shows:**
  - the dashboard's **Traffic by group** chart (in the Advanced view), and a group selector for its top lists;
  - each group's card on the **Groups** page: networks, queries and block rate over 24 hours,
    devices this hour, top names and top blocked;
  - a group chip on every query-log row, and a **Group** filter;
  - `group=` on `/api/v1/stats/top` and `/api/v1/queries`, and `byGroup` / `blockedByGroup` in
    timeseries buckets;
  - the metric `wayline_group_queries_total{group,status}`, a series for each group.
- **At most 63 `[[group]]` entries** (plus the implicit `default`): a configuration with more is refused.
- **In a cluster**, groups and networks are shared configuration, so every node attributes devices
  the same way, except for groups that apply at some sites only (next section).

### Several sites on one cluster
One cluster can serve several sites (homes, offices) that reuse an address range such as
`192.168.1.0/24`. Their devices have the same addresses, so one network can't say which group a
device is in. Give each site its own group for the range, with `nodes`:
```toml
[[group]]
name = "home1"
nodes = ["site:home1"]
networks = ["192.168.1.0/24"]

[[group]]
name = "home2"
nodes = ["site:home2"]
networks = ["192.168.1.0/24"]

[[group]]
name = "home1-rest"               # no networks: the default of the site
nodes = ["site:home1"]
```
- **A selector is `site:<name>`.** A node's site is the one it announced when it created or joined
  the cluster (its `[cluster] site` then): the one the Cluster page shows, and the one rollouts'
  `site:<name>` canaries and `scope=site:<name>` reads match. A node that is standalone, or hasn't
  joined yet, uses its own `[cluster] site`. Changing `[cluster] site` afterwards doesn't change
  the site: while a group has `nodes`, the node says so in its log, and in its health
  (`site_differs`). A site is matched without the spaces at its ends.
- **`nodes` and `networks` both have to match.** A group with `nodes` and no `networks` is the
  default of those sites: a device that no `[[client]]` entry with groups and no network group
  places gets it there, in place of `default`. A Kubernetes workload without a group of its own
  gets it too.
- **Decided when each node builds its groups**, so it costs nothing per query. No group is ever left
  out: the numbers the query log and the per-group statistics are kept under are the same on every
  node.
- **What is allowed:** the same network in two groups only when both have `nodes` and no site is in
  both; at most one default group per site; `default` itself can't have `nodes`. A mistake in a
  site's name shows on the Cluster page (the **group_sites** check): a `site:` no node announces
  gives its group to nobody (an ephemeral pod that left can make a site vanish until it is
  replaced), and a node whose site no group names has the groups without `nodes`.
- **`nodes` says where a network counts, not who may use the group.** A `[[client]]` with `groups`
  puts its device in them at every site, and a token restricted to a group acts at every site.
- **The group follows the node that answers.** Devices must reach their site's node with their own
  address: one LoadBalancer for each site, with `externalTrafficPolicy: Local`, announced from that
  site's node (with `Cluster` Kubernetes can send a query to a pod on another node, with another
  source address). A device that is moved to another site's LoadBalancer gets that site's group.
- **Address identity stays cluster-wide.** A `[[client]]` entry keyed by an address or network is
  the same device at every site (the configuration check warns about one inside a reused network),
  and per-device rows (top lists, a device's page) merge the sites' queries of one address. Name
  such devices by a client ID instead where you can.
- **MAC addresses that routers report identify devices only at the site of the router that listed
  them.** Inside a network that a group with `nodes` lists, a router's MAC list identifies no
  device; the configuration check warns about a site's default group while `[clients]
  router_macs` is on and a `[[client]]` is named by a MAC address, because the default lists no
  network.
- **Reads say which site they are for.** A device with no group of its own, at an address whose
  group depends on the site, has no one group. A site's default is also what a Kubernetes workload
  without a group gets, and a device named by client ID with none. Where a read decides who may see
  a device by its group, the device is in a group only when every site gives it that group:
  - `GET /api/v1/clients` (the Clients page) lists each site's group for such a device, and shows it
    to a token restricted to a group only then;
  - `GET /api/v1/stats/top?kind=clients&hour=rolling&group=` (the last hour's top clients of a
    group, which a token restricted to a group always reads) keeps such a device only then;
  - in `GET /api/v1/stats/top?kind=clients&group=` for the current or previous hour, a row is in the
    group's list because a node counted its query in the group, which each node decides for its own
    site; such a row names that group only.

  The list of the last hour and the Clients page, without a group, name every group an address
  gets at a site, once each. `explain` takes a `site` (`GET /api/v1/explain?site=`, and the MCP tool
  `explain_decision`): without one it answers for this node's site, says so, and lists every site's
  group; a site no group names is said. The change simulator decides each logged query with the
  group of the site of the node that logged it. The same routes serve the MCP tools that read them.
- **Set it only once every node runs a version that has it.** An older node refuses a configuration
  that sets `nodes` and keeps serving its last version. A write that sets `nodes` (the UI, the API
  and the MCP plan) warns, naming the members on an earlier version, and the sites it names that no
  member announces.
- **In Helm**, `resolvers.site` gives the resolver pods their site: a fixed `value`, or a
  `valueFrom` read for each pod, such as its node's name or its zone (see
  [Scaling in Kubernetes](running/kubernetes.md#scaling-in-kubernetes) for the forms, what a site
  decides for a pod, and what an empty one does): the controller keeps `cluster.site`.

### Upstream servers per group
Each group can send its questions to its own `[[upstream_group]]` instead of `default`: a
family-filtering resolver for the kids, a privacy resolver for the trusted network, or the
ISP's resolver for streaming boxes that care where they're answered from. Make the upstream
groups first, from [presets](#upstream-presets) or by hand:
```sh
wayline presets show cloudflare-family --proto tls --group family >> wayline.toml
wayline presets show quad9 --proto tls,https --group privacy >> wayline.toml
```
Then point groups at them:
```toml
[[group]]
name = "Kids"
networks = ["192.168.20.0/24"]
upstreams = "family"
priority = 10

[[group]]
name = "Trust"
networks = ["192.168.10.0/24"]
upstreams = "privacy"
```
- **In the UI:** Groups → Edit → **Upstream servers**. *(default)* means the `default` upstream
  group. The group's card shows the choice.
- **What wins,** most specific first:
  1. a `[[route]]` for a domain (`match_suffix`), such as `home.arpa` to your router, applies
     to every group, so local names keep working;
  2. a `[[route]]` with `match_group` naming the group (for example, only its `TXT`
     questions);
  3. the group's `upstreams`;
  4. `default`.
- **A device in several groups** (a network group plus a `[[client]]` group) goes where its
  highest-priority group with `upstreams` says.
- **Reverse lookups of private addresses** (`20.1.168.192.in-addr.arpa`) from the group's
  devices are answered here, not sent to its upstream servers: those are often a public family
  or privacy resolver, and these names describe your network. Only a `[[route]]` sends them
  somewhere. If the group's servers are your own resolver that knows these names, add a route
  for the group: see [Special names](#special-names).
- **Caching is per upstream group.** An answer one group got from its resolver is never served
  to a group that uses another, so a family resolver's answers stay with the family group.
- **Removing an upstream group** that a group (or a route) still uses is refused; pick other
  upstream servers for that group first.
- **Changes apply on reload** (`SIGHUP`, the UI, or the cluster's next version): a group's
  `upstreams` or `priority`, a new group with its own `upstreams`, or a renamed one. The
  upstream servers keep their health and open connections (unless the same change edits
  upstreams, upstream groups, routes, or listeners).
- No cost on cached answers: the choice is made only when a question goes upstream.

### Example: a home with VLANs
Networks, lists, schedules, and upstream servers combine. Each VLAN gets its own rules, and
every chart and log line shows which one a question came from:
```toml
[[group]]
name = "Trust"                    # laptops and phones
networks = ["192.168.10.0/24"]
lists = ["hagezi-pro"]
upstreams = "privacy"

[[group]]
name = "Kids"
networks = ["192.168.20.0/24"]
lists = ["hagezi-pro", "family-extra"]
blocked_services = ["tiktok", "fortnite"]
safe_search = true
schedules = ["bedtime"]
upstreams = "family"
priority = 10

[[group]]
name = "IoT"                      # TVs, plugs, cameras
networks = ["192.168.30.0/24"]
lists = ["hagezi-pro", "smart-tv"]
rebinding_protection = true

[[group]]
name = "Guest"
networks = ["192.168.40.0/24"]
lists = ["hagezi-light"]
block_mode = "nxdomain"
```
- IoT has no `upstreams`, so it uses `default`.
- To see the effect, filter the query log by group, or ask
  `from -24h | where group = Kids | top 10 upstream` (see
  [Analytics in one query](running/web-ui-api-and-agents.md#analytics-in-one-query-vqlog)).
- Devices must reach Wayline **with their own addresses** for their network to count: route
  the VLANs to it rather than through a forwarder that rewrites them (see
  [Seeing real client IPs](#seeing-real-client-ips)).

### Blocked services
Block a whole service for a group with one setting, without finding its domains:
```toml
[[group]]
name = "kids"
networks = ["192.168.20.0/24"]
blocked_services = ["tiktok", "roblox", "fortnite"]
```
- `wayline services list` (or `GET /api/v1/services`, or the Groups page) shows every service with the domains it blocks: social networks (TikTok, Instagram, Snapchat, ...), video and music (YouTube, Netflix, Twitch, Spotify, ...), games (Roblox, Fortnite, Minecraft, Steam, Xbox, PlayStation, Discord), messaging and AI chat.
- A service blocks its domains and everything under them, for that group only. A group that uses every list still doesn't get other groups' services.
- Blocks say which service did it: the query log shows the service, and the EDE text reads `blocked service TikTok`.
- In the UI: **Groups → Manage groups → Edit → Blocked services**.
- The catalog is part of the binary (`presets/services/*.toml`); services change with updates. To block one service's extra domain, add a quick rule.

### Rewrites
Answer a name differently for a group, for example a split-horizon name or a test server:
```toml
[[group]]
name = "default"

[[group.rewrite]]
domain = "nas.example.com"           # this name...
answer = "192.168.1.10"              # ...answered with this address (A, or AAAA for IPv6)

[[group.rewrite]]
domain = "*.dev.example.com"         # every name under dev.example.com
answer = "10.1.1.1"

[[group.rewrite]]
domain = "tv.example"
answer = "cdn.example.net"           # answered as a CNAME to that name, with its addresses
```
- An exact name wins over a wildcard; the most specific wildcard wins over others. A wildcard covers names under the domain, not the domain itself.
- An address rewrite answers the other address family and other record types with no data.
- Blocks still win: a blocked name isn't rewritten. For a name everyone should get, use [local records](#local-records) instead.

### Different answers per network (split horizon)
The same name can get a different answer depending on the network a device is on: the LAN gets a server's LAN address, the VPN its VPN address. Three settings join up: a group per network ([`[[group]] networks`](#groups-for-your-networks-vlans)), the group's [rewrites](#rewrites) for single names and wildcards, and a [zone](#local-zones) that only some groups see (`[[zone]] groups`) for a whole domain of their own:
```toml
# A group per network: every device on it belongs to the group.
[[group]]
name = "lan"
networks = ["192.168.2.0/24"]

[[group.rewrite]]                    # belongs to the group above
domain = "*.internal.example.org"    # every name under internal.example.org...
answer = "192.168.2.177"             # ...answered with the reverse proxy's LAN address

[[group]]
name = "vpn"
networks = ["10.10.0.0/24"]

[[group.rewrite]]
domain = "*.internal.example.org"
answer = "10.10.0.132"               # the same names, the proxy's VPN address

# A whole domain only the LAN sees: its records, and "no such name" for the rest.
[[zone]]
name = "lab.example.org"
groups = ["lan"]

[[zone.record]]
name = "printer.lab.example.org"
type = "A"
value = "192.168.2.20"

[[zone.record]]
name = "_ipp._tcp.lab.example.org"
type = "SRV"
value = "0 5 631 printer.lab.example.org"
```
- **Devices on other networks** get the public answer for `internal.example.org` names, and resolve `lab.example.org` normally.
- **A rewrite or a zone?** A rewrite answers with an address (A, or AAAA for an IPv6 address) or a CNAME, and leaves every other name to the upstreams. A zone holds any type local records support (A, AAAA, CNAME, PTR, TXT, MX, SRV), and answers "no such name" for names it doesn't have, so the groups that see it never send that domain to a public resolver.
- **One domain for several networks, as a zone:** one `[[zone]]` with the same `name` per group, each with its own records. A zone without `groups` for the same domain answers everyone else (the groups' own zones are used first); without one, devices outside those groups resolve the domain normally. The same zone twice for the same groups is a configuration error.
- **What answers first,** for one question: [local records](#local-records) (`[[record]]`, and names added in **Names on my network**), for every device; then the zones the device's groups see; then quick rules and blocking; then the rewrites of the device's highest-priority group. So don't also give a per-network name a local record, which every network would get, and remember that a blocked name isn't rewritten while a name in a zone is answered before blocking. A device in several groups sees the zones of all of them.
- **Devices must reach Wayline with their own addresses** for their network to count: a VPN that is routed, not hidden behind one address, and no forwarder that rewrites the sender (see [Seeing real client IPs](#seeing-real-client-ips)).
- **Check it** with `wayline explain nas.internal.example.org --client 10.10.0.5 -c wayline.toml`, or **Explain** in the UI, from an address on each network.
- **Where they are set:** zones in the configuration file (or Git); rewrites there too, or through `PUT /api/v1/groups/{name}` (its body is the whole group, with the same fields as `[[group]]`, `networks` and `rewrite` included, and it replaces a file's group of that name). The UI doesn't edit either yet: the Groups page shows each group's rewrites, and **Names on my network** lists the zones and the groups that see them. File changes apply on reload (`SIGHUP`).

### DNS64
For IPv6-only devices behind a NAT64 gateway: names without an IPv6 address get one made from their IPv4 address (RFC 6147), so the gateway can reach them.
```toml
[[group]]
name = "ipv6-only"
networks = ["2001:db8:64::/64"]
dns64 = true
# dns64_prefix = "64:ff9b::/96"     # the default (well-known prefix); your NAT64's /96 otherwise
# dns64_exclude = ["2001:db8:bad::/48", "198.51.100.0/24"]
```
- An AAAA question with no AAAA answer is asked again as A, and each A record becomes an AAAA in the prefix (`192.0.2.33` → `64:ff9b::c000:221`); CNAMEs come along. Names that have real AAAA records are left alone.
- Only for the group's devices, and never for clients that set CD (they validate DNSSEC themselves, and made-up records don't validate).
- Check it with `dig AAAA ipv4only.arpa`: through DNS64 it answers `64:ff9b::c000:aa` and `64:ff9b::c000:ab`.
- Addresses that can't work through NAT64 (`0.0.0.0/8`, `127.0.0.0/8`, `169.254.0.0/16`) aren't turned into AAAA.
- **Exclusions** (`dns64_exclude`, RFC 6147 §5.1.4): IPv6 addresses in these networks count as missing, for names whose IPv6 addresses your devices can't reach (a broken tunnel, a provider's unreachable range); the name gets made-up AAAA records instead, or keeps its other real ones. IPv4-mapped addresses (`::ffff:0:0/96`) are always excluded. IPv4 networks listed here are never turned into AAAA, so those destinations stay unreachable from IPv6-only devices.
- **Reverse lookups** for addresses in the prefix follow the IPv4 address: `dig -x 64:ff9b::c000:221` answers with a CNAME to `33.2.0.192.in-addr.arpa` and that name's PTR (RFC 6147 §5.3.1). Private IPv4 addresses inside the prefix get NXDOMAIN locally, as their in-addr.arpa names would.

### No IPv6 addresses for a group
The opposite of DNS64: a network whose IPv6 is broken or half set up (pages hang, then fall back to IPv4). Answer the group's IPv6 (AAAA) questions with nothing, so its devices use IPv4 at once:
```toml
[[group]]
name = "guest"
networks = ["192.168.50.0/24"]
filter_aaaa = true
```
- AAAA questions get NOERROR with no records, from Wayline itself (no upstream asked); A and every other type are unchanged. The query log shows them as `special`.
- Your [local records](#local-records) and zones still answer AAAA (you configured those addresses), and blocked names stay blocked.
- HTTPS records (type 65) can still carry IPv6 hints, which some browsers use; this setting leaves them alone.
- Not with `dns64` (which makes AAAA answers on purpose). In the UI: **Groups**, edit the group, *No IPv6 addresses* (Advanced view).

### Rebinding protection
A website can make your browser attack devices on your network by pointing its own name at a private address (DNS rebinding). Turn on the protection per group:
```toml
[[group]]
name = "default"
rebinding_protection = true                   # refuse private answers for public names
rebinding_allow = ["plex.direct", "home.example.com"]   # names allowed to answer private addresses
block_answer_ips = ["203.0.113.0/24"]         # answers in these networks are refused for any name
```
- With `rebinding_protection`, answers in private (10/8, 172.16/12, 192.168/16, fc00::/7), loopback, link-local, CGNAT (100.64/10), and unspecified ranges are blocked, with the block answer and the reason in the query log. Your [local records](#local-records) and domains with a `[[route]]` (conditional forwarding to your router or AD server) are never affected.
- `block_answer_ips` refuses answers in any network you list, whatever the name (a known-bad range, or your own WAN address).
- Cached answers are checked too, and a paused group isn't filtered.

### Safe search
Make search engines show only safe results for a group, whatever the browser's settings:
```toml
[[group]]
name = "kids"
networks = ["192.168.20.0/24"]
safe_search = true
youtube_restrict = "strict"                 # or "moderate", or "off" to leave YouTube alone
```
- Google (every country domain), Bing, DuckDuckGo, Yandex, and Pixabay answer as a CNAME to their own safe-search service (`forcesafesearch.google.com`, `strict.bing.com`, ...), with that service's addresses, so the engine enforces it. YouTube gets Restricted Mode (`restrict.youtube.com`, or `restrictmoderate.youtube.com`).
- HTTPS records for those names get no data, so browsers use the safe-search addresses rather than hints for the normal ones.
- It applies to the group's devices only; the table is part of the binary (`presets/safesearch.toml`).
- Browsers using their own encrypted DNS bypass it (as they bypass all filtering): Wayline answers `use-application-dns.net` with NXDOMAIN so Firefox turns its own DoH off.
- In the UI: **Groups → Manage groups → Edit → Safe search**.

### Schedules
Change a group's filtering by the time of day and the day of the week: block everything at bedtime, or add a list or a service only at certain times.
```toml
[[group]]
name = "kids"
networks = ["192.168.20.0/24"]
schedules = ["bedtime", "school-hours"]

[[schedule]]
name = "bedtime"
action = "block_all"                        # everything is blocked during the windows
tz = "Europe/Berlin"                        # default: the system's time zone
window = [
  { days = ["sun", "mon", "tue", "wed", "thu"], start = "21:00", end = "07:00" },
  { days = ["fri", "sat"], start = "22:30", end = "08:00" },
]

[[schedule]]
name = "school-hours"
action = "block_services"                   # or "enable_lists" with `lists = [...]`
services = ["tiktok", "youtube", "roblox"]
window = [{ days = ["weekdays"], start = "08:00", end = "15:00" }]
```
- **Windows** are weekly: the days they start on (`mon` … `sun`, `weekdays`, `weekends`, `daily`) and local `HH:MM` times. An end at or before the start runs past midnight, so `21:00`–`07:00` on Sunday covers Sunday night into Monday morning.
- **`block_all`** blocks every name for the group (the answer says `blocked by schedule bedtime`). Quick allow rules still win, so a homework site can stay reachable, and local names (`nas.home.arpa`) still answer. Pausing a group's blocking pauses its schedules too.
- **`enable_lists`** and **`block_services`** add lists or services during the windows. A list a schedule turns on is off outside its windows for every group, even one that uses every list, unless a group names it in its own `lists`.
- Schedules are checked every 15 seconds, so a window starts or ends within 15 s of its time. No query does any time maths, and nothing is recompiled.
- The Groups page shows each group's schedules and which are **on now**; the query log shows blocks as **schedule**.
- **In the UI:** **Groups → Schedules** adds, changes, or removes schedules (windows one per line, like `weekdays 21:00-07:00`), and a group's editor picks the schedules it follows. Through the API: `PUT`/`DELETE /api/v1/schedules/{name}` with the same fields as `[[schedule]]` (agents need `config:write:groups`, and AI agents can plan one with the MCP tool `plan_set_schedule`).

### Supported routers
Wayline reads your router's client list so devices show up by name. For a device named by its MAC address, the list also lets the device keep its name, groups and rules when the router gives it another address. Four router types are supported:

| | UniFi | OPNsense | MikroTik | FRITZ!Box |
|---|---|---|---|---|
| `type` | `unifi` | `opnsense` | `mikrotik` | `fritzbox` |
| What it reads | the connected clients, plus the offline ones seen within `offline_days` (30 by default; 0 for none; at most 365) | the DHCP leases (Dnsmasq, Kea or ISC) | the DHCP server's leases (RouterOS 7.1+, REST API): the bound ones (at most 1,024), plus the static ones not bound now, seen within `offline_days` | the active IPv4 hosts in your `client_subnets`: signed in, the whole host list at once (at most 1,024 hosts); without a sign-in, one TR-064 request per host the box lists, active or not (a box that lists more than 1,024 isn't read) |
| Names | your UniFi alias, else the host name | the lease's host name (else its description) | the lease's comment (its first line), else the host name | the host name the box reports |
| MAC addresses identify devices (`[clients] router_macs`, on by default) | yes, for the connected clients at their current address (an offline one only names its address) | yes | yes, for the bound leases at their active address (an offline static lease, or a bound one reported without its active address or MAC, only names its address) | yes |
| Sign-in | an API key (Network 9+), or a local read-only user | an API key and secret | a RouterOS user (`username`, `password_file`) in a group with the read, api and rest-api policies; not an API key, and no `:` in the username | optional: a user of the box (`username` and `password_file`) reads the whole host list at once; without one, the box must allow the host reads without credentials (turn on LAN access for applications (TR-064) on the box) |
| Set up in | the web UI (**Clients → Discovered → Routers**) or the configuration file | the web UI or the configuration file | the web UI or the configuration file | the web UI when it is signed in (a user and its password); a box without a sign-in is set up in the configuration file only |
| Address | `https://` (plain `http://` works from the configuration file, with a warning); a self-signed console needs `tls_ca` and `tls_server_name` | `https://` (plain `http://` works from the configuration file, with a warning); a self-signed certificate needs `tls_ca` | `https://` (the `www-ssl` service; plain `http://`, the `www` service from RouterOS 7.9, works from the configuration file, with a warning), scheme, host and port only | `http://` or `https://` in the configuration file, scheme, host and port only (the example below uses port 49000); the web UI takes `https://` for a sign-in |
| Several of them | one entry per console and site (`site`) | one entry per firewall | one entry per router | one entry per box, each with its own `client_subnets` |
| In a cluster | one node reading it is enough; keep its key on the primary (and, for a failover, on the node that would take over) | the same | the same; resolver pods don't read it, and get what it says from the primary | every node that serves DNS reads it itself, as there is no key to place; resolver pods don't, and get what it says from the primary |

- Read every `interval_secs` (300 by default), and at least every 10 minutes while a device is named by its MAC. A router that doesn't answer keeps its last list and is asked again after 15 seconds (a FRITZ!Box that fails inside its host list, or after the password was sent, and a MikroTik router that refuses a read, wait 15, 30, 60 and 120 seconds, then every 240). After 15 minutes without an answer, its list still names devices but no longer recognizes them by MAC.
- A router's list recognizes devices at IPv4 addresses only for now (a device's IPv6 queries are recognized by MAC only through the kernel's NDP table). A router gives an address and a MAC: a host name never recognizes a device.
- Names you give devices win, then the router's, then mDNS, then [reverse DNS](#names-from-reverse-dns) when it's on.
- The configuration check warns about every router read over plain `http://`, whatever its type: keep the route to such a router private (your LAN or a VPN).
- In a Mesh, point a FRITZ!Box entry at the Mesh Master.
- Before going back to an earlier version, remove the FRITZ!Box entry: an older node doesn't start with it in its own file, and an older replica takes no further shared change until it is upgraded.
- In a cluster, upgrade every node before adding a MikroTik router: `[[router]]` is shared, and a node on an earlier version refuses a shared configuration with `type = "mikrotik"` (it keeps serving the last one it had). Remove it before going back to an earlier version: an older node with it in its own file doesn't start, and an older replica takes no further shared change until it is upgraded.
- Not on the list? [Open an issue](https://github.com/miguellzzz72-source/wayline/issues) naming the router you use. A router type only reads the router's client list, so each one is small.
- **A DHCP server on another host that Wayline can't read** (a `dnsmasq` on an access point or a second router) pushes its leases instead: `POST /api/v1/dhcp/leases` with the whole lease list and a `source` name replaces that source's last set. A lease stops naming its address when it ends, a set not pushed within 15 minutes stops identifying devices, and one not pushed within an hour (or after a restart: sets are held in memory) is forgotten. Its host names always name devices; its MAC addresses identify devices only when `[clients] dhcp_push_sources` lists the source (set it only once every node runs this version), and the answer says which (`identifies`). A router that answers wins an address from a pushed one. At most 8 sources, 2,048 leases across them, 1 MiB a push. Use an agent token with the `dhcp:push` scope on the DHCP host (it can push leases and nothing else; an operator's token works too), one for each DHCP host: the list names sources, it does not tie a token to one, so any push token can push under any listed name and trust it as much as its host; a listed source can bind any IPv4 address, as a router can. Keep the DHCP host's clock right: lease ends are absolute times. In a cluster, push to one full member (the primary's address): the other members learn the names through the device-name exchange within about a minute, and a full member takes the MACs of a listed source too; a node that did not get the push does not hold the set. A script for `dnsmasq`'s lease file is in [OpenWrt](openwrt.md#pushing-leases-from-another-host).
- **A `dnsmasq` on the same host as the node** is read from its lease file, with no token and no script: [Names from dnsmasq's lease file](#names-from-dnsmasqs-lease-file) (`[[dnsmasq_leases]]` in the node's own configuration file, node-local).

The next section, [Names from your router](#names-from-your-router-unifi-opnsense-mikrotik-fritzbox), covers each type in full.

### Names from your router (UniFi, OPNsense, MikroTik, FRITZ!Box)
Wayline doesn't hand out addresses: your router's DHCP does that, and Wayline can read its client list, so devices show up by name.

**FRITZ!Box via TR-064:**

```toml
[[router]]
name = "site-a"
type = "fritzbox"
url = "https://192.168.40.1:49443"                    # TR-064 over TLS
client_subnets = ["192.168.40.0/24"]
username = "wayline"                                 # a user of the box (System → FRITZ!Box Users)
password_file = "/etc/wayline-secrets/site-a/password"
tls_ca = "/etc/wayline/site-a.pem"                   # the box's own certificate (self-signed)
tls_server_name = "fritz.box"                         # the name in it

[[router]]                                            # or, without a sign-in (configuration file only)
name = "site-b"
type = "fritzbox"
url = "http://192.168.50.1:49000"
client_subnets = ["192.168.50.0/24"]
```

**Signed in** (a user and its password; the box asks for HTTP Digest), the whole host list comes in one file (`X_AVM-DE_GetHostListPath`), so a box read over a VPN takes a few requests, not one per host. Give it a user of the box that may read its settings, over `https://…:49443` (the TR-064 port with TLS). The box's certificate is self-signed, marked as a CA, and names `fritz.box`: Wayline accepts it as the box's own when it is an exact copy of the one in `tls_ca` (a router's `tls_ca` only; that copy is accepted whatever its dates, so when the box makes a new certificate, save the new one). Save it (`openssl s_client -connect 192.168.40.1:49443 </dev/null | openssl x509 > site-a.pem`) as `tls_ca` and set `tls_server_name` to the name in it (`openssl x509 -in site-a.pem -noout -ext subjectAltName`). A signed-in box can also be added in the UI or the API like UniFi and OPNsense (below): the password is pasted and kept like their keys. A list longer than 1,024 hosts fails the read and keeps the last list.

**Without a sign-in:**
Add a separate entry for each router, with distinct client subnets. Enable LAN access for applications (TR-064) on the FRITZ!Box. From the Wayline host, verify that `<url>/tr64desc.xml` is reachable over the LAN or private VPN. The host count and per-host read actions require no extra TR-064 rights. This source supports endpoints that allow those reads without credentials. Keep the API on the private network. For HTTPS, configure certificate trust as for other router sources.

Only active IPv4 entries in the listed networks are used. In a Mesh, configure the Mesh Master for clients it reports. `[clients] router_macs` is on by default: while a device is named by its MAC, this list identifies devices (as UniFi's, OPNsense's and MikroTik's do); `[clients] router_macs = false` keeps it to names. List only the networks behind the box: the configuration check warns about a network wider than /16 or outside the private ranges (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16). In a cluster, upgrade every node before adding a FRITZ!Box: `[[router]]` is shared, and a node on an earlier version refuses a shared configuration with `type = "fritzbox"` (it keeps serving the last one it had). Remove the FRITZ!Box entry before going back to an earlier version: an older node with it in its own file doesn't start, and an older replica takes no further shared change until it is upgraded. The URL is the scheme, host and port only. A box read without a sign-in is configuration-file only: the router API and the UI take a FRITZ!Box only with a username and its password. Only full cluster members read a FRITZ!Box (not resolver pods); the other nodes hear what it says from them.

Without a sign-in, each host is one request (5 seconds each, 2 minutes for the whole list, at most 1,024 hosts; more fails the read and keeps the last list). A FRITZ!Box keeps its own `interval_secs` (300 by default; at most 600 seconds while a device is named by its MAC) even while another router is failing and asked again every 15 seconds. A FRITZ!Box whose reads fail only before the host entries (at `tr64desc.xml` or `GetHostNumberOfEntries`; signed in, at `X_AVM-DE_GetHostListPath` before the box is sent the password, when it asks for no HTTP Digest, say) is asked again every 15 seconds. Once a read since its last answer has failed in the entries (each such read reads every host; signed in, in the host list, or anywhere after the box was sent the password: a refused password, a user without the right, a box that doesn't answer), it is asked again after 15, 30, 60 and 120 seconds, then every 240 seconds (never later than its own `interval_secs`, except after a failed sign-in, whose waits aren't cut to the interval: a wrong password is tried at most 19 times in the first hour by each full member that holds it, then every 240 seconds), until a read succeeds: a failure before the entries in between doesn't shorten the wait, and neither does a change of the box's other settings (fixing its TLS settings, say), while a new `url`, `client_subnets`, `username` or `password_file` is read at once (a password pasted again in the UI is saved as a new file; a password file edited in place waits for the next try, at most 240 seconds). What the box sends is held to size limits (256 KiB for `tr64desc.xml`, 16 KiB for each answer): a description or count over them fails the read and keeps the last list, and a host entry over the size limits, or one whose answer can't be read (not UTF-8, not XML), leaves out only that entry (the node logs it once, at info); a read that leaves out every entry fails and keeps the last list. A host name longer than 253 bytes isn't kept (the device is listed by its address). Signed in, the host list file has 30 seconds of its own (each SOAP request has 5) and may have 4 MiB and its XML 8,192 attributes and 131,072 nodes (over that, or later, the read fails); a row over 16 KiB, or not UTF-8, is left out like an entry, and a list that isn't XML, or isn't a host list (an error page, say), fails the read and keeps the last list (an empty list is still a list). A failed read's log line names the step: `tr64desc.xml`, `GetHostNumberOfEntries` or `GetGenericHostEntry <n>`; signed in, `X_AVM-DE_GetHostListPath` or `host list`. A plain `http://` URL isn't authenticated: the configuration check warns, and while its list identifies devices by MAC the node logs a warning too, so keep the route to the box private (LAN or VPN). Changing `client_subnets` drops the box's list when that round of reads ends (the box is read again in it); the next read brings it back.


Advertise Wayline as the client DNS server (FRITZ!Box **Local DNS server** in the LAN DHCP settings where supported), or set DNS directly on clients. Check the query log for their original LAN IPs. When the router forwards queries under its own IP, those queries have a router-level identity and policy.

**In the UI (admins):** **Clients → Discovered → Routers → Add router**. Pick UniFi, OPNsense, MikroTik or FRITZ!Box, give its `https://` address, and paste the API key (for OPNsense, the key and the secret; for MikroTik, or UniFi without a key, a username and password; for a FRITZ!Box, a username and its password, and its client networks). Wayline saves each pasted value to a new file only it can read, `secrets/router-<name>.<key>.<random>` in the data folder (mode 0600, folder 0700), and never shows it again; the router's row says **key saved**. Editing the router later keeps the key unless you type a new one, except that changing the address, the type, the site, or the TLS settings needs the key typed again, so a saved key isn't sent to a router address or TLS setting other than the one it was entered with (where a host name resolves is another matter: see the next points). A router added or changed is read within 5 seconds after the reads in progress end, and a removed router's names go after the next round of reads, without a restart.
- **Only administrators** add, change, or remove routers: their own sign-in or an admin API token. Agent tokens can't, whatever scopes they hold. Others see the routers without their key files or user names, and whether each key is saved.
- **Paste the key; don't name a file.** The UI and the API take the key itself. A key that lives in a file elsewhere (a Docker secret in `/run/secrets/`, a Kubernetes Secret through the chart's `secretMounts`) is named in the configuration file instead.
- **`https://` only for a pasted key** (or a loopback address such as `http://127.0.0.1`): over `http://` the key could be read on the way. A self-signed console works over `https://` with `tls_ca` and `tls_server_name`, below.
- **With "Don't check the certificate", give the address as a number** (`https://192.168.1.1`, not a host name): with the certificate unchecked, whoever can change where the name resolves (a local name or a forward on this resolver, say) could choose who receives the key. A host name works with the certificate checked (`tls_ca` and `tls_server_name`).
- **The request key.** Changes sent with an `Idempotency-Key` keep a hash of a pasted key, keyed with `secrets/.request-key` in the data folder (made on the first start). On a filesystem without hard links (some SMB or FUSE volumes) that file can't be made: the node logs a warning at every start and uses a key for that run only, so a retry after a restart gets 409 instead of the first answer.
- **Open the UI over `https://` to paste a key.** On a plain-HTTP page reached from another machine, what you paste crosses the network unencrypted; the Routers editor says so ("You are on a plain-HTTP page..."). A page on the machine itself (`http://127.0.0.1`, `http://localhost`) doesn't leave it.
- **A pasted key is on the node that saved it,** the primary. It isn't copied to other nodes, and it isn't in backups. After a restore on another machine, or a failover to another primary, the router says **key missing: enter it again**, and isn't read there until an administrator pastes the key again on the node that takes configuration changes. A key kept in `/run/secrets/` or `/etc/wayline-secrets/` on every node (below) needs no re-entry. Each node removes the key files it saved once no router names them (a key replaced or a router removed): only files in the data folder's `secrets/` itself that are named like the ones it makes (`router-<name>.<key>.<random>`) and listed in its `secrets/.written`, plus the temporary files a stopped write left there (`.written.<random>.tmp`, `.request-key.<random>.tmp`) once they are ten minutes old. Anything else there (an alert's token file, `.request-key`) is never removed. While a router entry in `state.db` can't be read (a hand edit), no key file is removed, and each try logs "router keys: the sweep of key files no router names didn't run".
- Through the API: `PUT`/`DELETE /api/v1/routers/{name}` with the fields below, plus `api_key`, `api_secret`, or `password` instead of their files. `GET /api/v1/config/entries?kind=router` lists them, with each key's status in `credentials` as the node that answered sees it: `saved`; `missing` (enter it again); `file_missing` (a key file a platform mounts or a config file names isn't there: put the file there); or `not_used` (a file there that that node doesn't send for that router). A router without its key is refused by the name to paste (`api_key`, `api_secret`, `password`).
- In a cluster, upgrade every node before adding routers in the UI: an older primary refuses a router change a replica sends it.

**In the configuration file:**
```toml
[[router]]
name = "udm"
type = "unifi"                         # UniFi OS consoles (UDM, UCG, Cloud Key) and the Network application
url = "https://192.168.1.1"            # the classic Network application: https://controller:8443
api_key_file = "/etc/wayline-secrets/udm/api_key"   # UniFi Network 9+ (Settings → Control Plane → Integrations)
# username = "wayline"                # or a local read-only user...
# password_file = "/etc/wayline-secrets/udm/password"
# site = "default"
# offline_days = 30                    # also name clients that are offline now, if UniFi saw them this recently (0: only connected ones)
tls_ca = "/etc/wayline/udm.pem"       # the console's own certificate (self-signed)
tls_server_name = "unifi.local"        # the name in it (UniFi consoles name themselves unifi.local)

[[router]]
name = "firewall"
type = "opnsense"
url = "https://opnsense.lan"
api_key_file = "/etc/wayline-secrets/firewall/api_key"     # System → Access → Users → API keys
api_secret_file = "/etc/wayline-secrets/firewall/api_secret"

[[router]]
name = "mikrotik"
type = "mikrotik"                      # RouterOS 7.1 or later (the REST API)
url = "https://192.168.88.1"           # the www-ssl service
username = "wayline"                  # a read-only RouterOS user (below)
password_file = "/etc/wayline-secrets/mikrotik/password"
tls_ca = "/etc/wayline/mikrotik-ca.crt"   # the CA that signed the router's certificate (below)
# tls_server_name = "router.lan"       # when the certificate doesn't name the address in url
# offline_days = 30                    # also name static leases that aren't bound now, seen this recently
```
- UniFi: the connected clients, plus the offline clients UniFi still knows (its client history and configured clients), named by the alias you gave them in UniFi, else their host name. An offline client is one UniFi saw within `offline_days` (30 by default; 0 for only the connected clients; at most 365), and at most the 1,024 most recently seen are kept. It is listed only when it has a name, at its last or fixed address, and never over a connected client's address. It names the device in the query log, but it doesn't count as seen for device identification. A console without the client history (Network before 7) gives the configured clients. OPNsense: the DHCP leases (Dnsmasq, Kea, or ISC, whichever is running). MikroTik: the DHCP server's leases (every server on the router), read from `/rest/ip/dhcp-server/lease`. A bound lease is a connected device, at the address it holds now; a static lease that isn't bound now is an offline device, kept like UniFi's (named, seen within `offline_days`, at most 1,024, never over a connected device's address). A lease is named by its comment (the first line), else the host name the device sent; disabled leases, and dynamic leases that aren't bound, are skipped.
- MikroTik setup (RouterOS 7, in a terminal on the router):
  1. A read-only user for Wayline: `/user group add name=wayline-read policy=read,api,rest-api` then `/user add name=wayline group=wayline-read password=<a long password>` (add `address=` to accept it only from the nodes that hold the password, comma-separated: the primary and the node a failover would promote, such as `address=192.168.1.10/32,192.168.1.11/32`; a node that isn't listed is refused with HTTP 401). Put the password in `password_file`, or paste it in the UI. Every read sends this user's password (HTTP Basic); RouterOS logs a sign-in when it opens a session (about every 10 minutes while the password works) and each one it refuses.
  2. The REST API is served by the `www-ssl` service (HTTPS), which needs a certificate. A local CA and a certificate for the router: `/certificate add name=wayline-ca common-name=wayline-ca key-usage=key-cert-sign,crl-sign days-valid=3650`, `/certificate sign wayline-ca`, `/certificate add name=router-https common-name=router.lan subject-alt-name=IP:192.168.88.1,DNS:router.lan key-usage=digital-signature,key-encipherment,tls-server`, `/certificate sign router-https ca=wayline-ca`, then `/ip service set www-ssl certificate=router-https tls-version=only-1.2 available-from=192.168.1.10/32,192.168.1.11/32 disabled=no` (`tls-version` and `available-from` are optional: TLS 1.2 only, and only the nodes that hold the password; older RouterOS versions call `available-from` `address`). That list also limits WebFig over HTTPS to those nodes, and a node that isn't in it has its connection closed: Wayline sees no answer, not an HTTP 401. Use the router's own address in place of 192.168.88.1. The binary `api` service can stay disabled (`/ip service disable api`): the REST API doesn't use it. Set the router certificate's `key-usage` as shown: without it, RouterOS gives the certificate every usage, including the right to sign other certificates. The router certificate is valid for 365 days (RouterOS's default `days-valid`): before it expires, sign a new one with the same CA and set it on `www-ssl`; `tls_ca` stays as it is.
  3. Give Wayline the CA, so it can check the router's certificate:
     - Export it on the router: `/certificate export-certificate wayline-ca` (or, in WinBox or WebFig, **System → Certificates**, select `wayline-ca`, **Export**, leaving the passphrase empty). This writes `cert_export_wayline-ca.crt`, a PEM file holding the CA's certificate only (no private key), to the router's **Files**.
     - Copy it to your computer: in WinBox, open **Files** and drag the file onto your desktop; in WebFig, open **Files** and click the file's **Download**; or from a terminal, `scp admin@192.168.88.1:cert_export_wayline-ca.crt mikrotik-ca.crt` (RouterOS's SSH service serves its files).
     - Put it on the machine that runs Wayline, where the `wayline` process can read it, for example `/etc/wayline/mikrotik-ca.crt`. In Docker, put it in a folder mounted into the container and use the path as the container sees it (with the config folder mounted as `-v /mnt/user/appdata/wayline/config:/etc/wayline:ro`, the file `/mnt/user/appdata/wayline/config/mikrotik-ca.crt` is `/etc/wayline/mikrotik-ca.crt`).
     - Name that path as the router's `tls_ca`: in the UI, the router's **Console certificate** field; in `wayline.toml`, `tls_ca = "/etc/wayline/mikrotik-ca.crt"`. It is a path, not the file's contents, and the file is read on each node that reads the router.

     With the router's address in its certificate (`subject-alt-name=IP:…` in step 2), `url = "https://192.168.88.1"` is verified as is; if the certificate only names `router.lan`, set `tls_server_name = "router.lan"`. `tls_insecure_skip_verify = true` (**Don't check the certificate**) also works without any file, but anything on your network could then pose as the router and receive the password.
  4. Check it from another machine: `curl --cacert mikrotik-ca.crt -u wayline https://192.168.88.1/rest/ip/dhcp-server/lease` (with the file from step 3) lists the leases as JSON. An HTTP 401 is the username, the password, the group's `rest-api` and `api` policies, or the user's `address`; a 403 is the REST API turned off for that service (`www-ssl`, or `www`); a 500 is a group without the `api` or `read` policy; a 404 is RouterOS before 7.1. A failed read's log line says the same.

  The plain `www` service (`http://`) serves the REST API from RouterOS 7.9. It works too, but sends the password unencrypted on every read; Wayline warns about it.
- **How a MikroTik router is read.** Each read is one request, and it carries the password (HTTP Basic). So a MikroTik router keeps its own `interval_secs` (300 by default; at most 600 seconds while a device is named by its MAC), as a FRITZ!Box does, even while another router is failing and asked again every 15 seconds. A read the router answers with anything but its lease list (a refused password, a group without the policies, an error page) is tried again after 15, 30, 60 and 120 seconds, then every 240 seconds, whatever its `interval_secs`: a wrong password is tried at most 19 times in the first hour by each node that holds it, then every 240 seconds. A read that gets no answer (the router unreachable, a TLS error, nothing within 15 seconds) waits the same way, but never longer than its `interval_secs`. A new `username` or `password_file` is tried at once (a password pasted again in the UI is saved as a new file; a password file edited in place waits for the next try, at most 240 seconds). What the router sends is held to size limits: the answer may have 4 MiB and 4,096 leases, 1,024 of them bound; more fails the read and keeps the last list. An odd value in one lease (a byte that isn't UTF-8, a number or `null` where RouterOS sends text) affects only that lease. A comment line or host name longer than 253 bytes isn't used as a name (a long comment falls back to the host name), and control characters are dropped from names. A router's leases may take 500 KiB of what this node tells the other cluster members (`devices.names`); past that, the rest of its names are left out (connected devices keep theirs first; every device stays listed by its address, and its MAC still recognizes it), so one router can't make that answer too large to send. A bound lease that RouterOS reports without its active address or MAC (`active-address`, `active-mac-address`) names the address it was given, but doesn't recognize a device there by MAC. Only full cluster members read a MikroTik router (not resolver pods, which would each need its password); the other nodes hear what it says from them.
- A self-signed console: save its certificate (`openssl s_client -connect 192.168.1.1:443 </dev/null | openssl x509 > udm.pem`) as `tls_ca`. Its certificate names `unifi.local`, not the address you reach it at, so set `tls_server_name` to the name in it (`openssl x509 -in udm.pem -noout -ext subjectAltName` shows it): the console is then verified, and only that certificate is trusted. An exact copy of the certificate in a router's `tls_ca` is accepted as the console's own whatever its dates (ADR-208), so save it again when the console makes a new one. `tls_insecure_skip_verify = true` also works, but then anything on your network could pose as the console and receive the API key.
- Read every `interval_secs` (300); a router that doesn't answer is asked again after 15 seconds and keeps its last list meanwhile (a FRITZ!Box whose reads fail in its host entries, and a MikroTik router that refuses a read, wait longer: see [Names from your router](#names-from-your-router-unifi-opnsense-mikrotik-fritzbox)). While a device is named by its MAC address and `[clients] router_macs` is on (the default), the MAC addresses a router lists identify devices, so it is read at least every 10 minutes (600 seconds) whatever `interval_secs` says: a list older than 15 minutes doesn't say who holds an address, and a read that fails is asked again every 15 seconds inside that time (a FRITZ!Box or a MikroTik router: as above). With `interval_secs = 3600` that makes 600 while a device is named by its MAC, and 3600 otherwise: before the first device is named by a MAC, a list is older than 15 minutes for most of each hour, and the "Name this device…" dialog offers a router's MAC only while its list is fresher than that, so the first naming may have to wait for the next read (a shorter `interval_secs` avoids it).
- Names you give devices in Wayline win; then the routers'. `GET /api/v1/dhcp/leases` lists them (`source = router`).
- **The routers' MAC addresses also recognize devices.** A device you named by its MAC address (`match = ["aa:bb:cc:dd:ee:ff"]`) is recognized at whatever address your router says it has now, so its name, groups and rules follow it when the router gives it another address, including where the kernel's neighbor table can't see it (in Docker, in a Kubernetes pod, on another VLAN: see [Groups and devices](#groups-and-devices)). A router only ever gives the address and the MAC: it never makes a device, and a host name or alias never recognizes one.
  - **Read the router often enough.** A device that moves to a new address is recognized there at the next read, so `interval_secs = 60` is a good value when that matters (a router is never read more often than every 30 seconds). A router that is silent for 15 minutes stops recognizing devices until it answers again (they are recognized by address, network or `default` meanwhile), and while a device is named by its MAC every router is read at least every 10 minutes whatever `interval_secs` says.
  - **Check the router's certificate.** A router's list is now something that decides which rules a device gets, so `tls_insecure_skip_verify = true` matters more than it did: anything on your network that poses as the console can bind any address to any MAC. The node logs a warning when a router with an unchecked certificate starts to recognize devices. Use `tls_ca` and `tls_server_name`.
  - **Plain `http://` is warned about for every router type.** The configuration check (at start, on reload, in `wayline check`, and in the plan of every change made in the UI or the API) warns about each router whose `url` is `http://`, UniFi and OPNsense as well as FRITZ!Box, as it does for `tls_insecure_skip_verify = true`, and the node logs a warning when such a router starts to recognize devices. Prefer `https://` with `tls_ca`, or keep the route to the router private.
  - **High availability needs the key on two nodes, and the pods hear only the primary.** What the router says reaches the other nodes through the node that reads it, and only the nodes that have a direct stream to it: a replica's router reaches the primary (and, under automatic failover, the other voters), but a resolver pod connects to the primary alone and gets the primary's own router view. So the key belongs on the primary, and, for a failover, on the node that would be promoted. If the reading node goes away, devices named only by MAC fall back to recognition by address 15 minutes later. Put the router's key in `/etc/wayline-secrets/` or `/run/secrets/` on both, with the router defined in the configuration file. A key pasted in the UI stays on the node that saved it. While two nodes read one router they poll out of phase, so a device that has just moved can be withheld on both until both have polled (a MAC then sits at two addresses in their combined view). If one of the two loses its router (a key that stops working, a changed address), its old rows stop counting after 15 minutes of silence and withhold nothing on the other nodes.
  - **Sites that reuse one address range.** Every full member's router counts. In a cluster that spans sites using the same range (two homes both on 192.168.1.0/24), MAC addresses that routers report identify devices only at the site of the router that listed them: list each site's networks in groups with `nodes` (the networks listed in a group with `nodes` are covered: no router's MAC list identifies a device inside them), or set `router_macs = false` (after every node is upgraded).
- Credentials stay in files, out of the configuration (a key pasted in the UI is saved to a file too). Keep them in `/etc/wayline-secrets/<router>/` (mode 0600, owned by the service user; the folder 0700), as above, or in `/run/secrets/` for Docker: in a cluster those are the folders a replica reads a key from (below). Routers in the file apply at start and on reload (`SIGHUP`), within 5 seconds after the reads in progress end, as do ones added or changed in the UI, and a router made in the UI with the name of one in the file replaces it until it's removed (**Revert to the file**).
- In a cluster, only one node needs to read the router (or hear mDNS) for the names. Every node asks the nodes it has a direct stream to for the device names they know, once a minute, so a resolver pod without the router's key names devices the way the primary does (a pod hears only the primary: for MAC addresses see above).
- **Which key files a node sends.** A node reads a router with a key file only if, for each of its key files: the file is in `/run/secrets/` (Docker, Compose) or `/etc/wayline-secrets/` (the Helm chart's `secretMounts`), on any node, links followed; or this node's own configuration files define that router with that file at the same address; or this node saved that key itself, through the UI, for that router and address. A key in those folders is read whatever the node's own file says (a replica's older copy of the primary's `[[router]]`, which it ignores anyway, doesn't stop it). A router made or changed in the UI may name only a key pasted there (in the data folder's `secrets/`) or the very key file and address the config file gives that router. So an override made in the UI that kept a key from the config file (in those folders or anywhere else) is used only while the config file gives that router the same key file and address: once the file moves the router to another address or removes it, the node that applies the UI's changes (a standalone node, or the primary) leaves the override out, logs a warning saying why, and the config file's router (if any) is the one in effect; the configuration it shares never carries the override, so no replica sends the key to the old address. (On a primary promoted after a failover, the configuration it was promoted with stands in for the config file.) Edit the router in the UI to save it for the new address, or remove the override (`DELETE /api/v1/routers/{name}`). An entry from the UI that names some other file in the data folder's `secrets/` (restored from a backup or edited in `state.db`, say) isn't left out: it stays in effect in place of the config file's router of that name, but no node reads it unless that node saved that key for that router and address itself; it is held back as below. A router held back is logged once as a warning, with why and what to do (information on a Helm resolver pod, which has no keys by design). On the node that takes configuration changes, its row says **key not used: enter it again** (or, when the file isn't there, **key missing** or **key file missing**). **A replica's Routers page shows the primary's status** (its own only while the primary can't be reached), not what the replica does: that is in the replica's log.
- **On a replica, or a primary promoted after a failover,** a router that only the primary's configuration file defines is read when its key files are in one of those two folders on that node. Keys kept anywhere else (`/etc/wayline/opn-secret`, as earlier versions of this guide showed) aren't read there: in a cluster of native nodes, put the files in `/etc/wayline-secrets/` (for example `/etc/wayline-secrets/firewall/api_secret`, mode 0600, owned by the service user) on each node that should read the router, and name those paths. If a key under `/etc/wayline-secrets/` is a link, it must lead to a file inside that folder (`readlink -f` shows where it goes). Defining the router in a replica's own configuration file also lets that replica send the key, but the replica then logs, as for any shared setting in its file, that the section is ignored (the shared routers come from the primary, CLU-006): the folder is the cleaner way. With the Helm chart every pod has the same configuration and the controller mounts `secretMounts`, so nothing changes there.
- Who decides that a node sends a key from those folders, and where to: whoever writes a configuration file or Git repository a node takes routers from. The UI and the API can't name a new file there for a router; an administrator's change can only keep the file a router already has, at the same address.

### Names from dnsmasq's lease file
A node that runs on the same host as a `dnsmasq` reads its lease file itself: no network call, no token, no script. This is the `[[dnsmasq_leases]]` section of **the node's own configuration file**: it is node-local, so it is not in the shared configuration, not in the web UI or the API, and a cluster does not share it (each node reads the file of the `dnsmasq` on its own host). On a host that is not the DHCP server's, push the leases instead ([above](#supported-routers)).

```toml
[[dnsmasq_leases]]
path = "/var/lib/misc/dnsmasq.leases"   # required: the absolute path of dnsmasq's lease file (its `dhcp-leasefile`)
# name = "dnsmasq"                      # default "dnsmasq": this source's name in the logs and metrics
# identify = false                      # default false: true lets the MAC addresses in the file identify devices
```

- **Up to 4 entries** (OpenWrt can run several `dnsmasq` instances), each with its own `path` and `name` (1 to 64 of letters, digits, `.`, `_`, `-`; two entries need a `name` each). Each entry's file may hold at most 2,048 live IPv4 leases (a file with more is not read: the log says `over_rows`) and 1 MiB; that is separate from the 2,048 leases and 8 sources of the pushes, which a push cannot take from it or use up. Applied on reload (`SIGHUP`) within one look; a removed entry, or a changed `path`, clears its names at once. The look interval and the limits are not settings.
- **What a line becomes.** The format is `dnsmasq`'s: `expiry mac address name client-id`, one lease per line. Each IPv4 lease names its address until `expiry` (a Unix time; `0` is a lease with no end). `*` means no name, a host name `dnsmasq` would not have written (anything but letters, digits, `.`, `_`, `-`; at most 253) leaves the device unnamed, and a lease that has ended, an address or a MAC no device can have, a MAC of a client that is not Ethernet, IPv6 leases, the `duid`, `agent-info` and `vendorclass` lines and any line that is not a lease (or is longer than 2 KiB or not text) are skipped and counted in the log, with no host name or MAC in it.
- **How a change is taken.** The node looks at the file every 5 seconds and reads it when it changed, at least once a minute, and at every look after one that failed. `dnsmasq` rewrites the whole file in place, so a change that only adds devices or renews leases is taken at once; one that removes or alters a device waits for the next look to say the same (the sixth at the latest, for a file that keeps changing). An empty file, a file cut off in the middle of a line, and a file that is not a lease file never replace the names held; the node logs why (the first line, then at most one an hour per entry). A missing or unreadable file keeps the last names: they stop identifying devices after 15 minutes and are forgotten after an hour, and a lease with an end stops naming its address when it ends. A directory, a device and a file over 1 MiB are refused; a symlink to a file is read.
- **A host name always names a device. A MAC address identifies one only with `identify = true`** (and `[clients] router_macs` on, the default), **and only while the file, as opened, is a regular file owned by root or by the user the node runs as, which neither the group nor others can write.** A file anyone else can create or change could bind any MAC to any address. A file that fails the check names devices and identifies none, and `wayline_dhcp_file_leases{identifies="false"}` says so; a `chmod` takes effect at the next look that can open the file (a look that cannot, because the file is missing or unreadable, has no owner or mode to see: the set kept from before stops identifying 15 minutes after its last good read at the latest). Identification works as a router's does (above): a MAC at two addresses identifies neither, a router that answers wins an address from a file's row, and a device that copies another's MAC is that device. It is off by default: where `dnsmasq` runs on the router, the kernel's neighbor table already gives the MACs.
- **Where the file is, and who can read it.**
  - **OpenWrt** (the node and `dnsmasq` on one router): `/tmp/dhcp.leases`, read live; see [OpenWrt](openwrt.md#names-from-dnsmasqs-lease-file).
  - **The packaged systemd unit:** the file is often `/var/lib/misc/dnsmasq.leases` or `/var/lib/dnsmasq/dnsmasq.leases` (it depends on the distribution). The unit is sandboxed: `PrivateTmp=yes` hides the host's `/tmp` (a file there is not visible to the node: the log says so once), `ProtectHome=yes` hides `/home`. The node runs as `wayline`, a system user in no other group, so the file must be readable by others (`dnsmasq`'s normally is) or by a group you add the user to; a drop-in with `PrivateTmp=no` or `BindReadOnlyPaths=` is the way to reach a file in `/tmp`.
  - **Docker Compose:** the bundle's container is read-only with no capabilities, so the file must be readable by everyone (or by the container's user). Mount **the file's folder** read-only, not the single file (`- /var/lib/dnsmasq:/leases:ro`, then `path = "/leases/dnsmasq.leases"`). `dnsmasq` rewrites its file in place, so a single-file mount follows its own writes; but a file replaced by something else (a package upgrade, a `mv`) leaves the mount on the old file, and Docker makes a folder at the mount point when the file does not exist yet. Prefer a folder that holds only the lease file (`dhcp-leasefile=/var/lib/dnsmasq/dnsmasq.leases` in `dnsmasq`'s configuration): `/var/lib/misc` is a catch-all folder, and mounting it shows the container everything in it. The bundle uses the host's network, so a `dnsmasq` on the host is on the same machine.
  - **Kubernetes:** not offered. A pod is rarely on the DHCP server's host, and resolver pods never have the file: use the push.
- **Cluster.** Each node reads its own file and holds the names in memory (a restart reads the file again). Names reach the other members through the device-name exchange within about a minute. When the exchange is full (it carries about a mebibyte), every router's rows and MAC addresses are kept first, then the pushed and file rows, and only then are host names put back, a router's first; so a router's host names can be cut before the file rows are, and a file's rows never displace a router's rows or MAC addresses. With four files and the pushes all full (10,240 rows) that starts at about 800 router rows in all with the longest host names (253 bytes), or about 2,800 with ten-character ones, where the pushes alone (2,048 rows) allowed about 2,600 and 9,000 (fewer when the node also hears many mDNS names, which are given up to a quarter of the exchange first); a full member also takes the MAC addresses of a file that identifies, for up to 15 minutes after the node last read it (as for a router read on the primary), so setting `identify` on one node is a trust decision for the cluster. The section needs no upgrade ordering, as it is never shared; remove it before going back to an earlier version, which will not start with the key in its own file.
- **Metrics:** `wayline_dhcp_file_up{source}` (1 while the last look worked and its read was taken), `wayline_dhcp_file_leases{source,identifies}` (IPv4 leases held, and whether their MACs may identify devices), `wayline_dhcp_file_age_seconds{source}` (since the last good read; absent before the first). No health reason is added: a file that is down changes names only, so alert on `wayline_dhcp_file_up == 0` if you want to know. It has not been run against a real `dnsmasq` on a router yet: the reader is tested against files written the way `dnsmasq`'s source writes them.

### Names devices announce (mDNS)
Phones, speakers, printers, and NAS boxes announce themselves on the local network (`Kitchen-HomePod.local`). Wayline can listen and use those names for devices you haven't named:
```toml
[clients]
mdns = true
```
- Listen only: Wayline never sends mDNS. It shares port 5353 with avahi or the system's responder.
- It has to hear the LAN: a native install, the Docker Compose bundle, or a pod with host networking. In a bridge or pod network nothing arrives.
- Names you give devices win, then the routers' DHCP leases, then mDNS, then [reverse DNS](#names-from-reverse-dns) when it's on. Names are lowercase, as mDNS compares them. At most 4096 devices are remembered (until a restart).
- `GET /api/v1/dhcp/leases` lists them with `source = mdns` (no MAC), and **Clients → Discovered** shows every device found by a router or mDNS. Naming one from there (or from any address in the UI) suggests the name it gave.
- Changing it needs a restart.

### Names from reverse DNS
Where your network already keeps reverse DNS for its devices (an Active Directory or BIND server with PTR records for its DHCP clients), Wayline can name each device by the PTR record of its address:
```toml
[reverse_dns]
enabled = true
networks = ["10.20.0.0/16"]   # only these addresses are looked up; empty: every device
```
- It fills in only devices with no other name: a name you give a device wins, then the routers' DHCP names, then mDNS, then the names the other nodes know, then reverse DNS. IPv6 addresses are looked up too. The name is shown as the PTR record has it, without the final dot (`pc12.corp.example`).
- Each name is asked like any other question, as the node itself (the `default` group): local names and zones first, then the routes (forwarded domains and [stub zones](#stub-zones-the-zones-own-servers)), then the upstreams. With `[special] private_ptr_nxdomain` on (the default), a private address (RFC 6303) goes only to a local name or a route, never to the upstreams. List in `networks` the networks your own reverse zones cover, and no other device's address leaves your network either.
- In the background, never on the DNS path: an address without a name is looked up when something shows it (the query log, the live view, top lists, a device's page), at most 20 a second, so its name appears a moment later. A name is kept for its TTL, at least an hour and at most a day; an address with no PTR record is asked again after an hour, and one whose lookup failed after five minutes. Up to 10,000 addresses are remembered (until a restart).
- The lookups aren't in the query log or the statistics; their answers are cached like any other.
- A name from reverse DNS only names a device: it never puts it in a group or applies a device's rules, since whoever controls the PTR record chooses it.
- Each node looks up the addresses it shows. The setting is shared, so every node names a device the same way.
- From the UI: **Settings → Query handling → Device names from reverse DNS**. Through the API: `PUT /api/v1/reverse-dns/default` with `{"enabled": true, "networks": ["10.20.0.0/16"]}`, and `DELETE` to go back to the config file's (agents: `plan_set_reverse_dns`, with the `config:write:reverse_dns` scope). No restart is needed.
- In a cluster, upgrade the replicas before the primary, as always: an earlier version doesn't know `[reverse_dns]`.

### Naming devices in the UI
The Clients page's **Last hour** tab lists every address that asked in the last hour, busiest first, with every node's queries added up. It moves with the clock in 5-minute steps rather than starting again on the hour, so at 10:02 it still shows what asked at 9:30; it always covers the full hour (60 to 65 minutes back). Its counts are exact. A node that doesn't answer (one still on an older version during an upgrade) is named above the list, as its clients aren't in it. (The API: `GET /api/v1/stats/top?kind=clients&hour=rolling`, optionally with `group`.)

Click a device's address anywhere (the dashboard's top clients, the query log, the live view, Clients) and choose **Name this device…** or **Add to group…**. The name shows everywhere at once, including on past queries: names are looked up when data is read, never written into the query log, so renaming relabels history and forgetting a device brings the address back.

Devices named this way are stored in `state.db` (next to users and the audit log) and merged with `[[client]]` entries from the config files. The files win: a device defined in a file is read-only in the UI, and the UI can't reuse its name. If a stored device stops being valid (say its group was removed from the file), Wayline logs why and runs with the file config alone until it's fixed. Operators and admins can name devices; viewers see the names.

A change is checked against the configuration this node applies: its config files (on a primary promoted after a failover, the cluster version it continues from: see [Clusters](#clusters)), everything stored in the UI, and the change. One that would stop the stored devices from applying, such as a rename that keeps an address another device still has, is refused with the reason, and nothing is stored. A stored device that isn't in effect (the files have a device of its name, or the stored devices don't apply until something is fixed) can still be deleted, with `DELETE /api/v1/clients/{name}`, and one that a device of the files hides can be renamed to a free name and address; while the stored devices don't apply, a delete is the one change accepted that doesn't fix them, and its answer says what still stops them. The log says which rows those are: after the reasons (which give places in a list, such as `client[3]`), the line `ignoring config made in the UI until this is fixed` names the stored devices they point at, and a change refused meanwhile names them too, to whoever may read every device.

**Recognize it by its MAC address, or by this address.** When the node knows the MAC address of the address you clicked (from your router, or from its own neighbor table), the dialog asks how to recognize the device:
- **Its MAC address** follows the device when its address changes: its name, groups and rules stay with it, for as long as your router (or, for a MAC only this server sees, its neighbor table) keeps reporting that MAC at one address. A router's MAC is followed for IPv4 addresses only; a MAC that is shared by several addresses, or that changes, or a router that has gone silent, is not followed, and the device falls back to its address, network or `default`. The dialog offers a router's MAC only while that router has been read within the last 15 minutes: while a device is named by its MAC the router is read at least every 10 minutes, but before any device is named by a MAC, with `interval_secs` above 900, the first naming may have to wait for a fresh read (the dialog offers the address until then). The device is saved with the MAC address alone, not the address it has now: an address key would name whoever gets that address next. For a new device it is what the dialog starts with when the MAC comes from a router (every node that hears it can use it) and isn't shared.
- **This address** stops matching if the device gets another address (a DHCP reservation in your router keeps it). It is what the dialog starts with for a device that already exists (re-saving it to change a group must not strip its address: the MAC is offered, not preselected), when only this node's own neighbor table knows the MAC (other servers in a cluster, or one in Docker or Kubernetes, won't recognize the device by it), or when the MAC is at more than one address (a range extender or bridge may share it, so it can't tell those devices apart: the router's list, or this server's neighbor table, says so). The dialog says which, and the MAC is still offered.
- **No MAC to offer.** When a router lists the address you clicked but its MAC isn't offered, the dialog says why, in one sentence (the API says it in the identity's `recognition.macWithheld`): this node's router's list is more than 15 minutes old (`router_stale`: the router failed to answer, or isn't read that often before any device is named by its MAC; the MAC is offered again after its next read); its list isn't sure which device is at the address (`router_uncertain`: two MAC addresses at it, the MAC at another address too, or only a last-known address); it lists the address without a MAC address that can recognize a device (`unusable_mac`: empty, all zero, or a multicast or unreadable one); another server's router list isn't sure of the address, or the servers' lists disagree (`member_withheld`); or recognition by the routers' MAC addresses is off (`router_macs_off`: `[clients] router_macs = false`). An offline client's entry, or an address no router lists, gives no reason: there is simply no MAC.

If the address is already recognized as a device (by its address, or by a MAC it lists), the dialog edits that device instead of making a second one, and there is nothing to choose when it already lists the MAC. When you pick a MAC another device already lists, that device is the one edited, and the dialog says so.

Some things to know about a MAC address:
- **A "private" Wi-Fi address** (many phones and laptops make one up for each network) stays the same on your network unless the device is set to change it or forgets the network. If it changes, name the device again, or turn the private address off for your network. The dialog says when the MAC is one of these.
- **A range extender or bridge** can show one MAC address for several devices; a MAC reported at more than one address recognizes none of them.
- **A device can copy another's MAC address,** and is then that device. For an allowance worth protecting, use a client ID (DoT or DoH), which a MAC address isn't.
- **A block on a device named by its MAC stops applying whenever the MAC isn't vouched for:** a private address that changes, an extender, 15 minutes of router silence, a restart, or a resolver pod that doesn't hear the router. A restriction you must enforce belongs on its network's group, not on a MAC alone.
- **A device named only by its MAC address (no single-address key) loses some views that need an address.** It isn't covered by its group's anomaly mutes, or by change previews and simulations. A device with both keys in its `match` list (through the API or the configuration file) keeps those views, at the price that its address key names whoever gets that address next. The Clients page's guess of what it is, and look-ups of its identity and rhythm by name (`GET /api/v1/clients/{name}/identity` and `/rhythm`, and the agent tools), use an address where its MAC is recognized as the device now (the identity's `client` says which); while it is recognized nowhere (its MAC isn't seen, or isn't vouched for), the guess is missing, the identity is `not_seen` and the rhythm read is a 404 that says so. A device with an address key is looked up at that address, as before. At query-log privacy level 2 and above, which hide clients, a device named only by its MAC is not looked up by its MAC.
- **Past queries are named by whoever holds the address now.** Names are looked up when data is read, so a query logged from an address that has since changed hands shows the new holder's name.

The same through the API, for scripts and agents:
```sh
curl -X PUT 'https://dns.example.com/api/v1/clients/Living%20room%20TV?dryRun=true' \
  -H "authorization: Bearer $TOKEN" -H "content-type: application/json" \
  -d '{"match": ["192.168.1.42"], "groups": ["default"]}'   # what would change; nothing is saved
```
Without `dryRun` the change is saved, applied, and audited. `GET /api/v1/clients` returns the config version as `ETag`; send it back as `If-Match` to refuse the write if someone changed the config meanwhile (412). An `Idempotency-Key` header makes retries safe: the same key replays the first answer for 24 hours, and a retry sent while the first request is still running gets 409 with `Retry-After` (retry after it for the first answer) instead of making the change twice. A key belongs to whoever sent it: a person's sessions and API tokens share theirs, and an agent token has its own. At most 32 changes run at once; one more gets 503 with `Retry-After`. To rename, send the new `name` in the body; `DELETE /api/v1/clients/{name}` forgets a device.

### What is this device?
Wayline guesses what each address is, so a new one isn't just a number. It uses what it already sees:
- the maker of the device's network card: its MAC address's vendor in the IEEE registry (from the neighbor table or your router);
- the name the device announces (to your router's DHCP, or over mDNS);
- the domains it talks to (a Roku asks `roku.com`, a Sonos speaker `sonos.com`).

These are scored against a catalog of common home devices that ships with Wayline (phones, TVs and streamers, speakers, cameras, plugs, consoles, printers, NAS boxes, network gear, and more). The Clients page then says, under the device: "Looks like a **Roku player** (likely) · Roku". **Likely** and **possibly** say how sure it is; when nothing fits, only the maker is shown. **Why?** lists the evidence: the domains that matched, the vendor and MAC prefix, the name, and a close second guess if there is one.

- **Naming:** "Name this device…" fills in the guess ("Roku player") when the device hasn't told your router a name, so you only add "living room". A guess never becomes a name by itself.
- **Groups:** give a group the kinds of device that belong in it, and devices of that kind that aren't in it yet get it suggested ("iot suggested"); "Add to group…" pre-selects it. Nothing moves on its own.
  ```toml
  [[group]]
  name = "iot"
  device_classes = ["camera", "doorbell", "plug", "bulb", "hub", "thermostat", "vacuum"]
  ```
  A kind belongs to one group at most.
- **Wrong guess?** Name the device and set **What it is** (`[[client]] kind = "camera"`, or `"unknown"` to stop guessing). That always wins and shows as set rather than guessed.
- **More devices:** `[identify] signatures_file = "/etc/wayline/devices.toml"` adds signatures in the catalog's own shape (`presets/devices.toml` in the source): an `id` the catalog uses replaces that signature, and `enabled = false` on it removes it.
  ```toml
  [[device]]
  id = "our-bike"
  name = "Exercise bike"
  class = "appliance"
  vendors = ["Acme Fitness"]          # words in the MAC vendor
  hostname_patterns = ["BIKE-*"]      # globs on the names it announces
  domains = [{ name = "acmefit.example", weight = 1.0 }]
  ```

How it works: every 10 minutes, on a thread of its own at background priority, each node scores the devices it saw in the last day (`[identify] max_clients`, 1,024 by default), from what it already keeps in memory; for a device it doesn't hold, it reads the query log (a few devices per pass). The score is 60% domains, 25% maker, 15% name: **likely** from 0.6, **possibly** from 0.35. Results are kept in `<data_dir>/devices.json` across restarts. In a cluster each node identifies the devices it sees, and the most confident guess per device is shown. It never changes how a query is answered.

Limits: phones use private Wi-Fi addresses, so their maker is unknown and the domains and name decide. Behind a router or proxy that hides client addresses, many devices look like one. It's off at query-log privacy level 1 and above, where names are hashed, and with `[identify] enabled = false`.

Through the API: `identity` on each device of `GET /api/v1/clients`, `GET /api/v1/clients/identities` for every device seen, and `GET /api/v1/clients/{address or name}/identity` with the evidence. Agents: `identify_device`, and `identity` in `get_client_profile`. New-device alerts and anomaly findings say what the device looks like. Metrics: `wayline_devices_by_class{class}`.

The MAC vendor table is built from the IEEE Registration Authority's public registry by `presets/build-oui.py`.

## Quick rules
A quick rule allows or blocks a site, and everything under it, for one device, a group, or everyone. It can last for a while or until you remove it. Some uses:
- unblock a game's server on one phone for an evening;
- block a video site on the kids' tablets until tomorrow;
- allow something a list blocks by mistake while you report it.

**Making one:**
- In the **query log**, press **Why?** on a query and use **Make a quick rule**. The site is filled in, and so is who it's for (see below): the device Wayline recognizes at the address; when it recognizes none, a device you named that the log names, but only if its own IP (or network) holds the address or its MAC address could be this one (when Wayline knows the address's MAC, the device's MAC must be that one, and a device known only by a client ID is never taken this way); otherwise the address itself. Where Wayline can tell, a name that merely matches what a router calls another device doesn't count. For a Kubernetes workload the rule starts for its group, as it is now, only when an operator placed the workload in one (a pod or namespace label, or a rule: the form says which); a workload that falls to its network's group or `default` starts from the pod's address instead, because a rule for that group would cover every device in it. Put the workload in a group first (click its name, then **Add to group…**) to make a rule for all its pods. For a query of a device recognized by client ID (the row shows its name with a **client ID** tag), the rule starts for the device by its name, with no explanation: the address in the log may be a proxy's, which many devices share, and typing that address as the device shows a warning (see [Devices recognized by client ID in the per-device views](#devices-recognized-by-client-id-in-the-per-device-views)).
- On the **Quick rules** page (Filtering & DNS), which also lists what's in effect with a countdown, who made each rule, and Edit and Remove buttons.

**Who a rule can be for:**
- a **named device** (a `[[client]]`, or one you named with **Name this device…**), by its name in any case;
- an **IP address**, or a **network** such as `192.168.1.0/24`;
- a **group**, or everyone.

The name the query log shows for a device nobody named here (for example `LGwebOSTV`) is what your router's DHCP or the device itself over mDNS calls it. It's good for recognizing the device, but it isn't a device Wayline knows, so a rule can't be for it: the form fills in the address and shows that name beside it ("shown in the log as …"), and the API refuses it (422) with a hint that names the address, or, when that address is a device you named, says to use its name. A MAC address typed as the device gets words of its own: name the device with that MAC in its `match` list, then use the name. Whether a rule is accepted never depends on a node's own router or mDNS tables, so every node gives the same answer; only the hint reads them (an agent token without `querylog:read` gets the plain hint, also from a replica that forwards the change to the primary; during a rolling upgrade an older node shows the plain hint to everyone).

A rule for an address stops matching when the address changes (a new lease, a phone's private Wi-Fi address). Two ways to keep it:
- give the device a fixed address in your router (a DHCP reservation);
- **name the device** (click its address, then **Name this device…**) and make the rule for the name. Naming recognizes the device by the address it has now, so the name alone doesn't survive an address change, unless you name it by its MAC address, which follows the device when your router or the neighbor table sees it (**Name this device…** offers it when it knows the MAC: see [Naming devices in the UI](#naming-devices-in-the-ui)). What the name saves otherwise is the rules: change the device's `match` list once (in the config file, or `PUT /api/v1/clients/{name}`) instead of every rule. A device recognized by its MAC address (`match = ["aa:bb:cc:dd:ee:ff"]`) keeps its rules when its address changes, where Wayline can see MAC addresses (see **How a query's device is recognized** under Groups and devices).

In the **Why?** drawer, when the form holds an address and your router reports one MAC address for it (this node's router, or another full cluster member's), the form says so: name the device by its MAC address to make rules follow it. Its **Name this device…** opens the naming dialog with that MAC chosen, and once the device is named, the rule is for its name. There's no such hint for a MAC only this server's neighbor table holds (other servers, and a node in Docker or Kubernetes, don't see it), for a MAC reported at more than one address, or where the MAC isn't shown (query-log privacy level 2 and above).

**Changing one:** press **Edit** on the rule. The form opens filled in, with the same preview as for a new rule, and **Save changes** replaces the rule under the same ID, so it applies on the next query. The rule keeps who made it and when (the audit log records who changed it, with the rule before and after). The end time stays as it was (**Keep the current end**) unless you pick a new duration, which counts from now. There is no Edit for rules in a config file (change the file), or for a rule made through the API for several devices or groups (use `PUT /api/v1/rules/{id}`).

**How they decide:**
- Quick rules decide **before any list**, on the next query. The lists aren't recompiled.
- When several match, a rule for the **device** beats a rule for its **group**, which beats a rule for **everyone**.
- Within one of those, the more specific site wins (`docs.example.com` over `example.com`), then allow over block.
- They also decide CNAME targets, so blocking `videos.example` catches a name that's a CNAME to it.
- A group whose blocking is paused gets no blocks from quick rules either.

**Expiry and history:**
- A rule with an end time stops applying at that moment on every node, by each node's clock (the Cluster page flags clock drift).
- Within seconds it's removed, and the audit log records `rule.expire`.
- The query log shows decisions as **quick allow** or **quick block**, with the rule's note.

**Limits** (DNS can only do so much):
- DNS sees **sites, not pages**: blocking a page means blocking its whole site.
- An app often uses many sites, some shared with other apps. Unblocking one game server is precise; blocking a whole app is best done with a list.
- A rule follows a device only as well as Wayline **recognizes** it. Name the device by its MAC address (it follows the device where your router or the neighbor table reports the MAC), give it a fixed address (a DHCP reservation), or turn off its private Wi-Fi address for your network.
- Devices keep answers they already have for a few minutes, so a change can take that long to show on the device. Unblocking needs no cache flush, because blocked answers are never cached here.
- **Mobile data, a VPN, or a hard-coded DNS server** go around Wayline. To close that, have your router block outgoing DNS (ports 53 and 853) to anything but Wayline.

Quick rules aren't parental controls: there's no screen time and no content categories.

In a config file (useful with GitOps), `[[rule]]` takes the same fields. The API can't remove these rules.
```toml
[[rule]]
id = "kids-videos"
action = "block"                 # or "allow"
domain = "videos.example.com"    # and its subdomains
groups = ["kids"]                # or devices = ["Mom phone", "192.168.1.40"]; neither = everyone
expires = "2026-10-06T07:00:00Z" # optional (RFC 3339)
note = "school night"
```
Through the API (operators, or agent tokens with `config:write:rules`):
```sh
curl -X PUT https://dns.example.com/api/v1/rules/mom-game \
  -H "authorization: Bearer $TOKEN" -H "content-type: application/json" \
  -d '{"action": "allow", "domain": "game.example.com", "devices": ["Mom phone"], "forMinutes": 120, "note": "Mom'"'"'s game"}'
curl https://dns.example.com/api/v1/rules -H "authorization: Bearer $TOKEN"   # what's in effect
```
`?dryRun=true` shows what would change and how many recent queries it affects. `DELETE /api/v1/rules/{id}` removes a rule.

## Why was it blocked? (explain)
`wayline explain` shows what happens to a name for a given device, and why. It lists:
- who the device is recognized as, and its groups;
- every rule in every list that matches, with its file line, in precedence order;
- which rule decides;
- where the query would be forwarded.

It follows the same steps as the server, in the same order: access checks, local records and authoritative zones, quick rules, a schedule that blocks everything for the group, list `$dnsrewrite` rules (which win over blocking), the lists, then the group's `[[group.rewrite]]` entries and safe search. When one of the later steps answers the query instead of a list, the outcome and summary say which.

```sh
wayline explain ad.doubleclick.net --client 192.168.1.50 -c wayline.toml
# ad.doubleclick.net A from 192.168.1.50
# client   tablet (identified by ip); groups: kids
# outcome  ALLOWED: allowed by list family-allow; resolved normally
# rules    snapshot 1, in precedence order (* decides, - list not used by this client, ~ shadow list: counted, never blocks)
#   * allow  family-allow         doubleclick.net (and subdomains)
#              family-allow:1  @@||doubleclick.net^
#   - block  stevenblack          ad.doubleclick.net (and subdomains)
#              stevenblack:7102  0.0.0.0 ad.doubleclick.net
# route    upstream group default (default)
```
- Options: `-t AAAA` for another query type, `--mac aa:bb:cc:dd:ee:ff` or `--client-id` to explain for a device recognized that way, and `--json` for the same data as JSON (the format the API's `GET /api/v1/explain` returns).
- **Recognized by a MAC address:** `identified by` says how: `neighbor_mac` (a MAC the kernel's neighbor table, or `--mac`, gave) or `router_mac` (a MAC a router reported, this node's or another full member's). The API's `GET /api/v1/explain` also says where the MAC comes from, in `client.macFrom`: `given` (the request's), `neighbor`, `router` or `peer`. `client.mac` and `client.macFrom` are shown only to a caller who may read the devices (a person signed in with a session or an API token of any role, or an agent token with `config:read` that isn't restricted to a group; a display session isn't one), unless the caller gave the MAC, and not at query-log privacy level 2 and above (another reason the MAC can be missing: the caller may not read the devices there, or the node's level hides clients). The command line reads the kernel's neighbor table only, and has no router lists: for a device a router recognizes, ask the server (`GET /api/v1/explain`, or the UI's Explain).
- `GET /api/v1/clients/{address}/identity` (and the agent tool `identify_device`) says how an address is recognized now, in `recognition`: the device, how, and the MAC a device at that address could be named by (`mac`, `macFrom`, `macShared`, `macRandomized`). The MAC is shown only to a caller who may read the devices (the same rule as for explain), `macShared` is true when a router reports the MAC at more than one address or the node's own neighbor table holds it at more than one, and `recognition` is left out at query-log privacy level 2 and above. When a router's entry for the address reaches the node but no MAC is offered, `macWithheld` says why (`router_stale`, `router_uncertain`, `unusable_mac`, `member_withheld` or `router_macs_off`, as [Naming devices in the UI](#naming-devices-in-the-ui) explains); it says that a router lists the address, so it goes only to a caller who may read the devices, as the MAC does. `macRandomized` (a made-up Wi-Fi address) is shown with `device` and `identifiedBy` to every caller who may read identities, including one who may not read MACs: one bit that names no device and no MAC.
- `-` marks rules from lists the device's groups don't use, so you can see what another group would get. `!` after `allow`/`block` marks `$important` rules.
- It reads the config and the data directory (the newest compiled snapshot and the stored lists), so it works whether or not the server is running. A server that hasn't loaded the newest snapshot yet may still be using the previous one.
- Line numbers come from the stored copy of each list. If a list was downloaded again after the snapshot was compiled, the output says so.
- Explain covers the query name only. CNAME targets in an upstream answer are checked too when the server answers (see [Blocking](#blocking)); explain a target name to see its rules.

## Trying a change against yesterday's traffic
Explain answers for one name. A simulation answers for a whole change: before you save it, the queries already in the query log are decided again with the change and without it, and only the differences are reported.

- **In the UI:** the quick-rule form, the device drawer ("Add to group…"), and the checked preview of a list, group, upstream, or schedule have a **What would this have done?** button. It shows four counts (newly blocked, newly allowed, a changed route, a changed answer), the names behind each with the list or rule that decided, and the devices and groups. A name links to the query log. Nothing is saved until you save the change.
- **Any dry run:** add `simulate` to a change's `?dryRun=true`. The value is a window, or `true` for the default one. The response gains `simulation`:
  ```sh
  curl -X PUT 'https://dns.example.com/api/v1/rules/kids-tiktok?dryRun=true&simulate=24h' \
    -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
    -d '{"action":"block","domain":"tiktok.com","groups":["kids"]}'
  # "simulation": {"rows": 183204, "newlyBlocked": {"queries": 412, "devices": 2,
  #   "topNames": [{"name": "www.tiktok.com", "queries": 300, "devices": 2, "list": "quick rule: tiktok.com"}]}, ...}
  ```
  The window ends now, including the second the request arrives in, so a query logged a moment ago is replayed. `simulateUntil` moves the end back (`-24h`, or an RFC 3339 time); `now` is the same as leaving it out. A change that can't affect an answer, such as an alert rule or the exclusions, answers `"applicable": false` instead of replaying anything.
- **A whole configuration:** `POST /api/v1/simulate` takes the shared sections as JSON, the way a Git commit's TOML becomes. `wayline config simulate` reads the TOML for you, so you can test a commit before pushing it:
  ```sh
  WAYLINE_TOKEN=... wayline config simulate shared.toml --window 24h --url https://dns.example.com:8053
  # 183204 logged queries from 2026-10-08T12:00:00.000Z to 2026-10-09T12:00:00.000Z
  #                  QUERIES  DEVICES
  # newly blocked    412      2
  # ...
  ```
  Node-local sections in the file are ignored.

How it works, and its limits:
- **Only the change is compiled.** The running filter is reused. Lists the change adds or edits are compiled on the side, in a temporary snapshot that is removed afterwards, and their matches are merged with the running ones by the usual precedence. A list being removed simply stops taking part.
- **What is decided again:** who may query, local records and zones, quick rules (at each query's own time), schedules (likewise), list rewrites, the lists, the AAAA filter, group rewrites and safe search, and the upstream group a query would go to. Rate-limited, malformed, and dropped queries never reached those steps and count as unchanged. A pause of blocking isn't replayed: both sides are decided as if nothing were paused.
- **Devices** are recognized again by address. A device that was recognized by its MAC address or client ID when it asked keeps the group its queries were logged with, and the result notes it. A quick rule for a device named only by its MAC address (no address among its keys) isn't counted for it, because the log holds the address a query came from, not the MAC the device was recognized by.
- **Bounds:** one simulation runs at a time per node (a second one gets `409 simulation_busy`, retry in a few seconds). Each node reads at most `[simulate] max_rows` queries, newest first, for at most `max_secs` seconds, at background priority; past either bound the answer says `partial`. The window is at most 7 days.
- **Clusters:** every node replays its own log, and a controller also replays the logs its resolver pods ship to it. The counts are added up, and a node that didn't answer is listed in `missingNodes`.
- **Local files:** a simulation run by someone who isn't an administrator can name only the local files (a list's `path`, a zone's `file`, `[local] hosts_files`, an upstream's `tls_ca`, `tls_client_cert` and `tls_client_key`) and plugin upstreams that the configuration in effect already names. Anything else is refused before it's read: `POST /api/v1/simulate` answers 422 naming the field, and a dry run's simulation answers `"available": false, "reason": "local_file"` (the dry run itself is unchanged). An administrator's simulation is unchanged (ADR-180).
- **Downloads follow this node's rules:** a list the candidate adds or changes is fetched and compiled with this node's `[filter]` settings for link-local addresses, size, time, `compile_memory` and `max_regexes` (a candidate's `[filter]` applies only after a restart), and a list's own `max_bytes` can't go past what this node allows for that list now. One simulation reads at most 4 added or changed lists by URL or from a file, whose size limits add up to no more than 4 times this node's `max_list_bytes` (the default `fetch_concurrency` is 4, so it holds no more list text than the node's own refresh does). Past that, `POST /api/v1/simulate` answers 422 naming the limit and a dry run's simulation answers `"available": false, "reason": "download_limit"`, before anything is fetched: simulate fewer list changes at a time. The one-at-a-time bound covers the downloads too. That holds for every caller (ADR-180).
- **Privacy:** at query-log privacy level 1 names are stored hashed, so a change that depends on names can't be replayed (`"available": false, "reason": "privacy_level"`). Moving a device between groups still can: its queries count as unchanged when the new groups decide alike, else as undetermined. At level 2 and above nothing can be replayed.
- DNS answering never waits for a simulation, and a simulation never asks an upstream or touches the cache. It's about decisions: it can't count names nobody asked, and it doesn't predict latency or what an upstream would answer.

Settings: `[simulate]` (Settings → Query handling → Change simulation in the UI): `enabled`, `plans_by_default` (agents' plans simulate even when they don't ask, see [Plans and approval](running/web-ui-api-and-agents.md#plans-and-approval)), `max_secs` (1 to 300, default 20), `max_rows` (at least 1,000, default 2,000,000), and `default_window` (default `24h`, at most `7d`). Metrics: `wayline_simulations_total{outcome}`, `wayline_simulation_duration_seconds`, `wayline_simulation_rows_total`.

## Who can query, and how often
```toml
[access]
# Default: private ranges, CGNAT/Tailscale (100.64/10), link-local, loopback. Everyone else: REFUSED.
allowed_networks = ["192.168.0.0/16", "fd00::/8", "127.0.0.0/8"]

[ratelimit]
queries = 1000          # per client per window (bursts allowed up to this)
window_secs = 60
action = "refused"      # or "drop"
exempt = ["127.0.0.0/8", "::1/128"]
ipv6_prefix = 64        # a device's rotating IPv6 privacy addresses share one budget
```
Wayline is never an open resolver by default. If you widen `allowed_networks` to everything, a warning is logged at startup.

Zone transfer requests (AXFR, IXFR) are answered `REFUSED` (with the extended error "Not Supported") and never forwarded: Wayline serves no zones to transfer. An old DNS server still trying to sync a zone through Wayline shows in the query log as `TYPE252` or `TYPE251`, status special.

`[ratelimit]` applies on reload, with no restart. The default of 1,000 queries a minute per address suits homes where each device has its own address. A router or proxy that forwards for a whole network shows up as one address, and would be refused above about 17 queries a second: add it to `exempt`, or raise `queries`. A forwarder in `[clients] trust_edns_ecs_from` doesn't: each client it names has its own limit, and the forwarder ten times `queries` for all of them.

The table of addresses the limit keeps track of has a fixed size: 32,768 entries, in 32 parts of 1,024 each (about 5 MiB when full; a forwarder takes a second entry beside its own address). Which part an address is in is decided by a hash with a random seed that the resolver draws when it starts. When a part is full, an entry whose budget is full again (the address has been quiet long enough that forgetting it changes nothing) makes room for a new one. If every entry in a part is still in use, each address in that part that has no entry (a new one, or one that was dropped) shares one budget with the others in the same part, ten addresses' worth (ten times `queries` per `window`: 10,000 a minute at the defaults), until entries are free again, and it can be refused while within its own limit. An entry stays in use until the budget it has used is refilled (`window` divided by `queries` for each query: 60 ms for one query at the defaults), so a part fills only while new addresses arrive faster than that: at the defaults about 17,000 a second into one part, about 546,000 a second for all of them; with `queries = 2` and `window = 3600`, about 0.6 a second per part and 18 a second in all. Entries in use are never dropped for a new address, so asking from many addresses does not reset anyone's limit (ADR-250).

- **Adjust it in the UI:** **Settings → Query handling → Rate limit** shows the limit in effect (from the config file, or changed here) and edits it: queries per window, the window, what a limited client gets (`refused` or `drop`), the addresses never limited, and in the Advanced view how clients are grouped (`ipv4_prefix`, `ipv6_prefix`). **Check** shows what the change does first. **Revert to the file** goes back to `[ratelimit]` in the configuration. A change replaces the whole section, so fields left out take the defaults, not the file's values, and the list of exempt addresses is replaced too (keep `127.0.0.0/8` and `::1/128`).
- **Through the API:** `PUT /api/v1/ratelimit/default` with the same fields as `[ratelimit]` (add `?dryRun=true` to preview), and `DELETE` to revert; `GET /api/v1/config/entries?kind=ratelimit` shows the limit in effect and its source. Agents need `config:write:ratelimit`, and AI agents can plan a change with the MCP tool `plan_set_ratelimit`. On a node whose configuration comes from Git, the response says what to add to the repository.

### The advertised UDP size
```toml
[dns]
edns_payload = 1232     # 512 to 4096; needs a restart
```
This is the UDP payload size announced in EDNS(0) answers (RFC 6891), and the largest UDP answer sent to a client that announces at least as much; bigger answers are cut and flagged truncated, and the client retries over TCP. 1232 is the DNS Flag Day 2020 value and avoids IP fragmentation on almost every path. Raise it only on a network known to carry larger datagrams (jumbo frames, an IPv6-only network that doesn't fragment). The ceiling is 4096, the size of the UDP workers' send buffer.

### Which node answered (NSID)
```toml
[dns]
nsid = true
```
Answers carry this node's name in the NSID option (RFC 5001) when a query asks for it, so you can tell which node or pod answered when several share one address (a load balancer, resolver pods):
```
$ dig +nsid example.com @192.168.5.112
; NSID: 74 65 6c 6c 74 61 6c 65 64 6e 73 2d 72 65 73 6f 6c 76 65 72 ... ("wayline-resolver-786d9bf5df-c6pr8")
```
- The name is `[node] name`, or the host name (a pod's name in Kubernetes). It's added only to answers whose query asked for NSID; others are unchanged.
- Off by default: any client allowed to query sees the name. In a cluster, `[dns]` is shared, so one setting turns it on everywhere, and each node answers with its own name.

## Special names
Handled before anything else (each can be turned off under `[special]`):

| Name | Answer | Why |
|---|---|---|
| `localhost`, `*.localhost` | 127.0.0.1 / ::1 | RFC 6761 |
| `*.invalid` | NXDOMAIN | RFC 6761 |
| `use-application-dns.net` | NXDOMAIN | stops Firefox from silently switching to its own DoH (`block_firefox_canary`) |
| CHAOS class (`version.bind`, …) | REFUSED | no fingerprinting (`refuse_chaos`) |
| reverse lookups for private IPs | NXDOMAIN | your LAN layout stays off public resolvers unless a local record or a `[[route]]` covers it; a group's own `upstreams` doesn't (`private_ptr_nxdomain`) |
| `resolver.arpa`, `_dns.resolver.arpa`, … | NOERROR, no records | encrypted-DNS discovery (RFC 9462): answered here, never forwarded, unless a local record or a `[[route]]` for `resolver.arpa` or a name below it covers it (`resolver_arpa`) |

`.local` names are passed through unchanged (many Active Directory domains use them; route them with `[[route]]`).

Reverse lookups of private addresses (`20.1.168.192.in-addr.arpa`: the ranges `10/8`, `172.16/12`, `192.168/16`, `100.64/10`, `169.254/16`, `127/8`, `0/8`, `fc00::/7`, `fe80::/10` and `::1`) describe your network, so they don't leave it unless you say where they go. Local records and zones answer first. Any `[[route]]` that matches one forwards it: a route for your reverse zone (see [Routing](#routing-conditional-forwarding)), for `arpa` or `.`, or a `match_group` or `match_qtype` route. A group's own `upstreams` ([Upstream servers per group](#upstream-servers-per-group)) doesn't: the group's devices get NXDOMAIN for them, as every other device does, while their other names go to the group's servers.
- **If a group's upstream servers know these names** (your router, an office resolver), add a route for that group. This one sends every PTR question of the group's devices to its upstream group, as releases before 0.9.0 did, for a device in that group only: a device that is also in a higher-priority group with its own upstreams follows this route for its PTR questions too (before, they went to that group's servers).
  ```toml
  [[route]]
  match_group = ["Office"]       # the group
  match_qtype = ["PTR"]
  upstream_group = "office"      # the group's `upstreams`
  ```
  To send only your reverse zone there, use `match_suffix = ["168.192.in-addr.arpa"]` with the same `match_group` instead of `match_qtype`; that also covers the zone's other record types. With `[dnssec] mode = "validate"`, use that reverse-zone route and add `dnssec_nta = true` (or list the zone under `[dnssec] negative_trust_anchors`): a route without `match_suffix` can't carry a trust anchor, so your resolver's answers for these names are validated, and can fail.
- **In the web UI,** **Send a domain to another server** with your reverse zone (`168.192.in-addr.arpa`) and these servers does the same for every device, not only the group's (it sets the trust anchor too).
- **`wayline config check`** warns about a group whose upstream servers are all at private addresses (given by address, not by name; loopback isn't counted) and that no route sends these lookups for. It names the route above and the web UI's way, and with `validate` the trust anchor.
- **During a rolling upgrade** to 0.9.0, nodes on an earlier version still send these lookups to the group's upstream servers, and upgraded nodes answer them here, so a device can get different answers from different nodes until every node runs 0.9.0. A route like the one above gives the same answer on both.
- **`[special] private_ptr_nxdomain = false`** turns the rule off: every reverse lookup goes where the routes send it, a group's own `upstreams` included.

`_dns.resolver.arpa` is the name a device asks to find an encrypted resolver (DDR). RFC 9462 says a resolver answers it itself, so Wayline doesn't pass it to your upstreams: their own answer, about their own encrypted endpoints, can't be validated (`[dnssec] mode = "validate"` would answer SERVFAIL). The answer says there's no encrypted endpoint to discover, and the device keeps asking Wayline as before. Wayline doesn't advertise encrypted endpoints of its own there yet.
- **To forward it anyway** (to your own DDR responder, say), add a `[[route]]` whose `match_suffix` is `resolver.arpa` (or `_dns.resolver.arpa`). Add `match_group` to forward it only for that group's devices. No other route forwards it: a route for `arpa` (every reverse lookup to your router, say) or for `.`, a group's own `upstreams`, and a `match_group` or `match_qtype` route without a suffix send their devices' other names to their upstream group, and `_dns.resolver.arpa` is still answered here, so your router's or its provider's discovery record doesn't reach your devices.
- **`[special] resolver_arpa`** (default `true`) turns this off: the name is forwarded again. It's shared by the cluster and applies without a restart. Don't write the key into a node's own file, `true` or `false`, until every node is upgraded: an older build refuses any `[special]` key it doesn't know, so it won't start with `resolver_arpa` in its file, and an older replica refuses a shared configuration that has it (`shared configuration: unknown field …`; it keeps serving the last one it had). What the primary shares has the key only when it's `false`, so at the default older nodes aren't affected.

## Routing (conditional forwarding)
```toml
[[upstream]]
name = "home-router"
url = "udp://192.168.1.1"

[[upstream_group]]
name = "lan"
members = ["home-router"]

[[route]]
match_suffix = ["home.arpa", "168.192.in-addr.arpa"]   # local names and reverse lookups
upstream_group = "lan"
```
The longest matching suffix wins; routes can also match `match_qtype = ["PTR"]`.

**The health check of a forward.** While no query uses an upstream, the node checks it now and then
(and a benched one as soon as its time has run out) by asking it for the root's NS records
(`. NS`); a NOERROR or NXDOMAIN answer passes. A server
that answers only its own names (many routers, and a zone's authoritative servers) fails that
check when it answers that question with FORMERR or REFUSED, or not at all. With every member of
its upstream group failing, the group shows as down and the health level as severe, which also
holds back a [failover drill](#failover-drills). (A server that answers FORMERR or REFUSED is up,
so its failed checks count toward "more than half the time" and not toward "3 in a row": on a
node nobody queries it is benched after ten of them, about ten minutes (after 26 of them, about
26 minutes, if its last 50 attempts before had all been good), where one that answers nothing is
benched after three.) Make such a server a
[stub zone](#stub-zones-the-zones-own-servers) instead: its check asks the zone's SOA.

**When an upstream is benched.** Its circuit breaker opens, and it sits out for 10 seconds
(doubling to 5 minutes while it keeps failing), when more than half of its last 50 attempts
failed, or after three failures in a row that its own answers don't explain. A timeout during
which the upstream answered something else (a name it can't resolve in time, asked while it
answers the rest) is that name's doing and doesn't count toward the three, and attempts that ran
at the same time count once, so an upstream that is up isn't benched by one slow name asked as
A, AAAA and HTTPS. An upstream that answers nothing at all is benched after three windows one
after another: also when the only thing asked is one lookup that is retried window after window.
The converse holds as well: an upstream that times out on up to half of what it is asked and
answers the rest is not benched by these rules (the "more than half" rule needs more than half),
and a burst of fewer than ten timeouts that ended together, followed by silence, counts as one (ten or more that ended together bench it through the "more than half" rule).

Once the 10 seconds (or the doubled time) have run out, the node's own check, the question
above, decides whether the upstream is used again, within a quarter of a second, whether or not
queries reach it; a query is the trial only if that check hasn't started within 3 seconds. One
exception keeps a documented setup working: an upstream whose check was answered, but not with
NOERROR or NXDOMAIN (REFUSED, FORMERR or SERVFAIL for `. NS`: it is up, and it fails that
question, which is what a stub zone is for), is tried by the next query once its time has run
out, as before, so it recovers on a node with traffic; one whose check gets no answer at all
keeps the check as its trial. Each opening is counted by cause in
`wayline_upstream_breaker_opens_total{cause}` and written to the log once
(`upstream benched: its circuit breaker opened`, with the upstream, the cause, and the seconds
it stays open): see [Monitoring](running/monitoring.md#monitoring).

A benched upstream that is a group's member is what puts the group's backups in play: they are
asked only while no member has a closed breaker (a half-open one counts as benched, decided when a
query starts), and no query moves a benched backup's breaker until then (its own health check still
takes the half-open probe, and can close it). When every member and every backup is benched they are
all asked at once. See "Backup upstreams" above.

### Stub zones (the zone's own servers)
Forwarding asks a server to look the name up for you (recursion desired). A zone's own
**authoritative** servers won't: they answer only for their zones, refuse everything else,
and hand delegated sub-domains to other servers with a referral that a forwarder can't
follow. For those, make the domain a **stub zone** (BIND's `static-stub`, Unbound's
`stub-zone`): Wayline resolves names under it itself, starting at the zone's servers
instead of the root, and follows their delegations.
```toml
[[upstream]]
name = "corp-stub"
url = "recursive://"
[upstream.recursive]
stub_zone = "corp.example"
stub_servers = ["10.0.0.53", "10.0.0.54"]   # IP addresses, port 53

[[upstream_group]]
name = "corp"
members = ["corp-stub"]

[[route]]
match_suffix = ["corp.example"]
upstream_group = "corp"
dnssec_nta = true             # internal zones are usually unsigned
```
- **The configured servers win**, whatever the public delegation for the zone says, so an
  internal view (split horizon) is what clients get. They're asked without recursion, the
  fastest first, and a slow one is hedged.
- **Delegations are followed:** a sub-domain the servers delegate (`branch.corp.example` to
  `10.1.0.53`) is asked of its own servers, with the same bailiwick and glue checks as
  `recursive://`.
- **Names outside the zone** that an answer leads to (a CNAME to a cloud service, a server
  name in another domain) are resolved from the root servers, like `recursive://`. The root
  never sees the stub zone's own names.
- **Health checks** ask the stub's servers for the zone's SOA rather than the root's NS
  (which authoritative servers refuse, so a plain forward to them gets benched), and any
  answer except SERVFAIL counts as up, even REFUSED from servers that host only zones below
  it (a server that says it is failing for its own zone isn't up). A name under a delegated
  server that fails is a failed lookup, like with `recursive://`.
- From the UI: **Names on my network → Send a domain to another server**, and tick **These
  servers only know this domain**. Through the API:
  `PUT /api/v1/forwards/corp.example` with `{"servers": ["10.0.0.53"], "stub": true}`
  (agents: `plan_forward_domain` with `stub: true`).
- Unlike BIND's `type stub`, the zone's NS set isn't fetched from the servers: they're used
  as listed (`static-stub`). List every server you want asked.

## A warm cache after restarts
With `[cache] persist = true`, Wayline writes its cache to `<data_dir>/cache.bin` when it
stops, and reloads it when it starts. Upgrades and restarts then start with a warm cache
instead of a cold one.
- Only answers that can still be served come back (fresh, or within the serve-stale
  window), and the time spent down counts against them.
- They come back under the `[cache]` settings in force now: a `max_ttl` lowered before the
  restart bounds them, and their TTLs, as it bounds a new answer. A lowered `min_ttl` doesn't
  shorten them: the dump keeps their TTLs as they were stored, so they keep the rest of their
  life.
- A dump taken under different upstreams or routes, or another DNSSEC `mode` or negative trust
  anchors, isn't loaded, so an answer never reaches a client through the wrong upstream group
  or under another validation setting. The first start after an upgrade that adds a setting to
  this check doesn't load the dump of the version before it, and starts cold once.
- The file is owner-only, since it shows what was looked up. It's removed once loaded, so a
  crash never reloads old data.

**In a cluster**, a node that starts with an empty cache (a new resolver pod, a replica
after a restart) also asks the other nodes for their most-queried names, this hour and the
last, and resolves them in the background (20 a second, A and AAAA), so its first clients
find them cached. `[cache] warm_names = 300` sets how many; `0` turns it off.

## Cache tools
The **Cache** page (under System) shows each node's cache. In a cluster that's one card per
node; Kubernetes pods are told apart by pod name.
- **Per node:** the hit rate over the last hour and since start. How many answers it holds,
  and how much of its memory budget that uses. The last hour's lookups, prefetches, stale
  answers served, and evictions. Whether it started warm (how many answers it reloaded from
  the dump, or why it didn't). The `[cache]` settings in effect.
- **Charts:** the hit rate and the lookups per 15 s over the last hour, one line per node. A
  pod that just started shows a low hit rate while its cache fills.
- **What's cached:** what each cache holds by kind (answers, names that don't exist, no data,
  SERVFAIL, stale answers kept for serving stale, DNSSEC-validated: answers with the AD bit,
  which with [validation](#dnssec-validation) off is the upstream's claim, not a check made
  here; `validated` in the API), and its top 25 entries
  by hits, size, or nearest expiry. These walk the whole cache (a few milliseconds per 100,000
  entries, one shard at a time, off the query path), so they load when you open the page or
  press **Refresh**, not every few seconds. Select a name to look it up.
- The query log's **Why?** drawer has the same lookup for the name you clicked.

Each node samples its cache counters every 15 s and keeps an hour of samples (about 15 KiB).
API: `GET /api/v1/cache/stats` (with `settings`, `warmStart`, and `history`) and
`GET /api/v1/cache/entries?sort=hits|bytes|expiring&limit=25&node=`, which needs a viewer or
the agent scope `analytics:read`.
- **Look up** lists every cached answer for exactly that name: the query type (and the
  variants for clients that set DO or CD), the response code, the number of answers, whether
  DNSSEC validated it (the AD bit, `authentic` in the API: with validation off, the upstream's
  claim), how long it stays fresh (or how long it has been stale), and its hits.
  Looking doesn't count as a hit.
- **Flush this name** removes it; tick *and everything under it* to flush a whole subtree
  (`example.com` takes `www.example.com` with it). **Flush everything…** empties the cache
  after a confirmation. Flushing needs the operator role and is audit-logged as `cache.flush`.
- In a cluster, each node has its own cache. Stats and lookups show one row per node, and a
  flush applies to every node unless you pick one. A node that can't be reached is listed with
  the error, and the others still flush.
- Flushing doesn't clear devices' own caches; a phone or browser may keep the old answer for a
  few minutes. Blocked answers are never cached, so unblocking needs no flush. To change what a
  name resolves to, use a local record instead.

API: `GET /api/v1/cache/stats`, `GET /api/v1/cache/lookup?name=`, and
`POST /api/v1/cache/flush` with `{"name": "example.com", "subtree": true, "node": "pi"}` (every
field optional; an empty body empties every node's cache). Agents need `analytics:read` to
look and `ops:cache` to flush.

### Is the cache the right size?
Each node's card on the Cache page has a **Size** line: whether a bigger cache would answer
noticeably more lookups from memory, or a smaller one would do.
- **How it's estimated:** the cache follows a fixed sample of names (1 in 16) after they're
  evicted. When one of them is asked again while its answer would still have been fresh, the
  number of evictions in between says how much bigger the cache needed to be to still hold it.
  That gives the extra hits a cache 25%, 50%, and 100% larger would have had (the sample's count
  times 16). This is the SHARDS technique: a uniform sample of names keeps their reuse distances
  exact, so the estimate is good with a small fraction of the memory. It runs when an answer is
  stored or evicted, never on a lookup, and needs about 3 bytes per cached answer.
- **The verdict:** *could grow* when a size 25%, 50%, or 100% larger would have answered at least
  1% more lookups from memory (the smallest such size is suggested, with the `max_bytes` to set);
  *could shrink* when, after 100,000 lookups, nothing was ever evicted and the cache never held
  half its budget (it suggests the peak plus half, at least 4 MiB); *right size* otherwise;
  *learning* before 10,000 lookups.
- Since start: a restart starts the estimate over. In a cluster each node judges its own cache.
- `GET /api/v1/cache/stats` has it as `sizing`, the MCP tool `cache_advice` reads it, and
  `/metrics` has `wayline_cache_ghost_hits_total{size="1.25x"|"1.5x"|"2x"}` (estimated, cumulative)
  and `wayline_cache_peak_bytes`.

## DNSSEC validation
Wayline can check DNSSEC signatures on forwarded answers itself, instead of trusting the
upstream:
```toml
[dnssec]
mode = "validate"            # off (default) | validate | permissive
negative_trust_anchors = ["corp.example"]   # internal zones that aren't signed
```
- **Signed and valid:** the answer carries AD, for clients that ask (DO or AD set), whichever
  client asked for the name first.
- **Unsigned:** it's answered as usual, without AD.
- **The AD bit:** with validation on, only answers validated here carry AD; any other answer (a
  name in a zone proven unsigned, one whose validation left nothing to serve, a client that
  sets CD, a name under a negative trust anchor) never does, whatever the upstream set. With
  validation off, Wayline asks its upstreams for the AD bit on every query (RFC 6840
  §5.7) and passes it on to clients that set DO or AD. That AD bit is the upstream's own claim,
  not a check made here: it is only as trustworthy as the upstream and the path to it (an
  encrypted upstream protects the path), and a server or device on the path that copies a
  query's header bits into its answers makes every answer carry AD (the case RFC 4035 §4.6
  describes). Where that matters, turn validation on: then only answers validated here carry
  AD.
- **Signed but broken** (forged, expired, or tampered): SERVFAIL with Extended DNS Error 6
  (DNSSEC Bogus). In `permissive` mode it's answered anyway and only counted, which is
  useful for trying validation out.
- **NXDOMAIN and "no such record"** answers are checked too, using the zone's NSEC or NSEC3
  proofs.
- **Opting out:**
  - a client that sets CD (checking disabled) gets the unvalidated answer;
  - names under a negative trust anchor, or under a route with `dnssec_nta = true`, aren't
    validated. Domains forwarded from the UI's "Send a domain to another server" set that
    automatically. An entry in `negative_trust_anchors` that isn't a domain name is left out
    (and logged); write internationalised names in their `xn--` form.
- **Changing the setting:** a reload that changes `mode`, or the trust anchors
  (`trust_anchors_file`, or the keys in it), empties the cache, and one that adds or removes a
  negative trust anchor drops the cached names under it. An answer still being fetched at that
  moment is served to its client but not cached.
- **Speed:** it works on cache misses only, and a validated answer is cached with its AD bit.
  The first lookup in a new zone fetches its keys, and a cold start fetches the root's and
  the TLD's; after that the proofs of the keys are cached, and so are the validator's own
  answers. The validator keeps its upstream group's answers to the NS, DS, DNSKEY and SOA
  questions it asks itself (where a zone is cut, its DS, its keys, whether a name is a zone's
  apex): for their TTL, no longer than their signatures are valid, and 15 minutes at most. So one
  validation, or the next, doesn't ask the same question twice: a name three CNAMEs deep in an
  unsigned zone asks the zone's NS and DS once instead of once per name in the chain, and
  questions asked at the same moment (a device's A, AAAA and HTTPS questions for one name) share
  them. Every answer it serves is validated again, as a fresh one is; a validation that ends bogus,
  undecided or without an answer drops the answers it used, so the next one asks again; a client's
  own question always goes upstream; and a reload starts it empty (ADR-217).
- **Questions asked together:** the first lookup of a name used to ask, one after another, the
  questions of its walk: where each unsigned name of the answer lives in a zone (NS questions at the
  name and at its parents) and, for each zone, its keys and then its DS. With `[dnssec] prefetch`
  (on by default), the validator works those that don't depend on each other's answers out from the
  question's own answer, as soon as it has arrived, and asks them together; the validation then
  finds them in flight or answered. Every answer is checked as before: for upstreams whose answers
  depend only on the question no verdict changes, only when its questions are asked; timing and
  transient faults can make two runs differ, and so can a member that answers wrongly while another is
  up, or an attempt timeout as long as the query budget (ADR-230).
  - **Bounds:** at most 8 questions of one validation are out at once, a validation claims at most
    16 keys, and a node has at most 32 questions of all its validations out at once; with none free
    a validation asks one after another, as before, and nothing starts in the last 100 ms of the
    validation's deadline. The bounds count questions, not packets: with `recursive://` upstreams a
    question for a name several labels below its zone is up to 11 queries (a label at a time, RFC
    9156) and, after a chain of referrals, up to 96 (the recursor's own cap), and a group that hedges
    can send a question twice, so one validation sends up to 16 × 96 queries, at most 8 questions at
    once. These questions sit outside `max_inflight`. Where the library would stop early (a failed
    question at an unsigned owner), the plan has asked the owner's whole chain of parents: up to 16
    times the questions of one cold query. A plan's questions that time out are counted in the
    member's failures but don't open its breaker (the member's next attempt hands over to the next
    member at once for 10 s, as it does after a failed question).
  - **What isn't needed:** a question that its validation didn't end up asking ends within its
    budget, detached from the validation, and its answer is kept for its TTL when the validation
    ended with a verdict (secure or insecure) and dropped when it ended bogus, undecided or
    without an answer (so is every answer that plan kept). `wayline_dnssec_prefetch_total{type,result}`
    counts them (`asked`, `used`, `skipped`, `late`): `asked` minus `used` is the waste.
  - **Cost:** the sum of `wayline_dnssec_question_seconds_total` can now add up to more than the
    time of a validation, since questions wait together. Cold validations save the round trips that
    now overlap; on a warm zone where no round trip can be saved, planning adds about 20 to 30 µs
    per validation (within 0.2% once upstream hops are 5 ms or more). Link-by-link validation of a
    CNAME chain (below) stays one link after another, and a cache hit never reaches the validator.
  - **Switching it off:** `prefetch = false` asks one after another, as before, from the next
    reload on (validations already running finish as they were; nothing is flushed from the
    cache), restoring the previous sequential behaviour and timing exactly. It isn't written while
    it is on, since the cluster shares `[dnssec]` and an older node refuses a key it doesn't know:
    set `false` only once every node runs a build that knows the key. After a reload the old
    validator's questions still out run to their end, up to 32 more at once for a moment.
- **A slow first lookup:** a validated miss waits as any miss does, the query budget plus
  100 ms (2.1 s by default). If its validation is still running then (a cold start with a
  slow upstream, or full recursion to distant servers), the client gets SERVFAIL with EDE 22
  and the text "validation still running" (or, where an expired answer may be served and one
  is cached, that answer with EDE 3); the validation goes on, within twice the budget, and its
  answer is cached for the next question. When no upstream answered, the text stays "no
  upstream answered". The validation's own time, after the question's answer arrived (the
  keys, the proofs, its own work), is in `wayline_stage_duration_seconds{stage="dnssec"}`,
  beside the wait for upstreams in `stage="upstream"` (validations that finished within the
  client's wait; one that asked nothing, for a zone already proven unsigned, isn't counted)
  (ADR-202). Which questions the validator asked, and how long each kind waited, is in
  `wayline_dnssec_questions_total{type}` and `wayline_dnssec_question_seconds_total{type}`:
  `question` (the query's own), `ns`, `ds`, `dnskey` and `soa` (the lookups the proof of its answer
  needs: where the zone is cut, its keys, whether a name is a zone's apex; a question of the
  link-by-link validation below of one of those types counts there too), and `other` (any other
  type: the link-by-link validation's CNAME and end questions). They count every validation, also
  one that ends after the client's wait, and each question once however many upstreams the group
  tries. With `WAYLINE_LOG=debug`, each validation also logs one line, `DNSSEC: questions`, with
  the name and type, the verdict, whether it is a bogus answer's second validation (`retry`), its
  questions by kind with the milliseconds each kind waited (`by_kind`, such as `question 1/310ms
  ns 5/1490ms ds 1/12ms +3 kept`, where `+3 kept` are answers from the question cache below, or
  from the same question in flight, also counted in `kept`), and its own time after the question's
  answer arrived (`own_ms`) (ADR-216).
- **A bogus answer from one upstream:** in a group with more than one upstream, an answer that
  ends bogus is validated once more through the other members, before it is refused (or, in
  `permissive`, served), within the same deadline, when another member's breaker is closed.
  - The upstream left out is the one that answered the question. Every lookup of the second
    validation (the question, the keys, and the unsigned-zone proof below) leaves it out, and
    the second validation has a validation cache of its own. With `failover`, the default,
    every lookup of a validation goes to that upstream; with `round_robin` (and partly
    `fastest` and `parallel`) a key lookup may have gone to another one.
  - Its answer is served only when it is secure or insecure; an indeterminate one is nothing to
    serve, and the first verdict stands. When it proves the zone unsigned without an answer of
    its own, the answer is then fetched without validation through the whole group, as every
    name of a zone proven unsigned is.
  - A question that is bogus without that upstream too isn't asked again without it for a
    minute, so a name that is broken everywhere costs at most one validation more per upstream
    a minute; one whose second validation always runs out of time is tried again on every
    question, within the same deadline. At most 8 run at once, and a group of one upstream
    asks nothing again.
  - The second validation can make a refused answer arrive after the client's wait: SERVFAIL
    with EDE 22, or an expired entry with EDE 3, in place of SERVFAIL with EDE 6; in
    `permissive`, a bogus answer that was served at once now comes after it.
  - Counted in `wayline_dnssec_retries_total{result="served|bogus|failed"}` (`failed`: nothing
    to serve, which is no answer in time, an indeterminate verdict, or an upstream failure);
    the per-upstream DNSSEC counts give the bogus verdict to the upstream that answered the
    question, one verdict per question (ADR-201).
  - An upstream that gives bogus answers still counts as healthy (it answered: a broken zone is
    bogus at every upstream), so with `failover` it stays first; a group without it, or a
    negative trust anchor, avoids the extra lookups.
- **Counted** in `wayline_dnssec_validation_total{result="secure|insecure|bogus|indeterminate"}`,
  once per question, with the verdict it ends with.
  In `permissive` mode each bogus answer is also logged at INFO with its name, type, and
  EDE code (`DNSSEC: bogus answer served (permissive mode)`), so a trial shows which names
  `validate` would refuse.
- **Indeterminate** (validation couldn't finish, such as the validator's depth limit, or an
  answer that doesn't reach its question, below): served without AD, in both modes; when
  validation left nothing to serve, the answer is fetched again without validation.
- **Unsigned zones:** before refusing an answer, Wayline proves whether its zone is
  simply unsigned, and if so serves it as insecure. The proof is the parent's signed denial
  of the zone's DS, made only of records of the parent zone (or of an unsigned top-level
  domain), which must also show that the name is a delegation: the record at the name lists
  NS and neither SOA nor DS; or, in an NSEC3 Opt-Out zone such as `.com` or `.org`, the
  record of the name's parent (which must not itself be a delegation) and an Opt-Out record
  covering the name. This corrects the validation library's verdict on CNAME chains in
  unsigned zones (`www.netflix.com`, `www.amazon.com`). Names below parked domains whose
  servers answer an SOA for every name (`www.smithsonianmag.org`) were corrected the same
  way; since hickory-net 0.26.4 the library judges them insecure itself. From v0.3.0 to
  v0.7.0 the proof didn't succeed under NSEC3 Opt-Out parents. Proven zones are remembered
  per upstream group, as long as the proof's records' TTL allows and at most 15 minutes
  (ADR-098, ADR-184), and names under them aren't validated again until then. A "no such
  name" or "no such record" answer that the validation library itself judges insecure starts
  the same proof for its zone, once (the answer's SOA only says where it ends; a top-level
  domain is never proven, and a signed zone never remembered), so the next names in that
  zone skip validation instead of each costing a walk of their own (ADR-203). That first
  denial in a zone waits for the proof (usually an SOA and a DS question, within the
  validation's deadline); the proof runs one at a time per zone, and only while more than
  half of the proofs' slots are free, so the proofs above always find some. When the memory
  of proven zones is full, zones whose proof expired make room first; if every zone in it
  still holds, the half that expires soonest goes. A name queried
  while Wayline hasn't cached its parent zone's keys
  yet (right after a start, say) can still fail for up to a minute, and works again after
  that minute; and
  a parent zone whose NSEC3 records use more than 100 iterations can't prove its unsigned
  zones.
  The whole validation, proof included, ends within twice the query budget (4 s by default),
  at most 8 proofs run at once, and a name that couldn't be proven isn't tried again for a
  minute: when it can't be proven, the answer stays bogus (or, with no answer at all, stale
  or SERVFAIL as for any upstream failure).
- **Memory:** each upstream group's validation cache keeps at most 8,192 record-set proofs,
  about 13 MiB at most; the least recently used go first (ADR-196). A record set validated
  again while its proof is still kept costs no key lookups. Each group's question cache (above)
  keeps at most 2,048 answers and 4 MiB, and no answer over 4 KiB; when it's full, expired answers
  go first, then the half that expires soonest. A bogus answer's second validation through the
  other upstreams has a question cache of its own per upstream it leaves out, an eighth of that,
  and never reads the group's (ADR-217). `wayline_dnssec_question_cache_total{type,result}`
  counts its answers (`hit`) and the questions it could have answered that went upstream (`miss`),
  and `wayline_dnssec_question_cache_entries` and `_bytes` what it keeps.
- **Denials behind a CNAME:** the validation library checks a "no such record" or "no such
  name" proof against the name that was asked, but after a CNAME the proof is about the chain's
  last name (`www.paypal.com AAAA`). Before refusing such an answer, Wayline validates it
  one link at a time, each as a question of its own (the CNAME at each name, then the question
  at its target), and serves only what those answers validate, with the weakest link's verdict:
  secure (with AD), or insecure when a link is in a zone proven unsigned as above
  (`c.pki.goog`). This only looks at answers the library refused or found bogus (also those
  the wildcard check below marks bogus), on cache misses, in both modes: at most 8 links, 4 such
  validations at once, within the same deadline. A link that doesn't validate, or gets no
  answer in time, leaves the answer bogus, and that question isn't validated this way again
  for a minute (ADR-188).
- **Answers that reach their question:** an answer with records is secure only when it holds
  the asked type at the name, or at the end of its CNAME chain, or a signed proof that that
  name has none (for a CNAME, DS or ANY question: a CNAME, a DS or CNAME, or any record at the
  name); otherwise it's served as it came, without AD, counted as indeterminate, and kept 300 s
  at most (its answer records' TTLs are lowered to 300 s; `[cache] min_ttl` above that, or
  serving stale answers, can keep it longer), in both modes. When validating link by link, a
  last link that holds neither leaves the answer bogus (ADR-195).
- **Wildcard answers:** every wildcard answer in a zone signed with NSEC is checked against
  RFC 4035 §5.3.4 before it is served: the zone's signed NSEC must show that no closer name
  exists, otherwise the answer is bogus and handled as any bogus answer (the unsigned-zone
  proof, then link by link when it starts with a CNAME). So an answer from a wildcard right
  above the name validates (`nasa-gov.go-vip.net A`, and `www.nasa.gov A` through its CNAME),
  and so does a wildcard CNAME further down whose chain ends in an answer, in one lookup (a
  NODATA behind one is validated link by link). An answer with a second signature
  that isn't verified (during a key or algorithm rollover) is served without AD, as elsewhere.
  The check reads only the answer itself, on cache misses, in both modes. Zones signed with
  NSEC3 are left to the validation library: the check is skipped only beside a verified NSEC3
  record of the zone that signed the answer (ADR-188). In every zone, an answer with a record
  of another name made from a wildcard is validated link by link, each name for its own
  question; in a zone signed with NSEC3, a wildcard's record set at the name needs the zone's
  NSEC3 record covering its own next closer name, otherwise the answer is bogus (ADR-195).
- **Before switching to `validate`:** run `permissive` for a while and read the log; only
  names that are really broken (like `dnssec-failed.org`) should show up.
- **Non-existent names answered locally** (RFC 8198, `aggressive_nsec`, on by default): a validated "no such name" from a zone signed with NSEC proves a whole range of names absent. A later question inside a proven range is answered from it: NXDOMAIN (or NODATA for a missing type), signed, with AD, and without asking upstream. A typical win is a home network's stray queries for made-up top-level names (`printer.lan`, `wpad.home`), which the root zone's NSEC records cover. Only proofs that validated as secure are used, only for as long as their TTL and the zone's negative TTL allow, and never below a delegation. A `DS` question is never answered from the NSEC at a zone's own apex (a delegation's answer comes from the parent side), and a name that has names below it (an intermediate name with no records of its own) is asked upstream. Zones signed with NSEC3 (hashed names) still ask upstream. Counted in `wayline_dnssec_synthesized_total`; `[dnssec] aggressive_nsec = false` turns it off.
- **Why it failed:** a bogus answer's SERVFAIL says why when its signatures show it: EDE 7 (signature expired), 8 (signature not yet valid), 10 (signatures missing), else 6. A clock that's far off shows up as 7 or 8 everywhere, which is worth checking first.
- **Trust anchors:** the root's 2017 and 2024 keys are built in, so the root key rollover needs nothing from you. To use other anchors (a future key before Wayline is updated, or a test root), give a file of DNSKEY records in zone-file form, as `dig DNSKEY . +noall +answer` prints them or Unbound's `root.key` holds:
  ```toml
  [dnssec]
  mode = "validate"
  trust_anchors_file = "/etc/wayline/root.key"
  ```
  It replaces the built-in anchors; a file that can't be read or holds no key is logged and the built-in anchors stay. The file is for the root's keys: `wayline config check` warns when it holds keys of other names, and names them. Automatic tracking of key changes (RFC 5011) isn't done (ADR-086).

## Clusters

Nodes can form a cluster: the first node creates it and holds the cluster's certificate
authority (it's the **primary**); others join with a token and then keep an encrypted,
mutually authenticated link (mTLS over HTTP/2) to it. **The primary's configuration and
blocklists reach every node within seconds.** Failover is manual, or automatic with a third
voter such as a small witness (below), and **every node's
dashboard and query log show the whole cluster**. Changes made in any node's UI or API go to
the primary. DNS never depends on the cluster: a node answers the same whether its peers are
up or not.

**Finding the primary.** A node dials the addresses it joined with and the ones the primary
advertises; if none answers, it attaches to another eligible node, so it still gets the
cluster's state. While it is attached to a node that isn't the primary, it looks for the
primary again every 2 to 30 seconds (jittered, backing off; the first look comes 1 to 2
seconds after the link has said Hello, or, if it hasn't within 10 seconds of the node starting
to connect, 1 to 2 seconds after that) and moves back as soon as it answers, with
`cluster: the primary answers again` in the log (`leaving=` is the link it leaves,
`next=` the address that answered, which it tries first). It never moves to an address
of a node it knows is not the primary. Only the node's own link counts: the primary also opens
links to eligible nodes, and one of those doesn't stop the search. Configuration and blocklist
files always come from the primary (another replica has none to give), over the node's own
link when that's to the primary, else from the primary's addresses directly. That is the node
the version itself names (versions are signed), at the addresses the cluster's registry lists
for it, so it holds right after an election too. Each time the
link comes up the log says where: `cluster: linked to a peer` with its URL and node ID.
A node that is elected, or steps down, while its links stay open (after a drill, a maintenance
handover, or an election without a restart) says so on every link it has, so its peers know at
once. Only a node that can lead counts as primary: one the registry lists as eligible, not a
witness. A node on 0.9.0 or earlier says so only on links that open afterwards; its peers still fetch its
versions from it.
Once it has moved back, the two replicas drop each other from their peer lists within about
18 seconds: a replica keeps a silent peer it has no stream to only if it expects to hear from
it, the primary (the node that said so when its stream opened, or the one named by the last
version the replica applied, which covers a node promoted since) and, under automatic failover,
the other voters. So a link like this one doesn't leave `WaylineClusterPeerDown` firing. A
replica that is really down is reported by the primary.

This is true of the Prometheus metrics and the peers in `/api/v1/system/info`. The Cluster
page, `/api/v1/health` and the in-app node-down alert also list the nodes the cluster registry
has and this node has no entry for, as down with no link.
On a replica that includes the other replica once it has been forgotten, as it already does for
a replica that never had a stream to it. The link-less row appears after the node you're on has
been up for about a minute and a half.

**One view of the whole cluster.** Open any node's UI and the dashboard, top lists, latency,
groups, query log, and live query stream cover every node:
- The node you're on asks its peers over the cluster link and merges what they send:
  - counts add up;
  - top lists merge their counts and error bounds;
  - latency percentiles are exact: the nodes send their latency histograms, and the merged
    histogram gives the percentiles (a node on an older version sends percentiles, which are
    weighted by its query count instead);
  - query-log rows interleave by time, and each row shows the node that answered it.
- A node that doesn't answer within 2 seconds is left out, and the page says so ("Partial
  results: pi didn't answer"). It never hangs. The API lists those nodes in `missingNodes`.
  A witness (see automatic failover, below) holds no data, so it is never asked and never
  listed.
- Other nodes are asked about a range of time up to a limit: a request for more than 256
  windows of 240 buckets a node (over 17 hours of seconds, 42 days of minutes, or 7 years of
  hours) is answered from this node alone, with the other nodes in `missingNodes`. Every range
  the API documents (15 minutes of seconds, 7 days of minutes, 400 days of hours, and every
  day) is well under it. Reads that ask many nodes about many windows are limited by count as
  well: one read makes at most 4,096 calls (a node and a window of time is one call, so all of
  history by the day is 87 calls a node, and a cluster of 48 nodes, this one and 47 others, can
  ask for it whole; the range gains a window every 240 days, and the number of nodes is 4,096
  divided by the windows, rounded down, plus this node, so it falls by one every one or two
  windows), and all the reads together have at most 32,768 calls running or holding an answer
  their read hasn't taken yet. They are limited in bytes too: the answers the other nodes send to
  one read can be at most 20 MiB, and the answers all reads hold 40 MiB. An answer that would
  pass that is dropped as it arrives, and its node is listed in `missingNodes` as one that didn't
  answer; the rest of the read is kept. On a cluster of 3 or more nodes that happens to the API's
  longest ranges (7 days of minutes or 400 days of hours, about 15 MiB of answers from each other
  node). The dashboard at 48 hours makes two minute reads on each refresh (the summary and the
  chart), each up to 2,881 buckets from every other node; a refresh stays whole while those
  buckets average under about 3.6 KB each as JSON on 3 nodes, 2.4 KB on 4 or 1.8 KB on 5 (a
  4-node home cluster measured 0.5 to 0.9 KB, about 1.8 MiB a read), and comes back partial
  above that. Two viewers refreshing at the same moment share the 40 MiB, so one of them can see
  a partial refresh, which the next poll heals. The limit is there because reading a range takes
  the node that merges it about 7 times the answers' bytes in resident memory (4 to 6 times in
  heap): on a node with no data of its own, one read at 20 MiB took it to about 185 MiB. It
  bounds the other nodes' answers only, not this node's own part of the read and not reads that
  merge at the same moment, so two such reads, or one on a node with a week of its own minutes in
  big buckets, can still pass the 256 MiB the Pi's service may use. A read over the 4,096 is
  answered from this node alone, with the other nodes in `missingNodes`, every time, and so is
  the part of a read over 20 MiB: narrow the `scope`, or ask for a coarser `step` or a shorter
  range. A read that finds too many reads waiting, the call limit spent, or the 40 MiB held is
  answered the same way, and works again a moment later. In Kubernetes, the controller counts
  each resolver pod as a node. A node that refuses cluster reads, for any of these reasons,
  says so in its log as a warning, once a minute at most, and counts them in
  `wayline_federated_refused_total{reason}` (`waits`, `spent`, `ceiling`, `bytes`).
- `scope` on a stats or query-log request narrows it: `cluster` (the default, every node),
  `site:<name>` (the nodes of one site, e.g. `site:k8s`), `node:<name or ID>` (one node, by
  site, pod, or node ID), or `node:local` (the node you're asking). For example
  `GET /api/v1/stats/summary?scope=site:home-pi`. An unknown site or node is a 400;
  `missingNodes` lists only nodes inside the scope that didn't answer.
- The live query stream follows every node too, about half a second behind for other nodes,
  each row naming its node. The rate cap is shared between the nodes. `scope=node:local`
  watches only the node you're on.
- Settings and Explain are always this node's own.
- Nodes answer each other's reads whether or not their own API is on.

**What a node answers, and how much at once.** A node answers the requests its peers send on
their links (reads for the dashboard and query log, configuration writes forwarded to the
primary, shipped query logs, votes) within a bound: each link may have 512 requests being
answered at once, and the node 2,048 over all its links. The most one read sends a node at once
is a request for each window of a range of time (at most 256; 43 for 7 days of minutes), and the
dashboard refresh makes two such reads, so a link's 512 is five refreshes of 7 days of minutes at
once and the node's 2,048 is 23 nodes with a dashboard open on that range at the same moment:
the limit assumes that a cluster has a handful of nodes that serve a UI (a resolver pod serves
none). A request over the bound is answered `this node is busy answering other requests; try
again shortly`, and the dashboard lists that node as one that didn't answer for that read, with
those windows or nodes missing. Every such answer is counted in
`wayline_cluster_rpc_busy_total{lane}` and the log says `cluster: answered <n> request(s) in the
<lane> lane "busy"`, at most once a minute for each lane: a rate above zero for long means the
node is asked for more than it answers at once. The cluster's own upkeep has places of its own
(16 a link, 128 a node: votes and lease renewals, handovers, certificate renewals), and so does a
resolver pod leaving (8 a link, 64 a node; a leave told busy only means the pod shows as down
until `ephemeral_ttl_secs` has passed). The places isolate admission: a node whose reads fill
them still takes a vote or a renewal at once. The election's work also runs on threads of its
own and its frames on a channel of their own on a link, which the link's writer looks at first:
a vote's frame goes out next, after the frame being written, and doesn't wait behind the answers
of reads queued before it. A link whose peer reads nothing still delays everything sent to that peer. A resolver
pod is answered the top domains of the cluster, which its cache warm-up asks for at start, the
device names (every node names a client the same way) and the Kubernetes workload table, and
is refused every other read (the query log, devices, anomalies, configuration entries). A peer
the registry doesn't list is answered none of those three, nor a drill call: a node that has just
joined sees every peer that way until its first version arrives with the cluster's member list,
and its reads show the others as nodes that didn't answer for those seconds.

**Keeping a node's query log on another node (ship mode).** A node with little or
wear-sensitive storage, such as a Pi on an SD card or a pod without a volume, can hand its
query log to another node:
```toml
[telemetry]
mode = "ship"
[telemetry.ship]
# to = "k8s"            # a node ID or site; default: the primary
# buffer_bytes = "64MiB" # kept here while the target is unreachable; the oldest goes first
# interval_secs = 300    # how often the log is closed and sent
```
- The node writes its query log as usual, but keeps at most `buffer_bytes`. At least every
  `interval_secs` it closes the current file and sends it to the target over the cluster
  link. Once the target has checked and stored the whole file, the node deletes its copy.
- The target keeps shipped logs under `<data_dir>/qlog-nodes/<node-id>/`, with its own
  retention. Its query-log search includes them, and each row shows the node it came from.
- A query-log search scoped to one node (`scope=node:<name or ID>`, or `node:local`) reads that
  node's rows wherever they are: its buffer on the node, and what it delivered on the node that
  keeps it (every other node is asked for what the node delivered to it; a node too old to know
  that read is listed in `missingNodes`, and so is every member that isn't connected, since it
  may keep part of that node's log). On the target itself, it reads only the target's own rows,
  not the logs others shipped to it. While the target runs an older version (a rolling upgrade),
  it still answers with the logs shipped to it too; those rows keep the node they came from.
- Every row lives in one place at a time: the sender's buffer until it's delivered, then the
  target. So cluster-wide searches never count a row twice, and recent rows are searchable
  from the sender through the cluster until they're delivered.
- If the target is down, files wait in the buffer and go out when it's back; beyond
  `buffer_bytes` the oldest are dropped. Metrics: `wayline_qlog_ship_pending_segments`,
  `wayline_qlog_ship_errors_total`, and on the target
  `wayline_qlog_received_segments_total`.
- Dashboard counts go too: every `interval_secs` (at most a minute) the node sends its last
  30 minutes of per-minute counts to the target, which keeps them for 7 days. While the node
  answers, the dashboard uses its own numbers; once it's gone (a Kubernetes resolver pod
  replaced in a rollout), the target's copy keeps its traffic in the cluster's history
  instead of the totals dropping. Ranges past 7 days use what each node kept itself.
- To spare an SD card entirely, put the buffer on a RAM disk: the query log lives in
  `<data_dir>/qlog`.

**What's shared and what stays per node.** The primary shares upstreams, routes, local
records, lists, groups, devices, access rules, rate limits, and special names, including
what was added in its UI or API. Each node keeps its own `[node]`, `[[listen]]`, `[cluster]`,
`[api]`, `[auth]`, `[telemetry]`, and `[cache]` from its own config file. So:
- **Change configuration in any node's UI or API.** On a replica, a change to devices, local
  names, or forwarded domains is passed to the primary:
  - the primary applies it, and it reaches every node within seconds;
  - the answer you get is the primary's;
  - the primary's audit log shows who made it and where, e.g. `alice via pi`, and the
    replica's audit log shows it too.
  - `If-Match` uses the primary's configuration version, so it works the same on every node.
  - If the primary can't be reached, the change is refused with 503 and nothing changes; DNS
    keeps answering.
  - Config *files* are different: edit the primary's file. The shared sections of a
    replica's own file are ignored once it has synced.
- **Replicas don't download lists.** The primary compiles them, and replicas fetch only the
  parts that changed.
- **A replica keeps serving what it last received** if the primary is down, including after a
  restart (it starts answering from `<data_dir>/cluster/applied.json` in milliseconds).
- **Every version is signed** by the cluster's key; a replica rejects anything else.
- **Users and tokens are the primary's, everywhere.** Users (passwords, roles, two-factor
  settings, recovery codes) and API and agent tokens are made and changed on the primary, and
  every node takes them within seconds, so you sign in to any node with the same account and a
  token works against any node. Only hashes travel, over the cluster's encrypted channel.
  - On a replica, changing a user, a password, two-factor settings, or a token is refused with
    a pointer to the primary.
  - Sessions stay per node: signing in to a second node is a second sign-in (with SSO, a silent
    redirect).
- **Acknowledged anomalies are the primary's, everywhere** too ([Acknowledging findings](running/monitoring.md#acknowledging-findings)):
  any node takes an acknowledgement and passes it to the primary, and every node gets the set
  with the next version.
  - Users that exist only on a replica (an admin made before it joined) keep working there. If
    the primary has a user of the same name, the primary's account (and password) takes over on
    every node.
  - A promoted replica becomes the place to manage users, with everything it had synced.
- **Records for one node only:** `node_only = true` on a `[[record]]` keeps it on the node whose
  file has it. The primary doesn't share it, and a replica keeps it next to the cluster's records.
  An example is a name that should only resolve on the Pi:
  ```toml
  [[record]]
  name = "pi.home.arpa"
  type = "A"
  value = "192.168.3.2"
  node_only = true
  ```
- **Upstreams and routes for one node only:** `node_only = true` works the same way on
  `[[upstream]]`, `[[upstream_group]]`, and `[[route]]`, for a server only some nodes can reach.
  The Helm chart marks its route to CoreDNS this way (`kubernetes.enabled`), so a Pi in the
  same cluster doesn't try to reach `cluster.local` it can't get to. A plugin upstream (`exec://`, `unix://`) meant for one node
  is `node_only = true` too: that is the supported way to run a program on one node without
  `accept_shared_plugins` (ADR-251). Nothing shared may point
  at a node-only entry: a shared group can't list a node-only upstream, and a shared route, a
  client group's `upstreams`, or `upstream_check.reference` can't name a node-only group. If a
  node's own node-only upstream or group has the same name as a shared one, the node's own is
  used.
- **Leftovers in a replica's file:** if its file still sets shared sections (upstreams, lists,
  records, groups…), the primary's replace them. The node logs a warning naming them (once, and
  again after each change of role), and the Cluster page's **node_settings** check fails until
  they're removed.

**When the primary is gone: promote another node (manual failover).**
- **Who can be promoted:** a node joined with `--eligible` using a token made with
  `wayline cluster token create --eligible` (a plain token brings a plain member). The primary
  shares the cluster's signing key with eligible nodes once they connect, so one of them can
  take over. A node that joined with the Helm chart's bootstrap secret (a resolver pod) is
  always an ephemeral member: it can't be eligible or a witness, whatever its settings say.
  Give eligible nodes `--advertise` URLs, so a returning old primary can be reached and told
  to step down.
- **How:** use **Promote this node…** on the Cluster page (admin, live; it asks for your
  password again, and your authenticator code if you use two-factor sign-in), or stop the node,
  run `wayline cluster promote`, and start it. Through the API, a signed-in session sends
  `password` (and `totp`); an API token with admin scope doesn't need them. It's refused while the primary is up, except
  over an emergency primary: a node that can publish (a Git-managed node, under the `gitops`
  authority) may take over from it while it runs.
- **Moving the role back (failback):** promotion stays refused until the stopped primary has been
  silent for about 15 seconds (three missed heartbeats). Stop the current primary, wait until the
  Cluster page shows it as down, then promote the node you want. The node you stopped steps down
  by itself when it's back, as below. Under automatic failover, use maintenance instead (see
  *Moving the primary back*).
- **What happens:**
  - the node takes a new *epoch* and continues from the last version it applied;
  - so the shared sections of its own config file (upstreams, lists, local names, groups…) aren't
    used, as on a replica: that version has the cluster's. This holds whenever a node that has been
    a replica is the primary again, also when it is elected later (ADR-051). Add, edit, or remove
    entries through the UI or the API, which apply on top of that version (ADR-243). The node logs
    it once per version, and again after each change of role: `this primary carries on from the
    cluster version it applied as a replica`, naming the sections of its file that aren't used;
  - every node follows it;
  - an old primary that comes back steps down by itself when it sees the newer epoch;
  - for changes made in the UI or the API, every change is checked against that inherited version
    plus what the UI stored, and refused with the reason when the result wouldn't apply (such as a
    new device using an address another device already holds). Inherited devices, local names,
    plain forwarded domains, and quick rules can be edited, renamed, or deleted through the UI and
    API via overrides and tombstones in `state.db` (and expired inherited quick rules are swept
    automatically); per-group and per-type `[[route]]` entries remain read-only through
    `/api/v1/forwards`. Entries defined in a standalone node's or first primary's own config files
    remain read-only (`409`), and GitOps-managed clusters remain read-only as before.
- **Changes the old primary made in the meantime aren't applied anywhere.** They're listed under
  **Conflicts** on that node's Cluster page, with the settings they touched, so you can make them
  again on the current primary.

**Removing a node.** A node that is gone for good stays in the member list as a down node on the
primary and, under automatic failover, on the other voters (any other replica forgets it within
about 18 seconds, as above, unless it was the primary: a primary that is rebuilt under a new node
ID stays listed as down on a replica until that replica restarts): it counts as a voter in
automatic failover and keeps `WaylineClusterPeerDown` firing there. This
happens when you rebuild a machine and join it again, because it comes back under a new node
ID. The Cluster page lists such a record as a down node (a record that hasn't connected since
the node you're looking at started appears after about a minute and a half). Remove it:
- **How:** **Remove** on the node's row of the Cluster page (admin), `wayline ctl remove-node
  <node-id>`, or `DELETE /api/v1/cluster/nodes/<node-id>`. Use the node ID the Cluster page
  shows, not the site name. Add `--dry-run` (`?dryRun=true`) to see what would happen first. It
  works from any node (a replica sends it to the primary) and under a Git config authority,
  since the member list isn't configuration.
- **A node that is up** is refused unless you add `--force` (`?force=true`; the page asks you to
  confirm). Its connection is closed, and every node refuses it from then on, even though its
  certificate is still valid for up to 90 days. Stop it and clear its cluster directory before
  it joins again with a new token.
- **The primary can't be removed.** Promote another node first.
- **Voters:** a removed node stops voting. Automatic failover needs three voters, so removing
  one of three turns it into manual until another eligible node or a witness joins; the answer
  says so.
- **The cluster key:** an eligible node holds a copy of it. Removing the node stops the cluster
  accepting it, but if the machine is lost or can't be trusted, also run `wayline cluster
  rotate-ca`. For a record whose machine is gone, there is nothing more to do.

**Upgrading a cluster.** Upgrade one node at a time, **replicas first, then the primary**.
DNS keeps answering throughout if your clients have two DNS servers (each node is one).
- Versions one cluster protocol apart work together (N and N−1, either way round), so a
  half-upgraded cluster is fine.
- The Cluster page's **versions** check lists the mix until the last node is upgraded.
- A replica older than its primary keeps working, unless the primary starts using settings
  the older version doesn't know. Then the replica keeps serving its last version, and its
  sync status says to upgrade it.
- `wayline ctl upgrade` does the native nodes in this order for you, and the Helm chart's
  `upgradeHook` runs it before the pods roll: see
  [Upgrading from the cluster](#upgrading-from-the-cluster).

**Certificates renew themselves.** Each node's cluster certificate lasts 90 days, and a node
renews it when fewer than 30 days remain (checked every 6 hours). It keeps its key and node
ID. Nodes holding the cluster key issue their own; others ask the primary over the cluster
link, which signs only for the node asking. A renewal that fails (for example, with the primary
down) is retried every 10 minutes, and shows in the Cluster page's events and in
`wayline_cluster_cert_expiry_timestamp_seconds`. The certificate check on the Cluster page and the
Helm chart's alert warn below 14 days.

**Rotating the cluster CA.** The cluster CA lasts 10 years. To replace it (a suspected leak of
a node holding the cluster key, or policy), run on the primary while it runs:
```sh
wayline cluster rotate-ca            # start
wayline cluster rotate-ca --status   # phase, and which members it waits for
```
The primary drives three steps, each only when every member is ready, so no link breaks and
DNS keeps answering:
1. Every node trusts the new CA next to the old one (sent in the signed configuration).
   Eligible nodes also get the new key.
2. The new CA signs. Every node renews its certificate from it within a minute, keeping its
   key and node ID.
3. Every certificate is from the new CA, so the old one is retired and its key is deleted.

A member that's away holds the rotation until it's back; the Cluster page shows the rotation
and whom it waits for. Ephemeral members (resolver pods) don't hold it up. A node that's away
for the whole rotation can't connect afterwards and must join again with a token. Join tokens
made before a rotation pin the old CA, so make new ones afterwards.

Trust moves forward only. Each step comes with a new configuration version, and a node takes
the CAs of a version only if it isn't older than the one it last took them from (a new epoch,
after a failover, counts as newer whatever its number). It keeps that version in
`cluster/ca.version`; a file it can't read counts as none. So a step of an older version sent
again, by a node that was the primary or by any member, can't bring a retired CA back. One rare
case is left. A primary can crash, or fail to save `cluster/published.json`, right after it
publishes a step, and then publish the same version number again with other content. Someone who
kept both can then switch the nodes between the two until the next version.

If the primary's version goes backwards (its data directory put back from an older copy, or
`cluster/published.json` lost or unreadable, for example after its disk filled up and it
restarted), the other nodes take neither trust nor configuration from it until its version
passes theirs, and a rotation waits; DNS keeps answering. Promote another node: a new epoch
beats any version. If no other node can be promoted, stop each of the other nodes, delete its
`cluster/ca.version` and start it again. That is safe (with no mark, the next version is taken),
but configuration still waits until the primary's version passes what each node applied.

Rotation helps when the cluster key may have leaked but hasn't been used. Whoever holds the
current key can sign configuration and rotate trust to a CA of their own, exactly as the
primary does. If that may already have happened (configuration or a rotation you didn't make),
re-create the cluster: `wayline cluster init` on one node, and join the others with new tokens.

**Automatic failover (with a witness or three eligible nodes).** Two nodes can't tell "the
other node is down" from "the link between us is down", so automatic failover needs a third
vote: another eligible node, or a **witness**, a tiny vote-only process that can run on a NAS,
router, or small VM.
```sh
# On the witness host (a config with [node] data_dir and [cluster] listen is enough):
# The token from `wayline cluster token create --witness` on the primary.
wayline cluster join <token> --witness --advertise https://witness.lan:8443 -c witness.toml
wayline cluster witness -c witness.toml      # run it as a service
# On the primary, then restart it:
wayline cluster set-failover auto
```
- **How it decides:** every eligible node and witness is a voter. The primary renews a 15 s
  *lease* with a majority every 5 s, and publishes only while the lease holds. If it disappears,
  the eligible nodes wait for the lease to run out, and one is elected by a majority vote in a
  new epoch, typically within 15–25 s. When two nodes are free to stand at the same moment, the
  one whose node ID sorts first goes first and the other gives way. With three voters that
  means they don't split the vote, short of a lost or badly delayed message, a restart, or a
  disagreement over the epoch; with more voters (two witnesses, say) a split is rarer than it
  used to be but still possible. A split costs one more lease.
- **Never two primaries writing, while the voters' lists agree:** a voter votes once per epoch
  and won't vote for anyone else while the lease it granted runs. A primary that loses its
  majority (for example, cut off by a network split) stops taking changes before anyone else
  can be elected. Proven by a simulator that runs 10,000 random partition, crash, and
  clock-drift schedules on every CI run, with fixed sets of voters; see "Setting it up in
  order", below, for adding voters.
- **A vote survives a power cut.** A voter writes a new vote to disk, and syncs the directory the
  file is in, before it answers it, so a power cut doesn't make it forget the vote it gave. That
  holds on storage that honours sync: not `tmpfs`, an `emptyDir`, or a card that acknowledges
  flushes it hasn't made. A voter that can't store a vote answers none: the log says
  `can't store this node's ballot`, with the step and the directory, at most once a minute.
  While that lasts it answers no new vote, and after a restart no renewal either: with two such
  voters of three the primary loses its lease and stops taking changes, while DNS keeps
  answering.
- **A voter whose vote record can't be read doesn't vote.** If `ballot.json` in the cluster
  directory can't be read (a permission, an I/O error, a directory in its place) or isn't a vote
  record (damaged, cut off, empty), the voter can't tell what it voted before, so it answers no
  vote request (a pre-vote either), and doesn't stand itself after a restart. The log says
  `can't read this node's vote record`, with the file and the error, at most once a minute. It
  votes again by itself once the file reads. Fix the storage; or, only when no election is under
  way, remove the damaged file so the voter starts without a vote on record. DNS, and following
  the primary, are not affected.
- **A node that wins but can't store its role steps down.** The role is written to
  `cluster.json` in the cluster directory. If that write fails (a read-only or failing disk),
  the node isn't the primary: it stops renewing its lease and doesn't stand for election
  again for 30 seconds, then 60, 120 and so on up to 8 minutes while it keeps failing, so
  another eligible node is elected once the lease it was granted has run out (at most 15
  seconds) and the first node doesn't win the cluster back every few seconds. The log says
  `cluster: elected but can't store the new role (<error>): stepping down, and not standing
  again for <n> s`, once for each failure. It votes as before, and DNS is not affected. A node
  that stores its role is the primary and starts the waits over.
- **Clock changes don't matter.** Leases are timed on a clock that never jumps, so a Pi (no
  battery-backed clock) setting its time from NTP after boot, or a machine resuming from sleep,
  can't cut a lease short. A voter that restarts keeps any lease it granted for a full 15 s.
- **DNS never waits for any of this.** Every node keeps answering from its last configuration;
  only configuration changes pause (503) until a primary with a lease exists.
- **Seeing it:** the Cluster page's **Failover** line (voters reachable, the lease, the latest
  vote) and the `failover` check. Metrics: `wayline_cluster_primary`, `wayline_cluster_epoch`,
  `wayline_cluster_failover_auto`, `wayline_cluster_lease_held`.
- **A witness only votes.** What covers the whole cluster (the dashboard and the other views,
  pausing blocking, the cache's table and flushes, drills, simulations, a cluster support
  package) leaves it out, and never lists it as a node that didn't answer, up or down. The
  Cluster page and the node-down alert still show it. The Cluster page shows it as *votes
  only*, never counted as behind or not serving DNS, and the `sync_lag` alert leaves it out; a
  witness that's down still fails the `peers_up` check and raises the node-down alert.
- **Manual promotion is refused while automatic failover runs**; `wayline cluster
  set-failover manual` on the primary switches back. With fewer than three voters, `auto` acts
  as `manual`, and the Cluster page says so.
- **Setting it up in order.** A node takes its list of members from the first configuration
  version it applies, and a voter answers vote requests only from the nodes on its list. A node
  that has joined and applied no version yet has no list, so it grants votes to the node it
  joined through, and to no other node, until a version arrives. That is what lets `auto` be
  set, or the primary be restarted into it, before the others have started: the others can join
  and start before the first version is published. **Add voters one at a time**, and wait
  until the Cluster page shows the new node synced before adding the next: a voter that has just
  joined counts toward the primary's majority before the older members' lists have it. A node
  that joined with an older build needs one version first. **Join voters through the
  primary**: a replica that answers a join lists the new voter in its own list while the
  primary doesn't list it as a voter, so the two disagree on who votes.
- **If the primary never holds a lease.** When the primary shows no lease and changes answer
  503 although the voters are connected, run `wayline cluster set-failover manual` on the
  primary, wait until the voters have applied a version, then set `auto` again. A node that
  refuses a vote request says so in its log, and so does the node that was refused: look for
  `refused a vote request` (each is logged at most once a minute).
- **Under a Git config authority,** an elected node that isn't Git-managed becomes an emergency
  primary: it keeps the cluster coordinated on the last version. While a Git-managed node is
  up, the other nodes leave the election to it (they still vote), so the emergency primary
  exists only while no Git-managed node can be primary. When one is back, it takes the role
  back through the election: it asks the emergency primary to hand over (see *Where
  configuration comes from*, below).

**Configuration from a Git repository.** The cluster can take its shared settings
(upstreams, lists, groups, devices, records…) from one file in a Git repository. The primary
fetches it, checks it, and hands it to every node, so all nodes serve the same commit:
```toml
# On every node that may become primary:
[cluster.git]
repo = "https://github.com/me/homelab"
ref = "main"                              # branch, tag, or commit
path = "wayline/shared.toml"             # the shared settings, in Wayline's format
# credentials_file = "/etc/wayline/git-token"   # private repositories: a token, or user:password
# poll_secs = 60
# webhook_secret_file = "/etc/wayline/git-hook" # then add a push webhook to /api/v1/hooks/git
# require_signed = true                          # only SSH-signed commits by...
# allowed_signers_file = "/etc/wayline/allowed_signers"   # ...these keys (git's format)
# allow_rewind = false                           # refuse force-pushes and rewinds
```
- **Safe by default:** a commit is used only if its file loads and validates (merged with
  each node's own settings), and it descends from the commit in use. Anything else is
  refused: the cluster stays on the last good commit, and the Cluster page, the event log,
  and the `WaylineGitCommitRefused` alert say why.
- **Signed commits:** with `require_signed`, only commits SSH-signed by a key in
  `allowed_signers_file` are accepted (`git config gpg.format ssh`; Ed25519 keys).
- **Webhook:** point the repository's push webhook at `https://<node>/api/v1/hooks/git` with
  the secret from `webhook_secret_file`. Changes then apply within seconds, not at the next
  poll.
- **Outages don't matter to DNS:** with the repository unreachable, every node keeps serving
  the last commit (`wayline_cluster_git_failing` and an alert after 15 minutes).
- **What you see:** the Cluster page shows the repository, the commit in use (author,
  message, signer), and each node's commit. `wayline_cluster_config_commit{commit=…}` on
  every node should be the same.
- **Changes go through Git:** with a Git source the cluster is GitOps-managed, so the UI and
  API don't change shared settings (409 `gitops_managed`).
- **Failover:** any eligible node with the same `[cluster.git]` can take over and keep
  following the repository. A node configured with a different repository, ref, or path
  refuses to fetch, since the cluster is pinned to its source.
- No `git` program is needed: Wayline speaks Git's protocol over HTTPS and fetches only
  that one file.
- **Plain `http://` is for this machine only:** `repo` must be `https://`, except that
  `http://127.0.0.1`, `http://localhost` and `http://[::1]` (each with an optional `:port`, then
  `/` or the end of the URL, and no user information such as `user@`) are accepted for testing.
  A URL such as `http://localhost.example/` or `http://localhost@git.example/` names another
  host, so it needs `https://` and `wayline config check` says so.
- **What one fetch may cost:** a pack is read within a budget: each object up to `max_bytes`
  (at least 1 MiB for the history check and 4 MiB for the commit's own fetch), all of them
  together up to 16 times that, and at most 16,384 objects. A repository that goes past it fails
  the poll with a message that names the budget (on the Cluster page and in the event log, like
  any failed poll), and the cluster stays on the last good commit. Raise `max_bytes` for a
  repository whose files are larger; it can be set up to 64 MiB. With the default of 1 MiB the
  history check's pack may inflate to 16 MiB: a server without partial clone that sends more than
  that for the commits since the one in use (a deep history with large trees) fails the check
  until `max_bytes` is raised or the gap is shorter.
- **The file is a regular file:** `path` must name a file that Git stores with a mode of `100644`
  or `100755` (the two modes Git writes today). A symbolic link, a submodule, or any other entry
  in its place, as the last part of the path or on the way to it, is refused, and the cluster
  stays on the last good commit.
- **Plugin upstreams in the file** (`exec://`, `unix://`, or with `args`) run on the node that fetches it, as they do from its config files. The other nodes run them only when their own file defines the same upstream or their configuration has `[cluster] accept_shared_plugins = true`; otherwise they leave them out and apply the rest (see [Plugin upstreams](#plugin-upstreams)).

**Where configuration comes from (config authority).**
- **Choosing it:** `wayline cluster init --config-authority gitops` (or `wayline cluster
  set-authority gitops` on the primary, then restart) says the cluster's configuration comes from
  Git.
- **What it changes:**
  - only nodes whose own configuration is Git-managed (`[cluster] config_source = "gitops"`,
    set for the Kubernetes node by its Helm values) may then publish it;
  - configuration changes through the API or UI are refused on every node (409
    `gitops_managed`);
  - another node can only be promoted as an *emergency* primary, which keeps the cluster
    coordinated on the last version and publishes nothing new until a Git-managed node is back.
    When one is back, it takes over by itself after a minute (an eligible, Git-managed node
    that sees the emergency primary up), and the emergency primary steps down. With
    `failover = manual` you can also promote it right away from its Cluster page or with
    `wayline cluster promote`.

  The default is `api`: the primary's own file and UI.

- **Taking over with automatic failover.** With `failover = auto` a role can't be set by hand
  (the votes decide, and a promoted node would hold no lease, so it couldn't publish). The
  Git-managed node takes over through the election instead: after seeing the emergency primary
  up for a minute, it asks that node to hand over. The emergency primary stops renewing its
  lease, keeps answering DNS, and the Git-managed node is elected within the usual 15 to 25
  seconds (configuration changes wait for that, DNS doesn't). Nodes that aren't Git-managed
  don't stand in that election. If the Git-managed node can't win (for example it hasn't
  received the cluster key yet), the emergency primary keeps the role after a minute and is
  asked again later; the Cluster page's event list shows `takeover` and `handover` events.
  Only an eligible, Git-managed node that is up can ask.
- **Which failover mode?** With the `gitops` authority only a Git-managed node can publish, so
  `manual` failover is enough for many clusters: replicas keep serving the last version while
  that node is away, and you promote an emergency primary only if you need the cluster
  coordinated for a long outage (certificate renewal waits for a primary). `auto` does that
  without anyone present, and the Git-managed node takes the role back by itself.

Run these as the user wayline runs as (`sudo -u wayline` for native installs,
`docker compose exec wayline` for Compose), then restart wayline.

```sh
# On the first node: create the cluster. List every URL other nodes might use to reach it.
wayline cluster init --name home --advertise https://192.168.3.2:8443 --site home-pi

# Still on the first node: a join token (reusable until it expires; treat it like a password).
wayline cluster token create --ttl 1h              # brings a plain member (follows, can't be promoted)
wayline cluster token create --ttl 1h --eligible   # may bring a node that can be promoted
wayline cluster token list              # the tokens still valid: their IDs and expiry
wayline cluster token revoke 3f9c2a1b7d0e   # stop one early (nodes that joined stay members)

# On the joining node: join, then restart it.
wayline cluster join tt_join_... --site k8s

# On any node: this node's identity.
wayline cluster status
```

- **The cluster port** is `[cluster] listen` (default `0.0.0.0:8443`). It opens only once the node
  is in a cluster, and never on an ephemeral member (a Helm resolver pod), which only connects
  out. Only the first node's port must be reachable: joining nodes connect out to it, so they
  can sit behind NAT. If you also serve DoH on 8443, change one of them
  (`wayline config check` warns about the clash).
- **Connections on the cluster port:** a new connection has 5 s to send its TLS `ClientHello`
  and 10 s to finish its handshake. Then a connection whose client certificate is a member's (a
  cluster certificate naming a node that wasn't removed) keeps the port's HTTP/2 limits: up to 200
  requests at once, 1 MiB request windows, 16 KiB of request headers. Any other connection, a node
  joining or asking for the CA (it has no certificate yet) or a removed node, gets limits sized
  for a join: 2 requests at once, a 64 KiB request window (128 KiB for the connection), 4 KiB of
  request headers. It has 5 s from the end of its TLS handshake to send its first request, and 10
  s in all, a request body still coming in included: it is then sent GOAWAY and closed, and a
  request whose answer is still being made gets 2 s more. It may make 2 requests: after the
  second it is sent GOAWAY, and at a further request it is closed at once, without that request
  being handled or answered. A join takes one request and well under a second. These are
  constants, not keys.
- **Places on the cluster port:** it holds at most 256 connections whose TLS handshake isn't done
  (32 from one address: an IPv4 address, or an IPv6 /64) and 64 connections without a member
  certificate after theirs (16 from one address). A new connection that finds no room isn't
  turned away: an older one is closed at once to make room. When the new connection's address
  already holds its share, it is that address's oldest; otherwise it is the oldest connection of
  the address that holds the most places (of addresses that hold as many, the oldest of their
  connections). The rule is the same in both pools, whatever a
  connection has sent so far (its `ClientHello`, or a request). A closed connection counts until
  its socket is closed (only when the connections that could make room are all closing already is
  the new one closed instead). A member's connection holds a place only during its
  TLS handshake, so members behind one address (NAT, or a load balancer that hides client
  addresses) share that address's places only for that moment, and established member
  connections are never closed to make room.
- **Trust:** the token carries the fingerprint of the cluster's CA, so a joining node can't be
  tricked into joining another server; the token's secret proves the node may join. Each node
  gets a certificate valid for 90 days.
- **Joins:** the first node accepts at most 30 joins a minute; a node past that is told to try
  again in a minute (`429`). A join's secret is checked before the join counts toward them: a
  join whose secret is neither a join token still valid nor the Helm chart's bootstrap secret is
  refused (`403`) and doesn't count toward the 30. A join with a valid secret takes one of the
  30 places when one is free, also when it's then refused (for example a token that can't bring
  what the node asks to be).
- **State** lives in `<data_dir>/cluster/` (keys are readable only by their owner). Removing
  that directory takes a node out of the cluster.
- **The Cluster page** (and `GET /api/v1/cluster`) answers "is the cluster healthy and
  serving?" on any node. It shows:
  - every node's role and site, whether it's up, its link and round-trip time;
  - each node's configuration version and how far and for how long it's behind;
  - whether each node is serving DNS (ready, queries per second, SERVFAIL share, upstream p90),
    its version, uptime, and certificate expiry;
  - six checks (peers up, primary present, in sync, no sync errors, serving, certificate) with
    what to do when one fails;
  - a timeline of joins, connections, published and applied versions, and failures.

  The cluster's summary stays at the top; the rest is in tabs: **Nodes** (the topology and the
  node table, with Maintenance…), **Health** (checks, conflicts, machines), **Rollouts**
  (staged rollouts and versions), and **Events**. A tab with something wrong says so (failing
  checks and conflicts, a version baking or a pin, failures in the last hour), and a pin shows
  on every tab. The tab is in the address (`#/cluster?tab=health`), so it can be linked. The
  page refreshes every 5 seconds.
- **Metrics:**
  - `wayline_cluster_peers{state}`;
  - per peer: `wayline_cluster_peer_up`, `wayline_cluster_peer_rtt_seconds` and
    `wayline_cluster_peer_config_lag`. The primary lists every node; a replica lists the
    primary, the other voters under automatic failover, and any other node only while a link
    to it is open or it was heard from in the last 15 seconds;
  - this node: `wayline_cluster_config_seq`, `wayline_cluster_behind_seconds`,
    `wayline_cluster_sync_error` and `wayline_cluster_cert_expiry_timestamp_seconds`;
  - the cluster reads this node refused since it started: `wayline_federated_refused_total{reason}`,
    a counter. `waits`: too many reads were already waiting for a slow node; `spent`: the
    32,768 calls all reads may have were in use; `ceiling`: the read asked for too much at once
    (over 4,096 calls, or over 256 windows of time a node); `bytes`: it was sent, but an answer
    was dropped because it would have passed the 20 MiB a read may hold or the 40 MiB all may.
    The nodes it was for are in that read's `missingNodes`. A rate above zero for long means the
    pages show partial results: see "One view of the whole cluster" under [Clusters](#clusters);
  - the requests this node answered busy since it started: `wayline_cluster_rpc_busy_total{lane}`,
    a counter (`reads`: everything but the next two; `control`: votes, lease renewals,
    handovers, certificate renewals; `leave`: a resolver pod leaving), on every node;
  - the joins this node refused since it started: `wayline_cluster_join_refused_total{reason}`,
    a counter, on the node that holds the cluster CA (a join sent to another node is refused
    with "join through the primary" and isn't counted). `secret`: the secret is no join token
    still valid and isn't the bootstrap secret (these don't count toward the 30 joins accepted a
    minute); `limit`: 30 joins were accepted in the last minute; `request`: the rest (too large,
    unreadable, asking for more than its join token allows, or a certificate request that can't
    be signed). The log says the same, at most once a minute for each reason, with how many
    since its last line;
  - the cluster port's connections: `wayline_cluster_port_connections{kind}`, a gauge of those
    open now (`handshake`: its TLS handshake isn't done; `unauthenticated`: without a member
    certificate; `member`), and `wayline_cluster_port_ended_total{reason}`, a counter of those
    the port ended. `handshake`: its TLS handshake didn't finish in time; `unauthenticated_lifetime`:
    a connection without a member certificate reached its time limit (5 s to its first request,
    10 s in all); `request_budget`: such a connection made its 2 requests; `unauthenticated_limit`:
    such a connection, or one whose TLS handshake wasn't done, was closed for lack of room (see
    "Places on the cluster port"). The log says the same, at most once a minute for each reason,
    with how many since its last line.

  The Helm chart's PrometheusRule alerts on a peer down for over a minute, configuration behind
  for over 30 s, failing syncs, and a certificate within 14 days of expiry.

### Compare nodes
**Cluster → Compare** puts every node side by side over the same window (1 hour to 30 days), for when "something seems odd with that node":
- One row per measure: queries per second, the SERVFAIL share, the slow share (answers over the latency objective's threshold), the share answered from the cache, the share of upstream exchanges that failed, p50 and p99. Each cell has the window's number and a sparkline; the sparklines of a row share one scale.
- **A node that deviates is outlined**, with one line saying how and since when. With three or more nodes, a node is odd when it sits at least 3 robust standard deviations (from the median and MAD of the *other* nodes, with a floor) away from them and its own 95 % interval leaves their median out. **Since** is when its excess over the others began.
- **With two nodes, a difference is "differs", never odd** (a dashed outline, and the tab doesn't count it): the two 95 % intervals don't overlap by a clear margin, and the worse one is marked, with the same numbers and **since**. Every measure compared here follows who asks, and two nodes rarely see the same clients, so a difference between two nodes says more about their clients than about either node. "Two" counts the nodes with answers for that measure in the window: a third node that answered nothing doesn't make it a comparison of three. With three or more nodes, findings are as above, also when clients pick their own resolver: that remains a limit of the comparison.
- **A grey note** says when a node only looks worse: the same number of failures as the others on a much smaller base, such as a Pi with a tenth of the traffic.
- **Nodes only look alike when clients are split evenly between them**, which a resolver can't control: a different mix of clients (a test page, one busy app) changes a node's shares while nothing is wrong with it.
- **Each finding links to the query log** for that node and window (from when it started, else the window's start), with the answers behind it: SERVFAIL answers, answers slower than the latency objective's threshold, answers forwarded to an upstream (for the from-cache share), and, for p50 or p99, answers slower than the lower of the two values (the node's, and the other node's or, with three or more nodes, the others' median). The log filters whole milliseconds, so a p50 or p99 under 1 ms links to the answers of 1 ms and slower, and its link says so. The link for upstream failures is approximate: the share counts exchanges with upstreams, and the log counts answers (`servfail` and `stale` ones). The log shows the node as **Only node …** and the end as **Until …**, each with a × to remove it; for a node in ship mode it includes what the node already delivered to another node. A link whose node the cluster doesn't have now (a pod that was replaced, a node that was removed) shows every node, and says so. For SERVFAIL and slow answers, **Who is behind it?** reads that node's clients and names from the error budget's attribution (Analyze → Budget) for the window, when you ask; it says when the node's lists cover only part of the window.
- **Table** shows the same numbers with their 95 % intervals, such as `0.04 % (0.02–0.06 %)`: a wide interval means few answers. **Open in dashboard** opens the dashboard for that node alone. On a phone, pick one measure at a time.
- The tab says **1 odd** from any tab of the Cluster page, in plain colours. It's a lens, not an alarm: it doesn't change the health icon or alert. Nodes that don't answer are listed and the rest compared; one node alone has nothing to compare.
- `GET /api/v1/cluster/compare?from=-24h` and the MCP tool `compare_nodes` return the numbers and the findings. Grafana's **Nodes** row has the SERVFAIL and slow shares by node and a table that highlights a node with little traffic.

## Upgrading from the cluster
A cluster whose nodes run outside Kubernetes (installed with `install.sh`) can upgrade them for
you, one at a time, in the order a cluster needs: **replicas first, the primary last**, each back
on the new version, ready, and in sync before the next one starts. With the Helm chart's
`upgradeHook`, bumping the chart (or merging the Renovate pull request in a GitOps repository)
upgrades the native nodes first and the pods after them. It is off by default on both sides;
treat it as experimental until you have watched it upgrade (and roll back) a node of yours.

**How it works.** The node's service runs as the `wayline` user in a sandbox and can't replace
its own binary, so it doesn't: asked for a version, it writes
`/var/lib/wayline/update/request.json` (in the config's `[node] data_dir`) and nothing else. A
second, root unit installed next to it, `wayline-update.path`, sees the file and starts
`wayline-update.service`, which runs `wayline self-update --request …`. Of the data directory
it may write only that `update/` folder:
1. it reads the request (a small regular file written by `wayline`, opened without following a
   link or waiting on it) and removes it;
2. it refuses anything but a release or edge build **newer** than the one installed and on the
   node's **channel** (below), a request more than an hour old, and a version whose new build
   was installed on this node and didn't come up in the last 24 hours (a run that failed in the
   downloads doesn't count);
3. it checks that the binary sits where only root can write (owned by root, and neither it nor
   any folder above it writable by a group or others), and that the health check's address in
   its unit is one of this host's;
4. it downloads the version, checks the release signature and the checksum (the release's
   signed `releases.json` must be of the version's channel, name that version and list the same
   checksum), test-runs it, and swaps it in, keeping the old binary as `wayline.old`. All the
   downloads together get eight minutes; past that nothing is installed;
5. it restarts the node (`systemctl restart`, waited for a minute; if that command is slow or
   fails, the restart goes on in systemd and the health check decides) and waits up to **two
   minutes** for it to answer ready twice in a row (`/readyz?startup=1`) at the address
   `install.sh` wrote into its unit (below). If it doesn't, it puts `wayline.old` back and
   restarts once more: `rolled_back`;
6. it records the outcome in `/var/lib/wayline-update/result.json`: `installing`, `updated` (with
   how its health was checked), `up_to_date`, `rolled_back` (with why), `unavailable` (an edge
   build no longer served), `failed`, or `refused`, with the error. `journalctl -u
   wayline-update` has its lines. Who asked (`by`) is the node's word for it: the update service
   can't check it, and says so.

So what anyone who can write that file can do is have the node restarted on a newer signed build
of its channel. The whole run (at most about 15 minutes) fits in the unit's 16-minute limit with room to spare,
so systemd never stops it between the install and the check.

**The channel.** `install.sh` writes the node's update channel into its unit and the update
service's: `edge` when you install with `--edge`, otherwise the channel of the version it
installed (it prints which). A node on the **stable** channel takes only releases; a node on the
**edge** channel takes edge builds and newer releases, and stays on edge after a release (the next
edge build is still taken). The cluster never moves a node to the edge channel or backwards: to go
back, run `sudo wayline self-update --to <version> --restart` on the node; to move a node to
edge builds, run `sudo wayline self-update --channel edge --restart`, then
`sudo sh install.sh --edge --cluster-updates`. Without `--edge`, `install.sh` installs the newest
**release** and sets the stable channel, so on an edge node always give it `--edge`.

**The health check's address.** `install.sh` writes it into the update service's unit
(`WAYLINE_UPDATE_HEALTH_URL`) from the config's `[api]`: the `listen` address and port, with a
wildcard (`0.0.0.0`, `[::]`) asked at loopback. The request never names one. Two things make every
update roll back, so `install.sh --cluster-updates` checks the address answers before it turns
the feature on: an `[access] allowed_networks` that leaves out this host's own address (loopback
for a wildcard listen), and an API that isn't up. With the API off (`[api] enabled = false`) there
is nothing to check, so updates from the cluster aren't available: `install.sh --cluster-updates`
refuses, and the update service installs nothing (`refused: no health check configured`). A node that takes longer than two minutes to come up (very large lists on an SD card) is
rolled back; upgrade such a node by hand.

**`rolled_back` is an incident.** It means the new build didn't answer ready in time, so the
previous one was put back. That can be the build, but it can also be the node's side: the node's
own process answers the check, and any local user can occupy the port first. `ctl upgrade` stops
at it; look at the node (`journalctl -u wayline -u wayline-update`) before you ask again. The
node refuses the same version for 24 hours from that run (`update_failed_recently`; `GET` shows
it as `held`, with until when), and says which run, when, and what failed; `sudo wayline
self-update --to <version> --restart` by hand isn't held back. A run that failed before anything
was installed (a network error, the eight-minute download limit, a signature or checksum, an edge
build moved on) holds nothing back: the next request tries again.

**Turning it on.** The update service is installed and **off**. On each native node:
```sh
sudo sh install.sh --cluster-updates          # on an edge node: sudo sh install.sh --edge --cluster-updates
```
It writes the units for the node's data directory, channel and API address, and turns them on
once the node answers at that address (it prints the address it tried). It refuses, and on an
existing install changes nothing, when the binary's folder isn't root's alone (a `WAYLINE_PREFIX`
others can write; older Debian and Raspberry Pi OS images have `/usr/local` as `root:staff 2775`:
check `stat -c '%U:%G %a' /usr/local /usr/local/bin`, and fix it with `sudo chmod g-w /usr/local
/usr/local/bin`), the data directory is under `/home` or `/root` or in a folder that isn't
root's, or the API is off. On a node that runs an edge build it also refuses unless you say which
channel: `--edge` to stay on edge builds, or `--stable` to move to releases (without either, a
re-run would install the newest release, an older version). A node installed before this feature needs one upgrade by hand first, on its own channel
(`sudo wayline self-update --restart`, with `--channel edge` on an edge node), then
`install.sh` as above. (`sudo systemctl enable --now wayline-update.path` also turns it on, but
skips the check.)

**Upgrading.** From anywhere with an admin's token (or an agent token with `analytics:read` and
`cluster:upgrade`):
```sh
wayline ctl --url https://dns.example.com upgrade --to 0.8.0 --dry-run   # the order, nothing asked
wayline ctl --url https://dns.example.com upgrade --to 0.8.0
```
- It reads the Cluster page's view and leaves alone Kubernetes pods (the chart's), witnesses
  (they only vote: upgrade them by hand), containers (pull the new image), and nodes already on the
  version or newer.
- Before it asks any node it reads each one's update state. A node that is up but can't take the
  request (its update service off, a request waiting or an update running, on the stable channel
  while you ask for an edge build, or refusing the version for a day after a rollback) stops it
  there, with nothing asked and every such node named, with why and how to fix it. A node that is
  down stops it too; `--skip-down` leaves out nodes that are down, and only those.
- Then it asks each node in turn and waits (`--timeout`, 15 minutes each by default: at least the update service's longest run) until the
  node's update service has recorded `updated` for that request **and** the node is back on the
  version, ready and in sync. A node that fails, is rolled back, or refuses stops it: the nodes
  after it keep their version, and the error is the node's own. One node: `--node dns-02`.
- Each request says why, for the audit log (`X-Wayline-Reason`; `--reason`, default
  `wayline ctl upgrade --to <version>`): an agent token must.
- The same call for one node is `POST /api/v1/nodes/{id}/update {"to": "0.8.0"}` (admin;
  `?dryRun=true` checks without asking), and `GET` on the same path shows the node's version,
  channel, whether its update service is on, a request it hasn't picked up yet, and the latest
  outcome. One request at a time per node: another gets `update_in_progress` until the first is
  done. The problems a node answers with: `update_unsupported` (a container, a pod, or a local
  build), `update_not_enabled`, `update_invalid`, `update_downgrade`, `update_channel`,
  `update_in_progress`, `update_failed_recently`.
- **No maintenance window.** The node restarts without one, so a `node_down` alert can fire for
  the few seconds it takes; put the node in maintenance first if that matters to you.

**Edge builds.** An edge build can be installed only while it is the newest on the edge channel:
edge binaries are replaced on every build. If a newer one was published since, the node records
`unavailable` ("the edge channel now serves …"): ask for that one, or wait for the release.
`--skip-unavailable` leaves such a node on its version, with a loud line, and goes on (the order is
then lost for that node in that run).

**With the Helm chart.** When the controller runs in Kubernetes and the other nodes don't, turn
on the chart's hook: a Job that runs before the pods roll (`helm.sh/hook: pre-upgrade`, a
PreSync hook in Argo CD), from the **new** image, with `wayline ctl upgrade --to-self`:
```yaml
image:
  tag: sha-1a2b3c4             # pin the build (the default tag, edge, can run an older cached image)
upgradeHook:
  enabled: true
  tokenSecret:
    name: wayline-upgrade   # key `token`: an agent token with analytics:read and cluster:upgrade
  whenUnavailable: fail      # or skip (see below)
```
- It upgrades every native node to the image's version and waits for each; only then does Helm
  (or Argo CD) roll the pods. A node that fails fails the hook, and the pods keep their version.
  The Job stays after a run (until the next one replaces it), so its log can be read: `kubectl
  logs job/<release>-wayline-upgrade`.
- **The image.** `--to-self` upgrades the nodes to the version of the image the hook runs. Pin
  `image.tag` to a build (`sha-…`, or a version): with the chart's default tag (`edge`) and
  `IfNotPresent`, a node can run an older cached `:edge` image.
- **The token.** Make it in Settings → API tokens (for an AI agent) as an admin, with the scopes
  `analytics:read` and `cluster:upgrade`. `cluster:upgrade` reaches only the update route;
  `analytics:read` reads every analytics route too. The hook reads the cluster on every sync, so a
  token that expires, is revoked, or stops working (`[agents] enabled = false`) fails **every**
  sync from then on, a values-only `helm upgrade` too: make it without an expiry for this narrow
  scope, or set yourself a reminder to rotate it (a new token in the Secret, then revoke the old
  one). A missing Secret fails the hook at once ("set WAYLINE_TOKEN"). An OAuth sign-in for MCP
  never gets `cluster:upgrade`.
- **https.** The hook asks the release's API Service over plain HTTP inside the cluster; when the
  API serves TLS (`[api] tls`), set `upgradeHook.url` to its `https://` address, and with a
  self-signed certificate put the certificate in a Secret and name it in `upgradeHook.caSecret`
  (`name`, and `key`, default `ca.crt`): without it the hook can't trust the API and fails.
- **Timeouts.** Helm waits for a hook only `--timeout` (5 minutes by default), while the hook allows
  15 minutes per node and 45 in all (`activeDeadlineSeconds: 2700`: two native nodes, the pre-flight and the pod's start; raise it for more): run `helm upgrade --timeout 45m` (or more), and give Argo CD's sync at least as long.
- A NetworkPolicy that limits the API (`networkPolicy.apiFrom`) gets a rule that lets the hook in
  (only while the hook is on).
- **The hook's pod is never an endpoint of a Service.** Its `app.kubernetes.io/name` is
  `<name>-upgrade-hook` (`wayline-upgrade-hook` by default), not the chart's own name; with the
  release (`app.kubernetes.io/instance`), `app.kubernetes.io/component: upgrade-hook` and
  `app.kubernetes.io/managed-by`, that matches no Service of the chart. Charts 0.8.0 to 0.9.0, and
  edge charts built before this fix, gave it the chart's own name: in `mode: scaled` it was then a
  ready endpoint of the DNS Service while it ran, without any of that Service's ports, and with
  `externalTrafficPolicy: Local` a load balancer can announce the DNS address from the hook pod's
  node, which drops DNS and the cluster port (`alsoServe.cluster`) at that address until the hook
  ends (GitHub issue #128). With one of those charts, running `wayline ctl upgrade --to <version>`
  before the sync only shortens that window: the hook then finds nothing to do and ends in seconds.
  To avoid it, keep the hook on the controller's node with a `nodeSelector` that matches that one
  node (for example `kubernetes.io/hostname`): it pins the controller to that node too.
- **A native primary whose replicas are the chart's pods:** the hook upgrades native nodes first,
  so it would upgrade that primary before its pod replicas. In that shape, run `wayline ctl
  upgrade` by hand instead of the hook.

**With Argo CD (GitOps).** Argo CD runs the hook as a PreSync hook on every sync:
- **Pinned to a release:** the first sync after the bump upgrades each native node behind it,
  then rolls the pods. Every later sync finds the nodes on it and asks nothing (no request, no
  download). A node on the edge channel stays on it and takes the next edge pin.
- **Pinned to an edge build:** the same while it is the newest edge build. Once main has
  published a newer one, a native node still behind the pin can't fetch it: with
  `whenUnavailable: fail` (the default) the sync stays blocked until you pin the newest edge
  build or a release; with `skip` that node stays on its version (the hook says so loudly) and the
  pods roll. Nodes already on the pin or newer are never asked, so a pin that has gone stale
  blocks only while a node is behind it. Pin a release, or set `skip`, if you don't want a sync
  to wait on that. A node on the stable channel stops the sync at an edge pin (said in full).
- **The first install:** there is no cluster yet to make the token in. Keep the hook off until
  the token exists, or create the Secret with a placeholder value: PreSync runs before anything of
  the app exists, so nothing answers (the API Service's name doesn't resolve, or nothing listens)
  and the hook succeeds and says so. Only that is skipped: a timeout, a TLS failure, packets a
  policy drops, or a refused token fail the hook. The real Secret must exist before the first
  sync that needs it (a PreSync hook runs before the app's own resources): create it outside the
  app, or with an ExternalSecret or SealedSecret that is applied before it (an earlier sync wave
  of another app, or a PreSync resource with a lower `argocd.argoproj.io/hook-weight`).
- **The controller up but not ready:** on some CNIs (Cilium) a Service with no ready endpoints
  drops the connection instead of refusing it, so the hook fails (it doesn't skip) and the sync
  waits until the controller answers. That is intended. With the hook on and the controller
  dead, turn the hook off in the chart to roll the fix.
- **A node down:** the hook fails before asking any node (the pods keep their version) unless
  `skipDown: true`. For the first 90 seconds after the node that answers starts, a native node
  that hasn't connected since isn't listed at all, so a hook run then can pass without it.
- **A node rolled back:** every sync stops at it for 24 hours from that run (the node refuses that
  version, and says until when) unless the pin moves on. A run that failed in the downloads (a
  GitHub or DNS outage) holds nothing: the next sync tries again. Look at the node; upgrade it by hand when it is fixed.

**A known limit.** If `systemctl` itself fails without restarting anything (its binary missing,
or a refusal on the system bus), the old process is still running and passes the health check,
so the run is recorded `updated` while the old build runs; the new binary is installed, so the
next request for that version answers `up_to_date`. `journalctl -u wayline-update` shows the
restart command's error, and `wayline --version` against `GET …/update`'s version tells. Run
`sudo systemctl restart wayline` on the node to start the new build. (Comparing the node's
process before and after the restart is the planned follow-up.)

**What it doesn't do.** It doesn't upgrade containers or Compose installs (pull the new image),
it doesn't choose a version for you (that's your chart bump, or `--to`), it never downgrades or
moves a node to edge builds, and it doesn't put the node in maintenance.

## Taking a node down for maintenance
Swapping a Pi's SD card, moving a box, or upgrading a node by hand: put the node in maintenance
first. For a bounded time (an hour by default, a day at most) it:

- **reports not ready:** `/readyz` answers 503 with `{"ready":false,"reason":"maintenance"}`, so
  load balancers and Kubernetes stop sending it new queries;
- **keeps answering** every query that still arrives (a router's secondary DNS entry, a device
  with the address typed in): no listener closes;
- **is left out** of alerts (`node_down`, `sync_lag`, `probe_failing`, `cert_expiring`,
  `disk_full`, and its share of `servfail_rate`), the health level, and the Cluster page's
  checks; an alert about it that was firing resolves with "(maintenance)";
- **isn't elected** primary (it still votes);
- **stays in maintenance across a restart:** the window is in `<data_dir>/maintenance.json`,
  so a node rebooted inside it comes back not ready until the window ends or someone ends it.

Everything else carries on: the cache, lists, replication, the query log, probes (they keep
measuring), the API and UI. The Cluster page, `cluster_status`, and the health panel show the node,
its window, and its real figures the whole time.

```sh
wayline ctl maintenance start --for 30m --reason "SD card swap"           # this node
wayline ctl maintenance start --for 2h --reason "kernel upgrade" --node pi   # another node
wayline ctl maintenance status
wayline ctl maintenance end --node pi
```

Or on the Cluster page: a node's **Maintenance…** (how long, why) and **End maintenance**.
Over the API it's `POST /api/v1/nodes/{id}/maintenance` with `{"forSecs": 1800, "reason": "…"}`
and `DELETE` to end it (`id` is `local`, or a node's ID, site, or pod name). Maintenance is the
node's own state, not configuration: any node passes the request to the node it's for (a node
that's down answers 503 `node_unreachable`), it works in a GitOps-managed cluster, and it's
audit-logged as `node.maintenance.start` and `.end` on that node. AI agents use
`start_maintenance` and `end_maintenance` (`ops:maintenance`, at most 2 hours). Starting again
replaces the window. `[node] maintenance_default_secs` sets the default length.

**The primary.** Under automatic failover with another eligible node online, maintenance on the
primary hands the role over first: the primary stops renewing its lease, another node is elected
within the lease window (configuration changes pause for about 30 s, as in any failover), and the
old primary follows for the rest of the window and after it: it applies every version the new
primary publishes, changes made after the handover included. The form shows this as a checked box
("hand the primary role to another node first"; `handover: false` over the API keeps the role).
In manual failover, or with no other eligible node online, the primary stays primary and keeps
publishing; the answer says so. Promote another node first if you're taking it offline.

**Moving the primary back.** The role doesn't return to a node by itself when it is back, and
**Promote this node…** doesn't move it: under automatic failover a manual promotion is refused.
To move the primary back, put the current primary in maintenance (with the handover): another
eligible node that is online and not in maintenance is elected, and with two eligible nodes that
is the one you want. End the maintenance once it is elected. Under manual failover, stop the
current primary and promote the node you want instead (see *Moving the role back* under manual
failover).

**Kubernetes.** One readiness probe serves every Service that selects a pod. A resolver pod in
maintenance leaves the DNS Service, which is the point. The controller pod in maintenance also
leaves the API Service: use another node's UI or `kubectl port-forward`. A StatefulSet rollout
waits for readiness, so a pod in maintenance holds a rollout until its window ends. The chart's
startup probe asks `/readyz?startup=1`, which leaves maintenance out, so a pod restarted inside
its window isn't killed for it. For routine controller work, `kubectl drain` and rollouts remain
the usual path; maintenance mode is for the Pi and individual pods.

**Docker Compose.** The healthcheck uses `/readyz`, so the container shows as unhealthy during
maintenance (Compose doesn't restart it for that).

**Alerts and metrics.** An alert rule with `when = "maintenance"` tells a destination when a node
enters maintenance and when it leaves (not in the defaults). `/metrics` has
`wayline_node_maintenance` (0/1), `wayline_node_maintenance_until_seconds`, and
`wayline_node_maintenance_total`, plus `wayline_cluster_peer_maintenance_until_seconds{node,site}`
for peers. The Helm chart's node alerts leave out a node whose last reported window is still open
(also when it stopped reporting), and the Grafana dashboard has a **Maintenance** timeline.

A node that's really failing during its window stays quiet until the window ends: keep windows
short.

## Failover drills
Your router hands devices two DNS servers, say the Pi and a second machine. On a healthy network
a device only ever uses its first one: most systems switch to the second only when the first stops
answering. So nothing shows whether the second one works for every device, until the day the Pi's
SD card dies. A **drill** finds out on purpose, for a short time.

For 15 seconds to 5 minutes (60 by default), one node stops answering the devices you choose
(some devices, a group, or everyone) while the other nodes keep serving:

- **UDP queries get no answer** and TCP and DoT connections are closed without one: to a device,
  the node looks dead. DoH and DoQ queries get no answer (their connections stay open, since
  other queries share them). Each such query is logged with the status **drilled**.
- **Never left unanswered:** the node itself (`127.0.0.1`, `::1`: its probes and local programs),
  its infrastructure (the default gateways, `WAYLINE_NODE_IPS`, `[clients] infrastructure`), the
  cluster's nodes, and [excluded](running/monitoring.md#keeping-names-and-devices-out-of-the-log) devices.
- **It's a maintenance window too:** the node reports not ready, its alerts pause, and a primary
  hands its role over first (as for [maintenance](#taking-a-node-down-for-maintenance)). Unlike
  maintenance, **a restart cancels a drill**: the node comes back answering everyone.

Every node keeps a record of who asked it while the drill runs, including nodes the drilled one has
no direct connection to (a resolver pod only talks to the controller, and a node outside
Kubernetes to no resolver pod): the primary passes the notice and the request for the records on
to them. A minute after the drill ends, the
drilled node gathers them into a **report**:

| Verdict | Meaning |
|---|---|
| **followed** | another node answered it after its first unanswered query, before the drill ended or within 5 seconds after: its second server works. With the time it took (`timeToFailoverMs`). |
| **stuck** | 3 or more unanswered queries and no such answer: it has no working second server, or its second server is the same node. |
| **quiet** | nothing unanswered, or too little to tell (it may have been idle, or asked only the other node). An answer elsewhere after the drill is over proves nothing: the drilled node answers again by then. |
| **elsewhere** | not targeted, but it asked another node during the drill: for information. |

**Coverage** is followed / (followed + stuck). Fifteen minutes after the drill, the report also
says whether each device that followed **came back** to the drilled node or **stayed** on the other
one (Windows stays for about 15 minutes; that's normal).

Start small: one device of your own for 30 seconds, then a group, then everyone. Devices without
a working second server lose DNS for the drill's length.

**REFUSED instead of silence.** With `"mode": "refused"` (the form's "REFUSED at once"), the
node answers its targets REFUSED (extended error 14, "failover drill") instead of nothing. It's
faster: no device waits out a timeout. It's also less realistic: some devices try their next
server on REFUSED, others just fail the lookup, so a device that is `stuck` here may still fail
over from a dead server. Use the default for the real question.

**Every month, at night.** A `[drill]` section schedules drills:

```toml
[drill]
schedule = "monthly"      # "off" (the default)
nodes = ["home-pi"]       # the nodes that drill themselves: sites, pod names, or node IDs
for_secs = 30             # 15 to 300
hour = 3                  # local hour it starts in
tz = "Europe/Berlin"      # default: the system's zone
# group = "iot"           # or clients = ["192.168.1.20"]; neither: everyone
# mode = "refused"        # default "drop"
```

Each named node drills itself once a month, during that hour, on a day in the first week picked
from its name and the month (so the day moves, and two nodes rarely share it). It tries once a
minute through the hour; if a precondition fails all hour, it skips the month. It never drills
within 7 days of another drill on the same node. To get the report, add an alert rule with
`when = "drill_report"` (it covers drills started by hand too), for example to an email
destination.

```sh
# on the Cluster page: a node's Drill… (how long, whom, why), Preview, then Start drill
curl -X POST https://pi:8443/api/v1/nodes/pi/drill?dryRun=true -d '{"forSecs":30,"targets":{"clients":["192.168.1.20"]},"reason":"does the second server work?"}'
```

A drill is refused (409 `drill_refused`, with the reason) when no other node is ready and
answering (a drill would be an outage), the node is in maintenance, a drill ran in the cluster in
the last 10 minutes, a rollout is baking or the cluster is pinned, or health is severe. Unknown
targets, or targets no device seen on the node in the last hour matches, are 422 `drill_targets`.
`?dryRun=true` runs every check and lists the devices without dropping anything. `DELETE
/api/v1/nodes/{id}/drill` ends it early (the report still comes); the **Drills** tab on the Cluster
page lists every node's reports (`GET /api/v1/drills`, `GET /api/v1/drills/{id}`). Drills are
audited as `drill.start` and `drill.end`, leave `drill.started` and `drill.ended` markers on the
charts, and need an operator; AI agents plan one with `plan_failover_drill` (the `ops:drill`
scope, which no token has by default) and read reports with `drill_report`. At privacy level 2 and
above, reports have counts only.

**Kubernetes.** A drill on a resolver pod behind one balancer address tests the balancer, not the
devices: they never see a server change. The pod reports not ready, the Service stops sending it
queries, and the report's `balancerSwitchMs` says how long that took: about 4 seconds with the
chart's readiness probe (every 2 seconds, 2 failures). For two real servers (the Pi and the
cluster's address), drill the Pi.

**Metrics.** `wayline_drill_active`, `wayline_drill_dropped_total`,
`wayline_drill_last_coverage_percent`, `wayline_drill_last_stuck`,
`wayline_drill_last_failover_ms{quantile}`, and `wayline_drills_total{result}`. A drill never
changes the health level. An alert rule with `when = "maintenance"` hears about drills too (the
reason starts with "failover drill").

**Which servers devices use.** In the Advanced view, the Clients page has a **Servers** column:
each device's queries per node over the last week, and its share on the node it uses most ("mostly
pi", "both"; `GET /api/v1/clients/affinity?window=7d`). A device that has only used one server
may still have a second one configured; most systems use their first server until it stops
answering. Run a drill to find out.

## Rolling a change out in stages
A bad change (a typo in an upstream, a list that blocks the bank) normally reaches every node
within seconds. With **canary nodes** set, a change reaches them (and the primary) first, and
every other node only after a **bake** of 5 minutes, and only if nothing went wrong meanwhile.
If something did, the cluster is **pinned** to the version before the change (next section)
and you're told why, while the other nodes never saw the bad version.

**Off until you set it.** `[cluster.rollout] canaries` is empty by default: changes reach
every node at once, as before. Name canaries in **Settings → Cluster → Staged rollouts** (a
picker with the cluster's nodes, each site, and "resolver pods"), in the config file, or in
the Helm chart's `cluster.rollout`:

```toml
[cluster.rollout]
canaries = ["ephemeral"]   # node IDs, "site:<name>", or "ephemeral" (the Kubernetes resolver pods)
bake_secs = 300            # at least 5
servfail_pct = 5           # fail when the canaries' SERVFAIL share is over max(before + 2 points, this)
require_traffic = false    # true: keep baking until the canaries answered 50 queries, then judge
max_bake_secs = 3600       # the longest bake (with require_traffic, or waiting for a canary to apply)
fail_on_disconnect = true  # a canary gone for a minute after applying fails the change
history = 20               # versions the primary keeps for pinning back to
```

`[cluster.rollout]` is shared, so every node knows the canaries. A change to these settings
is published at once and never staged itself, so a bad canary list can always be fixed.

**The primary runs a change at once.** It's where the change was made, and it serves the
version it publishes, so it's judged with the canaries. During the bake the Cluster page says
"version 125 runs on k8s-resolver-0, k8s-resolver-1 and the primary; the others stay on 124".

**The guard.** Every 5 seconds the primary looks at what each canary reports in its heartbeats.
These fail a version at once:
- a canary that can't apply it;
- a canary not ready for 15 seconds after applying it;
- a canary whose listener checks fail after applying it;
- a canary gone for a minute after applying it (with `fail_on_disconnect`).

The SERVFAIL share of the canaries and the primary during the bake is compared with their share
in the same length of time before it, as soon as there are 50 answers: the version fails when
it's over `servfail_pct` and over the earlier share by more than 2 points, so a bad change is
usually pinned back seconds after it went out, before the bake ends. A version passes at the end
of the bake. With fewer than 50 answers by then there's nothing to compare: it passes (only the
checks above apply), unless `require_traffic` keeps it baking until there are 50, or until
`max_bake_secs`, when it fails.
Latency isn't judged: a Pi and a Kubernetes pod differ too much for "slower than before" to mean
anything.

A pass gives the version to every node, as a new version number with the same content. A fail
pins the cluster to the version before it, fires the `rollout_failed` alert, and records the
reason and the readings with the version.

**Promote or abort by hand.** On the Cluster page while a version bakes: **Promote now**
(everyone gets it without waiting) or **Abort** (pin to the version before it; the primary and
the canaries ran the change, so they go back too). Both need an admin.

**Good to know:**
- **A newer change during a bake** replaces the version baking: the canaries get the newer one,
  and the bake starts over.
- **Users, tokens, and the member list** wait for the bake to end before they're published (a
  version for everyone would carry the canary's configuration).
- **No canary online:** a change waits up to a minute after the primary starts (a canary may
  still be reconnecting), then goes to every node at once ("rollout skipped: no canary online"
  in the log and on the Cluster page). Canaries set but none online for 10 minutes is the
  health condition `rollout_stuck`: changes are reaching every node without a bake.
- **A restart of the primary during a bake** starts the rollout over.
- **Older nodes** (from before this release) are never canaries, even when their site is named:
  they get each change after the bake.
- **Kubernetes** (`mode: scaled`): with `canaries: [ephemeral]` the resolver pods take each change
  at once with the controller, under the guard's watch, and nodes outside Kubernetes (a Pi that
  joined) wait out the bake. A pod rescheduled during a bake counts as a canary gone; unpin to
  try again.

```sh
wayline ctl rollout status     # the version baking, the canaries and what each runs, the time left, the guard
wayline ctl rollout promote
wayline ctl rollout abort
```

Over the API: `GET /api/v1/cluster/rollout`, `POST /api/v1/cluster/rollout/promote` and
`/abort` (admin; audited as `rollout.promote` and `rollout.abort`); the settings are
`PUT`/`DELETE /api/v1/cluster/rollout-settings/default`. AI agents read `rollout_status`.

**Metrics** (the primary reports them): `wayline_cluster_rollout_stage` (1 while a version
bakes), `wayline_cluster_rollout_info{version,started}`, and
`wayline_cluster_rollouts_total{outcome}` (`started`, `promoted`, `failed`, `aborted`,
`skipped`, `pinned`, `unpinned`). The Helm chart's PrometheusRule has `WaylineRolloutFailed`.

## Pinning the cluster to a version
A pin makes every node serve an older version again: its shared configuration and its filter
snapshot. The guard pins by itself when a rollout fails; an admin can pin any kept version.

- **A pin is a new version.** Pinning to version 124 publishes, say, version 131 with 124's
  content (version numbers never go backwards), and the primary serves it too.
- **While pinned, changes wait.** Configuration changes (the UI, the API, agents' plans) answer
  409 `cluster_pinned`, with a `diff` of what the pin holds back (JSON Patch, and in the hint one
  sentence per section). A dry run still works. A Git source keeps checking the repository but
  publishes nothing; list updates still download, but no new filter snapshot goes out.
- **It's loud.** A banner on the Cluster page (pinned to what, since when, by whom, why, and what
  it holds back), the health condition `cluster_pinned`, and the alert `cluster_pinned` (a rule
  with `when = "cluster_pinned"`; the Helm chart's `WaylineClusterPinned` fires after an hour).
- **It survives failover.** A replica promoted to primary keeps the pin, and keeps serving the
  pinned version until someone unpins it there.
- **Unpin** publishes the current configuration again, through a staged rollout when canaries are
  set. A pin doesn't rewrite your files, the entries made in the UI, or Git: undo the bad change
  there (the diff says what it was), or right after unpinning, while the new version bakes on the
  canaries.

On the Cluster page: the **Versions** table lists the kept versions (when, what made each, its
outcome and the guard's readings), with **Pin…** on each (a reason, then a preview of what
changes on every node). The pin banner has **Unpin**.

```sh
wayline ctl versions                                           # newest first; * = what every node runs
wayline ctl pin 3.124 --reason "the new list blocks the bank" --dry-run
wayline ctl pin 3.124 --reason "the new list blocks the bank"
wayline ctl unpin
```

Over the API: `GET /api/v1/cluster/versions`, `POST /api/v1/cluster/versions/{epoch}.{seq}/pin`
with `{"reason": "…"}` (`?dryRun=true` shows the diff), and `DELETE /api/v1/cluster/pin` (admin;
audited as `cluster.pin` and `cluster.unpin`). Problems: `version_unknown` (404),
`version_blobs_missing` (409, its files are no longer kept), `no_rollout` (409, promote or abort
with nothing baking). AI agents use `plan_pin_version` and `plan_unpin` (`cluster:admin`), only
where an operator approves each plan (`[agents] require_approval = true`), as for promotion.

**What's kept.** The primary keeps the last `history` versions (20) in
`<data_dir>/cluster/versions.json`, and their files in its blob store: a configuration is a few
kilobytes, and filter files that didn't change between versions are stored once. A node promoted
to primary starts its own history (plus the version it was running), so versions only the old
primary kept can't be pinned there.

**Metrics:** `wayline_cluster_pinned` (0/1) and `wayline_cluster_pinned_to{version}`.

<!-- stubs:begin Monitoring -->
## Monitoring
Moved to [Monitoring and alerts](running/monitoring.md#monitoring).

### Service health page
Moved to [Monitoring and alerts](running/monitoring.md#service-health-page).

### Traffic map
Moved to [Monitoring and alerts](running/monitoring.md#traffic-map).

### Where does time go?
Moved to [Monitoring and alerts](running/monitoring.md#where-does-time-go).

### Heatmap
Moved to [Monitoring and alerts](running/monitoring.md#heatmap).

### Flow
Moved to [Monitoring and alerts](running/monitoring.md#flow).

### Wall display
Moved to [Monitoring and alerts](running/monitoring.md#wall-display).

### Change markers
Moved to [Monitoring and alerts](running/monitoring.md#change-markers).

### Host resources
Moved to [Monitoring and alerts](running/monitoring.md#host-resources).

### Service-level objectives
Moved to [Monitoring and alerts](running/monitoring.md#service-level-objectives).

#### Who spent it?
Moved to [Monitoring and alerts](running/monitoring.md#who-spent-it).

### Listener checks
Moved to [Monitoring and alerts](running/monitoring.md#listener-checks).

### Upstream truth checks
Moved to [Monitoring and alerts](running/monitoring.md#upstream-truth-checks).

### Query events
Moved to [Monitoring and alerts](running/monitoring.md#query-events).

### Query log
Moved to [Monitoring and alerts](running/monitoring.md#query-log).

### Keeping names and devices out of the log
Moved to [Monitoring and alerts](running/monitoring.md#keeping-names-and-devices-out-of-the-log).

### Internal names
Moved to [Monitoring and alerts](running/monitoring.md#internal-names).

### OpenTelemetry (OTLP)
Moved to [Monitoring and alerts](running/monitoring.md#opentelemetry-otlp).

### Exemplars and traces
Moved to [Monitoring and alerts](running/monitoring.md#exemplars-and-traces).

### dnstap
Moved to [Monitoring and alerts](running/monitoring.md#dnstap).

### Event sinks
Moved to [Monitoring and alerts](running/monitoring.md#event-sinks).
<!-- stubs:end Monitoring -->

<!-- stubs:begin Device anomalies -->
## Device anomalies
Moved to [Monitoring and alerts](running/monitoring.md#device-anomalies).

### A device's rhythm
Moved to [Monitoring and alerts](running/monitoring.md#a-devices-rhythm).

### A device's day
Moved to [Monitoring and alerts](running/monitoring.md#a-devices-day).

### Acknowledging findings
Moved to [Monitoring and alerts](running/monitoring.md#acknowledging-findings).

### Muting a kind of finding for a device
Moved to [Monitoring and alerts](running/monitoring.md#muting-a-kind-of-finding-for-a-device).
<!-- stubs:end Device anomalies -->

<!-- stubs:begin Alerts -->
## Alerts
Moved to [Monitoring and alerts](running/monitoring.md#alerts).

### Telegram
Moved to [Monitoring and alerts](running/monitoring.md#telegram).

### Email
Moved to [Monitoring and alerts](running/monitoring.md#email).
<!-- stubs:end Alerts -->

<!-- stubs:begin Web UI -->
## Web UI
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#web-ui).

### Language
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#language).

### Domain icons
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#domain-icons).

### Language packs (for translators)
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#language-packs-for-translators).

### Health
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#health).

### Service health overview
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#service-health-overview).

### Changing the configuration in the UI
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#changing-the-configuration-in-the-ui).
<!-- stubs:end Web UI -->

<!-- stubs:begin API -->
## API
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#api).

### From the shell: `wayline ctl`
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#from-the-shell-wayline-ctl).
<!-- stubs:end API -->

<!-- stubs:begin AI agents and automation -->
## AI agents and automation
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#ai-agents-and-automation).

### MCP (Model Context Protocol)
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#mcp-model-context-protocol).

### Analytics in one query (vqlog)
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#analytics-in-one-query-vqlog).

### Plans and approval
Moved to [Web UI, API and agents](running/web-ui-api-and-agents.md#plans-and-approval).
<!-- stubs:end AI agents and automation -->

<!-- stubs:begin Users and sign-in -->
## Users and sign-in
Moved to [Users, roles and sign-in](running/users-and-sign-in.md#users-and-sign-in).

### Audit log
Moved to [Users, roles and sign-in](running/users-and-sign-in.md#audit-log).
<!-- stubs:end Users and sign-in -->

## Reload without restarting
Edit the config file, then send `SIGHUP` (`kill -HUP <pid>`; with Docker see [Reload in Docker](#reload-in-docker)). A `SIGHUP` sent while the node is still starting is kept, and the reload runs once it is up:
- The whole config is validated first. If anything is wrong, the errors are logged and the **previous configuration keeps serving**.
- Applied immediately, with no dropped queries: upstreams, groups, routes, local records and hosts files, `[access]` (the web UI, API and metrics listeners follow it too: DNS follows at once, and these listeners follow when the reload finishes, which can be up to the listener drain time later when the same reload also moves a `[[listen]]` entry. A list that leaves out your own network refuses you there as well: edit the file and send `SIGHUP` again (a signal, so it still works) or restart. The same listeners answer the health probes, Prometheus scrapes and the update health check, so keep those addresses in the list), `[ratelimit]`, `[special]`, and `[[listen]]` (new listeners are bound before removed ones are closed, so a listener other than plain UDP (tcp, dot, doh, doq, doh3) that moves between the wildcard address and one address on the same port needs a restart, and so does a change of protocol on one port, such as `tcp` to `dot`; see "Port 53 already in use").
- **A listener that can't bind** (a port another program holds, an address this machine doesn't have, a certificate file that isn't there yet) stops nothing else: every other `[[listen]]` entry is bound, and removed ones are closed. One error line names each listener that failed and why, then an info line, `DNS listeners after the reload`, lists every listener that serves.
  - **A protocol with a listener that could not be bound in a reload keeps all of its listeners that the reload would have closed:** a failed move (of UDP, TCP, DoT, DoH, DoQ, or DoH3) keeps the old address answering, also when that protocol has other addresses, such as one per address family. A warning and the error name each one kept (`... is kept: ... (fix the cause and reload)`). The cost: when two listeners of one protocol move in one reload and only one move fails, the other's old address is kept too (its port stays held) until a reload where everything binds. A listener that holds the port a failed one needs is kept the same way; a restart applies that change when the port was in use, and for any other failure the error says to fix the cause first.
  - **New certificate files are read first.** For a listener whose settings changed on the same address (dot, doh, doq, doh3), if its new certificate or key can't be read, the old listener keeps serving with its previous settings, untouched.
  - **Otherwise the old listener is closed just before the new settings bind**, since two sockets can't share the address. While its open connections finish (up to the idle timeout, 10 s by default, or about 30 s for a client that stalls in a PROXY header, a TLS handshake, or a write), new connections to that address wait and are then reset; only between the close and the bind (well under a millisecond) are they refused. A drain longer than a second is logged. If the new settings can't bind, the previous ones are bound again at once (for doq and doh3, once the old endpoint lets its UDP port go: usually within a second, but a client still connected during the close can hold the port longer) and the address serves as before; if even that fails, the error says that nothing serves it.
  - Fix the cause and reload again.
- Applied at the next restart (a warning names them): `[cache]`, `[telemetry]`, `[node]`. The cache is kept across reloads, so warm answers aren't lost.
- Upstream health starts fresh after a reload that changes `[[upstream]]`, `[[upstream_group]]`, `[[route]]`, or `[[listen]]`, and is re-learned within a few queries. Any other reload, a change of groups (their own `upstreams` or `priority`) included, keeps the running upstreams, with their health and open connections, and routes over them as the new configuration says.

### Reload in Docker
Signal the process from the host (Linux):
```sh
sudo kill -HUP "$(docker inspect -f '{{with .State.Pid}}{{.}}{{end}}' wayline)"
# with Compose, in the folder of compose.yaml:
sudo kill -HUP "$(docker inspect -f '{{with .State.Pid}}{{.}}{{end}}' $(docker compose ps -q wayline))"
```
The template prints the process ID only when there is one. For a container that is stopped, not started yet, or restarting, it prints nothing, and `kill` fails without signaling anything: a container that is restarting has nothing to reload yet, and reads the file when it starts.

**Not `docker kill -s HUP` or `docker compose kill -s HUP`:** Docker marks a container signaled that way as manually stopped, whatever the signal. It keeps running, but with `restart: unless-stopped` Docker then doesn't start it after a reboot, a Docker restart, or a crash. To see whether that has happened (as root): `grep -o '"HasBeenManuallyStopped":[a-z]*' /var/lib/docker/containers/$(docker inspect -f '{{.Id}}' wayline)/config.v2.json`. `docker restart wayline` (or stopping and starting it) clears the mark. Where the host can't signal the process (Docker Desktop), use `docker restart wayline`: that is a restart, not a reload, so the node stops answering while it restarts.

## Stop
`SIGTERM` or `SIGINT` (Ctrl-C) shuts down gracefully, also when it arrives while the node is still starting (it is kept, and the shutdown below runs once the node is up). A stop during a cluster join ends the join and stops the node at once (exit 0): it isn't ready yet, so there is nothing to drain. Otherwise:
1. `/readyz` turns 503, so load balancers stop sending new queries.
2. TCP listeners stop accepting and finish the queries already received.
3. Upstream lookups still in flight get up to 3 seconds to complete and reply.
4. UDP workers stop.

For planned downtime longer than a restart, [put the node in maintenance](#taking-a-node-down-for-maintenance) first: balancers move away early, and no alert fires while it's off.

In Kubernetes, pair this with a short `preStop` sleep so endpoints are removed before the drain begins (the Helm chart will set this).

## Logging
Logs go to stderr. Set the level with `WAYLINE_LOG` (`error`, `warn`, `info` (default), `debug`, `trace`).

## Error responses
| Query | Response |
|---|---|
| Opcode other than QUERY | NOTIMP |
| Malformed (bad name, QDCOUNT ≠ 1, bad OPT, …) | FORMERR |
| EDNS version > 0 | BADVERS with an OPT record of version 0 (RFC 6891) |
| No upstream group applies (none configured) | REFUSED + EDE 14 "no upstreams configured" |
| Upstream answer carries an EDE (RFC 8914) | Forwarded with the upstream's numeric EDE info code only (no extra text, no other upstream EDNS options), for EDNS clients on both misses and cache hits |
| Shorter than a DNS header, or a response (QR=1) | Silently dropped |

When an upstream attaches an Extended DNS Error to its answer — whether a failure such as `SERVFAIL` with EDE 6 (`DNSSEC Bogus`) or a non-error answer such as `NXDOMAIN`/`NOERROR` with EDE 15 (`Blocked`) or EDE 17 (`Filtered`) — Wayline passes only the numeric info code on to clients that sent EDNS, without the upstream's extra text or any other upstream EDNS options. Cached answers (including 5-second cached `SERVFAIL`s) keep the code; clients without EDNS receive no OPT record or EDE; and Wayline's own EDE codes (such as EDE 3 on stale answers, EDE 6/7/8/10 on local DNSSEC failures, or EDE 15/17 on local blocks) always take precedence.

Responses larger than the client's UDP limit are truncated (TC=1) so the client retries over TCP. TCP follows RFC 7766: pipelined queries, answers in completion order, a 10-second idle timeout, at most 64 outstanding queries per connection, and at most 1024 connections.
