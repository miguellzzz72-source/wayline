# Wayline on Unraid

`wayline.xml` is a Docker template for Unraid's Docker page, contributed and tested on Unraid by
a user. If a release breaks it, open an issue.
`wayline.png` is its icon.

**Install** (Unraid 6.10 or later):

1. Get the template onto the server, from the Unraid terminal:
   ```sh
   curl -fsSL -o /boot/config/plugins/dockerMan/templates-user/my-Wayline.xml \
     https://raw.githubusercontent.com/miguellzzz72-source/wayline/main/deploy/unraid/wayline.xml
   ```
2. Optional, a starter config (encrypted upstreams, one balanced blocklist, a 7-day query log):
   ```sh
   mkdir -p /mnt/user/appdata/wayline/config
   curl -fsSL -o /mnt/user/appdata/wayline/config/wayline.toml \
     https://raw.githubusercontent.com/miguellzzz72-source/wayline/main/deploy/compose/wayline.toml
   ```
   The template mounts this folder at `/etc/wayline` inside the container, so Wayline reads
   it as `/etc/wayline/wayline.toml`, the path it looks for by default. (Unraid's template page
   shows the host folder in the field and the container path under it.) Without a
   `wayline.toml` the built-in defaults apply.
3. Give the folders to `nobody:users`, the user the container runs as (Unraid's usual owner of
   appdata):
   ```sh
   mkdir -p /mnt/user/appdata/wayline/config /mnt/user/appdata/wayline/data /mnt/user/appdata/wayline/secrets
   chown -R 99:100 /mnt/user/appdata/wayline
   ```
4. **Docker → Add Container**, pick **Wayline** under *Template*, set **Fixed IP address** to a
   free address on your LAN, and **Apply**.
5. Open the web UI (the container's icon → **WebUI**) and sign in with the setup token in
   `/mnt/user/appdata/wayline/data/setup-token` (the container log names it too), or with the
   bootstrap admin you set in the template. `docker exec Wayline wayline auth setup-token`
   prints that first-run token again, or says setup is already done.
6. Point your router's DHCP DNS server setting at the container's IP.

**What the template sets up**

| | |
|---|---|
| Network | `br0`: the container gets its own LAN address, so every device shows up as itself and port 53 doesn't clash with the Unraid host. Bridge works too (map port 53), but can hide client addresses; host networking needs port 53 free on the server (VMs' `dnsmasq` may hold it). |
| `/mnt/user/appdata/wayline/config` → `/etc/wayline` (read-only) | `wayline.toml`. Reload after editing by signalling the process from the Unraid terminal: `kill -HUP "$(docker inspect -f '{{with .State.Pid}}{{.}}{{end}}' Wayline)"`. Not `docker kill -s HUP`: Docker then marks the container as stopped by hand, and with `--restart unless-stopped` it isn't started again after a reboot or a crash (see [Reload in Docker](../../docs/running.md#reload-in-docker)). |
| `/mnt/user/appdata/wayline/data` → `/var/lib/wayline` | Lists, the query log, users, and router keys pasted in the UI (`secrets/`): the only path written to. Back it up with your appdata. |
| `/mnt/user/appdata/wayline/secrets` → `/run/secrets` (read-only, advanced) | Files for `*_file` settings, such as `password_file = "/run/secrets/smtp-password"`. |
| Ports | 53 UDP/TCP (DNS), 8053 (web UI and API), 9153 (Prometheus metrics). |
| Variables | `WAYLINE_LOG`; `WAYLINE_BOOTSTRAP_ADMIN_USER` with `..._PASSWORD` or `..._PASSWORD_HASH` for the first admin (read only while no user exists). |
| Extra parameters | `--user 99:100 --read-only --cap-drop ALL --security-opt no-new-privileges --restart unless-stopped`: runs as `nobody:users`, the owner of Unraid's appdata, with no capabilities, and starts again after a reboot or a crash. On `br0` or bridge, port 53 needs none. |

**Router integrations (UniFi, OPNsense)**

- **Added in the web UI** (admins: **Clients → Discovered → Routers → Add router**): paste the
  key and Wayline saves it under `secrets/` in the data folder, which on Unraid is
  `/mnt/user/appdata/wayline/data/secrets/`. That's the writable mount, so the keys survive
  updates and are in your appdata backups (keep those private). The UI takes the key itself,
  not a file name: a key kept in a file of your own goes in `wayline.toml` instead (below).
  Pasting a key needs an `https://` router address, and changing a router's address, type,
  site, or TLS settings asks for the key again.
- **Set in `wayline.toml`**: key files can live anywhere the container can read. Put them next
  to `wayline.toml`, or in the secrets folder to keep them apart from the config. Both are
  mounted read-only, and `wayline.toml` uses the container's paths, not Unraid's:

  | Put the file in | Refer to it in `wayline.toml` as |
  |---|---|
  | `/mnt/user/appdata/wayline/config/unifi-key` | `api_key_file = "/etc/wayline/unifi-key"` |
  | `/mnt/user/appdata/wayline/config/udm.pem` | `tls_ca = "/etc/wayline/udm.pem"` |
  | `/mnt/user/appdata/wayline/secrets/opn-key` | `api_key_file = "/run/secrets/opn-key"` |
  | `/mnt/user/appdata/wayline/secrets/opn-secret` | `api_secret_file = "/run/secrets/opn-secret"` |

  Keep them readable only by the container's user: `chown 99:100 FILE && chmod 600 FILE`.

The `[[router]]` settings are in "Names from your router (UniFi, OPNsense)" in
[docs/running.md](../../docs/running.md). On `br0` the container reaches the router like any
other device on the LAN.

**Notes**

- The image has no shell, so the Docker page's **Console** doesn't open. Use
  `docker exec Wayline wayline <command>` from the Unraid terminal.
- With `br0`, the Unraid server itself can't reach the container unless **Settings → Docker →
  Host access to custom networks** is enabled. Turn that on if Unraid should use Wayline too.
- Updates: the Docker page shows *update ready* when a new `latest` is out; `:edge` follows main,
  and `:X.Y.Z` pins a release (edit *Repository*).
- **"Permission denied" on `/var/lib/wayline`** in the log (the API, lists, and rollups then
  stay off): the data folder isn't owned by the container's user. Run
  `chown -R 99:100 /mnt/user/appdata/wayline` and restart the container.
- **Host networking** (`Network Type: Host`): a non-root user can't bind port 53 on the host.
  Keep `--user 99:100` and set `net.ipv4.ip_unprivileged_port_start=53` on the server (for
  example from the `go` file). Nothing else on the server may use port 53 (VMs' `dnsmasq` may).

Everything else (configuration, blocking, devices, clustering) is in
[docs/running.md](../../docs/running.md).

When changing `wayline.xml`, `wayline.png`, or this file, run `python3 deploy/unraid/check_template.py` (also run in CI) to verify ports, paths, variables, flags, and the icon against the defaults.
