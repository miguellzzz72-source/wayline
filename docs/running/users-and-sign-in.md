# Users, roles and sign-in

The first admin, roles, API tokens, two-factor and OpenID Connect sign-in, and the audit log.

Back to [running.md](../running.md).

## Users and sign-in
There is no default password. On first start the server creates a one-time **setup token** and saves it in `<data_dir>/setup-token` (readable by its owner only). The log says where it is, never the token itself, because logs often end up in shared collectors. Cluster members other than the primary have no setup token: their users come from the primary.
```sh
wayline auth setup-token          # prints it
curl -s -c jar -H 'content-type: application/json' \
  -d '{"setupToken":"<token>","username":"admin","password":"a long passphrase"}' \
  http://dns.lan:8053/api/v1/auth/setup
```
That creates the first admin and signs them in; the token file is then deleted. Passwords need at least 10 characters.

For a deployment that must come up configured (Kubernetes, Ansible), create the first admin from a secret instead. These are read only while no user exists:
```sh
WAYLINE_BOOTSTRAP_ADMIN_USER=admin
WAYLINE_BOOTSTRAP_ADMIN_PASSWORD_HASH='$argon2id$v=19$...'   # from: echo 'a long passphrase' | wayline auth hash-password
# or WAYLINE_BOOTSTRAP_ADMIN_PASSWORD=...
```

**Roles.** `viewer` sees dashboards and the query log; `operator` can also pause, flush the cache, and manage lists, clients, and groups; `admin` can do everything, including users. Admins manage users at `/api/v1/users`: reading the list works with an admin token, but adding, changing, and deleting a user need a signed-in session (the web UI, or `POST /api/v1/auth/login` and its cookie and CSRF token), like the other changes to an account; a token or HTTP Basic gets `403`. The last admin can't be removed or demoted. To stop a leaked token without disabling its owner, an admin opens **Settings → Users → Tokens** for that user and revokes it (`GET /api/v1/users/{id}/tokens`, `DELETE /api/v1/users/{id}/tokens/{tokenId}`, audited as `token.revoke`).

**Ways to sign in:**
- **Web UI / browser:** `POST /api/v1/auth/login` sets an `HttpOnly; SameSite=Strict` session cookie (`Secure` when the request came over HTTPS) and returns a CSRF token, which must be sent as `X-CSRF-Token` on every change. Sessions end after 7 days, or after a day unused.
- **API tokens** for scripts, dashboards, and agents: `POST /api/v1/tokens` with `{"name": "grafana", "scope": "read"}` returns `tt_<id>_<secret>` once; send it as `Authorization: Bearer ...`. Scope `read` acts as viewer, `write` as operator, `admin` as admin, never above the owner's role. Only a hash is stored. Tokens are created and revoked from a signed-in session (the web UI, or `POST /api/v1/auth/login` and its cookie and CSRF token), and so are password and two-factor changes and adding, changing, or deleting a user: a token, or HTTP Basic, can use the account but not change it. Downloading a backup (`GET /api/v1/backup`) needs a signed-in session too, because a backup holds the user database; for scripts and cron, run `wayline backup create` on the node.
- **HTTP Basic**, for scrapers and widgets that can't send a token: off per user until an admin sets `allowBasicApi`, and refused over plain HTTP unless `[auth] allow_insecure_basic = true`. Verified credentials are cached for a minute.

**Two-factor sign-in (TOTP):** `POST /api/v1/auth/totp/setup` returns a secret and an `otpauth://` URL for an authenticator app, and `POST /api/v1/auth/totp/enable` with a current code turns it on and returns ten single-use recovery codes. To require it for a role (enrol your own account first: someone who must use it and has none set up can't sign in to enrol):
```toml
[auth]
totp_required_roles = ["admin"]
session_ttl_hours = 168
session_idle_hours = 24
allow_insecure_basic = false
```

**Lockout:** after 5 failed sign-ins for a username or from an address, through the sign-in form or HTTP Basic alike, each further attempt waits 30 s, doubling up to 15 minutes (HTTP 429). A successful sign-in clears the count.

**Busy:** checking a password takes about 19 MiB of memory, so at most four checks run at once. Beyond that a sign-in (or an uncached HTTP Basic request) is answered 503 with `Retry-After: 1`, which doesn't count as a failed sign-in. A burst of sign-in attempts can't run the node out of memory, so DNS keeps answering.

**Prometheus:** the metrics listener (`:9153`) is unchanged: no sign-in, limited to `allowed_networks`. `/metrics` on the API port needs a viewer token or Basic.

Users, sessions, and tokens are kept in `<data_dir>/state.db` (SQLite). If it can't be opened, the API stays off and DNS keeps answering.

**Lost the admin password.** If another admin can still sign in, they set a new password for you in **Settings → Users**. If no admin can, there is no reset command: the setup token and `WAYLINE_BOOTSTRAP_ADMIN_*` only work while no user exists. Instead, write a new password hash into `state.db` while the server is stopped. In a cluster, do it on the primary; the other nodes take their users from it. You need the `sqlite3` tool on the host (the container image has none). This is a stop-gap: the file edit isn't recorded in the audit log, and a reset command is a possible later feature.
1. Make the hash, in bash or zsh (`read -s` isn't in plain `sh`). `wayline auth hash-password` reads one line from standard input, checks the same rules as the web UI (at least 10 characters), and prints an Argon2id hash. `read -s` keeps the password off the screen and out of the shell history. Check that the line printed starts with `$argon2id$` before you go on:
   ```sh
   read -rs P && H=$(printf '%s\n' "$P" | wayline auth hash-password) && unset P && echo "$H"
   # in Docker or Compose: ... | docker exec -i <container> wayline auth hash-password
   ```
2. Stop the server, and back up the data directory. DNS doesn't answer while it's stopped.
3. In the same shell as step 1 (`H` is a shell variable), check the account name, then write the hash. Pick an account whose `oidc_provider` is empty: accounts that sign in with a provider have no password here. The second command writes nothing unless `H` is set, and prints `1` when it changed one account; the third ends the account's sessions, as setting a password in Settings does:
   ```sh
   sqlite3 <data_dir>/state.db "SELECT id, username, role, disabled, totp_enabled, oidc_provider FROM users;"
   [ -n "$H" ] && sqlite3 <data_dir>/state.db "UPDATE users SET password_hash = '$H', password_changed = strftime('%s','now') WHERE username = 'admin'; SELECT changes();"
   sqlite3 <data_dir>/state.db "DELETE FROM sessions WHERE display_token IS NULL AND user_id = (SELECT id FROM users WHERE username = 'admin');"
   ```
   If you have also lost two-factor sign-in and its recovery codes, clear all of it, then enrol again after you sign in:
   ```sh
   sqlite3 <data_dir>/state.db "UPDATE users SET totp_enabled = 0, totp_secret = NULL, totp_last_step = 0 WHERE username = 'admin'; DELETE FROM recovery_codes WHERE user_id = (SELECT id FROM users WHERE username = 'admin');"
   ```
   If `[auth] totp_required_roles` lists `admin`, take `admin` out of the list for now and restart: with the role required and no code set up, the sign-in is refused and you can't reach Settings to enrol. Put it back after you have enrolled.
4. Start the server and sign in with the new password. A restart also clears the lockout count. With `disable_local_login = true` the password works only from `allowed_admin_networks` (see **Break-glass sign-in** below); if the admin signs in with a provider, use that instead.

Run the `sqlite3` commands as the user that owns the data directory (`wayline` for a native install; root, or the container's user, for the Compose bundle), so the file keeps its owner.

**Sign in with Keycloak, Authentik, or another OpenID Connect provider.** Each provider gets a "Sign in with ..." button. People are created in Wayline the first time they sign in, and their role comes from their groups at every sign-in:
```toml
[auth.oidc]
public_url = "https://dns.example.com"     # where people open the UI

[[auth.oidc.provider]]
id = "authentik"                           # used in URLs
name = "Authentik"                         # the button label
issuer = "https://auth.example.com/application/o/wayline/"
client_id = "wayline"
client_secret_file = "/run/secrets/oidc"   # or client_secret = "..."
groups_claim = "groups"                    # Keycloak realm roles: "realm_access.roles"

[[auth.oidc.provider.role]]
group = "dns-admins"
role = "admin"

[[auth.oidc.provider.role]]
group = "family"
role = "viewer"
```
At the provider, create a confidential client with the redirect URI `<public_url>/api/v1/auth/oidc/<id>/callback` (here `https://dns.example.com/api/v1/auth/oidc/authentik/callback`) and allow `<public_url>/` after sign-out. Make sure the ID token carries the groups: Authentik's `profile` scope includes `groups`; in Keycloak add a "Group Membership" mapper (full group path off) to the client.

- Someone in several mapped groups gets the highest role; someone in none can't sign in unless you set `default_role`. `require_verified_email = true` refuses addresses the provider hasn't verified.
- The username comes from `preferred_username` (or `username_claim`). Wayline never attaches a provider account to an existing local user: if the name is taken, the new account is called `name@provider`.
- Signing out also signs out at the provider (Keycloak asks "Do you want to log out?"; Authentik shows its own "logged out" page).
- Provider accounts have no Wayline password; they can still create API tokens.
- `disable_local_login = true` turns off password sign-in and HTTP Basic, except for admins from `allowed_admin_networks`: a break-glass way in when the provider is down. It is not a switch that hides the form: **the list is private networks and loopback by default**, so on a home or office network, or from a Docker or Kubernetes network, the sign-in form is still shown and the local admin can still sign in. (The API only answers clients in `[access] allowed_networks`, the same list by default, so with the defaults the flag changes who may sign in with a password, not from where.) Start-up says so: a warning when the list includes whole networks (a range of more than one address, as the default list does), information when it names only this machine and single hosts. The sign-in page and Settings say so too (next paragraph). What to check before you rely on it is under **Break-glass sign-in** below.
- **Starting the sign-in without a click (`auto_start`).** With one provider and `disable_local_login = true`, a visitor outside `allowed_admin_networks` is shown only the provider's button. `auto_start = true` under `[auth.oidc]` makes the sign-in page send that visitor to the provider by itself, once, and bring them back to the page they asked for (the part of the address after `#` is kept). It is off by default, and with it off the page is as it was. It takes effect only when there is exactly one `[[auth.oidc.provider]]`, `disable_local_login = true`, and the visitor is not offered the password form, that is, they are outside `allowed_admin_networks`. A visitor who is offered the form still gets the form and the button, so **it never takes the break-glass way in away**. `wayline config check` warns when the first two do not hold, and start-up says who is reached: information for a list of single machines, a warning when the list covers whole networks (everyone on them still gets the button: narrow the list).
  - **It never loops.** The page starts once, then this tab starts nothing by itself for 10 minutes, whatever the server says about who is signed in. After a sign-out (the Sign out button, or `POST /api/v1/auth/logout` sent from the API explorer) it waits for a click, in every tab of that browser, until the next sign-in. It waits for a click too after a refusal (the reason is shown, with the button), after a return with no session or after Back from the provider (the page says that this tab started a sign-in by itself recently, and nothing more: if it keeps happening, check that the browser accepts cookies from this address), and when the browser cannot keep its two small marks (blocked storage). While the browser is on its way the page says "Taking you to *provider* to sign in…" with nothing to click, and shows the button if it is still there after five seconds.
  - **`#/?autostart=off`** (or `?autostart=off` after any route, such as `#/queries?autostart=off`) shows the buttons without starting. It is read from the address each time, stored nowhere and not carried through the provider. **It is not a way to sign in with a password:** the server decides from the client's address whether the form is offered, as before. If the provider is down for visitors outside the list, the way in is the break-glass one below: set `auto_start = false` (or `disable_local_login = false`, or widen `allowed_admin_networks`) and restart.
  - **Signing back in silently.** When a session ends (it expired, or was revoked elsewhere) the page goes to the provider, and a provider that keeps its own session signs the person straight back in. After Sign out the page waits for a click, but a provider that does not end its own session (Authentik's default flow does not) signs that click straight in.
  - **Each automatic start holds one of the 20 sign-in places of its client** for 10 minutes (next item). Behind a reverse proxy, set `[api] trusted_proxies` so each person counts on their own. A monitor that opens the UI in a real browser starts one on every visit: give synthetic checks an API token instead. A client that is refused with `429` gets the API's JSON answer, not a page, and the tab stays on it (a reload asks the start address again): open the address of the web interface again in that tab, which has tried, and the page shows the button and a note.
  - **Set it only after every node runs a version that knows it, and remove it before a downgrade.** It is a new key, and an older version refuses a file with a key it does not know (at start-up; a reload keeps the running configuration). With Helm, `config:` reaches every pod through one ConfigMap, so roll the new image out first. `[auth]` is never shared in a cluster, so each node decides.
  - Nothing changes for scripts and agents: a call without a session is a `401`, never a redirect. `GET /api/v1/auth/status` (public) carries `autoStart: true` on the provider's entry, and only then, and is sent with `Cache-Control: no-store`.
- **Sign-ins in progress are counted for each client.** A sign-in that has started and not finished counts for 10 minutes. One client address may have 20 at a time (the table as a whole holds 1,000); a further start from it is answered `429` with `Retry-After` (the seconds until its oldest one ends), and other clients are not affected. The client is the address the API uses for its other limits: behind a reverse proxy, list the proxy in `[api] trusted_proxies` so each person counts on their own (the log says so, once a minute, when a client is refused); an IPv6 client counts by its /64. A loopback address (a proxy on the same host that isn't listed) is not counted, so it can't hold the sign-in back for everyone, and only the 1,000 of the table applies to it.
- **The provider's keys are fetched at a steady pace.** Its discovery document and key set are fetched when first needed, kept for an hour, and fetched again when a token is signed with a key this node doesn't know (the provider rotated its keys). Fetches run one at a time for each provider, and a new one waits at least 30 seconds after the last one that worked, or 60 seconds after one that failed; meanwhile the document held is used. A provider that publishes a new key is followed within that time. A provider that is down is asked once a minute, not on every request, and every 10 seconds when this node holds nothing from it yet (it started while the provider was down). One try ends after 60 seconds at the latest, and counts as a failed one. While this node holds a document it keeps using it for a day past its hour (a day and an hour after it was fetched), so sign-ins go on while the provider is down and the sign-in page says nothing of it; a token signed with a key the document lacks is refused as usual. When nothing is held (the node started while the provider was down, or the document is older than that) the sign-in page says why the last try failed in a few words (such as "the provider did not answer" or "the provider's answer was not understood", never an address or the provider's own text) and when the next try is, and the log has the whole reason, once per try.
- The provider is only contacted while signing in; sessions are local afterwards. Changes to `[auth.oidc]` need a restart. If a provider can't be set up (for example its secret file is missing), it's logged and no "Sign in with ..." button is offered. Password sign-in is then whatever `disable_local_login` and `allowed_admin_networks` say: with the flag on, the break-glass networks still decide who can use a password.

**Seeing the state.** With `disable_local_login = true` the setting is shown, not only logged:
- **On the sign-in page,** a client the password form is offered to sees "or, as an admin on a trusted network, with a password" above it (when there are "Sign in with" buttons) and "Password sign-in is limited to admins on trusted networks. Use it when your sign-in provider is down." under it. A client outside the list still sees "Password sign-in is turned off on this server."
- **In Settings, under Users (admins only),** a "Password sign-in" card lists the networks from `allowed_admin_networks`. It adds an "Includes whole networks" note when any of them is a range of more than one address (the default list is; a list of single hosts such as `192.168.1.10/32`, with or without loopback, is not), says plainly that nobody can sign in with a password when the list is empty, and, for a list that names this machine while `127.0.0.1` is not inside any `[api] trusted_proxies` network, reminds you of the proxy rule below. It describes the node you are connected to. With the flag off nothing is shown.
- **In the API,** `GET /api/v1/auth/status` (public) has `passwordLoginRestricted`: a yes or no, the same for every client (`localLogin` still says whether the form is offered to this one), with no network in it. The networks are `passwordLogin` in `GET /api/v1/users`, which needs the admin role: a viewer, an operator, a token below the admin scope, and an agent token are refused. The block is `restricted`, `networks`, `coversWholeNetworks` (some network is a range, not a single host or this machine), `includesLoopback`, and `loopbackIsTrustedProxy` (`127.0.0.1` is inside a `trusted_proxies` network). The start-up line and the card use one rule for each, so they agree.

**Break-glass sign-in.** Before you rely on `disable_local_login`:
- **`auto_start` (above) never reaches a client that is offered the form,** so a way in from `allowed_admin_networks` is unchanged. For a client outside the list there is no password way in today either, and `#/?autostart=off` only shows the buttons and the reason: with the provider down, the way back is the config edit and restart below.
- **Narrow the list to the machines you manage from.** For one workstation, `allowed_admin_networks = ["192.168.1.10/32"]` (a list of single addresses like this is information at start-up; any range, even a `/31`, still gets the warning); for the host itself, loopback (`["127.0.0.0/8", "::1/128"]`) and an SSH tunnel. `[]` turns password sign-in off for everyone: nobody can then sign in with a password while the provider is down, and the way back is to set `disable_local_login = false` and restart (`wayline config check` warns about an empty list). Look at the address the audit log records for your own sign-in before you narrow it: in a container the server may see the Docker network's gateway instead of your machine, and that address differs from one Docker network to the next (it is not always `172.17.0.1`).
- **A reverse proxy on the same host needs `trusted_proxies = ["127.0.0.1/32"]`.** Unless `127.0.0.1` is inside a network of `[api] trusted_proxies` (an ingress's network does not count), every browser a proxy serves appears to come from the proxy. For Caddy or nginx on `127.0.0.1` that is loopback, so a loopback-only list leaves password sign-in open to everyone the proxy serves, the Internet included if the proxy is exposed. Loopback counts on its own only for `X-Forwarded-Proto` (so HTTP Basic works behind a TLS proxy on the same host), never for `X-Forwarded-For`. When a request from this machine carries `X-Forwarded-For` and the proxy isn't listed, the log says so (an info line, at most once in ten minutes, naming the address the request came from and never the header); list the proxy and it stops. This node reads a client's address only from `X-Forwarded-For`, never from the standard `Forwarded` header, so for a proxy that sends only `Forwarded` the log says to make it send `X-Forwarded-For` first: listing it alone would silence the line and leave every client looking like the proxy.
- **List only the proxies in `trusted_proxies`, never your LAN.** For requests from a listed address the client address is read from `X-Forwarded-For`, so any other machine on the list can send that header itself and claim to be `127.0.0.1`.
- **If the proxy hides the client address, don't rely on addresses.** Behind source NAT (a Kubernetes Service with `externalTrafficPolicy: Cluster`, some ingress and load-balancer setups) every client arrives from a private address of the cluster, so a list of private networks lets everyone in. Use `allowed_admin_networks = []` there, and keep the provider, and the way back above, as your way in.
- **The gate stays in force when a provider fails to set up.** A missing secret file doesn't open password sign-in: with the list narrowed or empty you can be left without either way in. Start-up logs the break-glass line whether or not the provider was set up.
- **Turning the flag on doesn't sign anyone out.** Sessions made before (up to 7 days) and API tokens keep working from anywhere until they expire or you revoke them.
- **Turn on two-factor for the break-glass admin first, then require it.** Enrol it under Settings, Account, and only then put `admin` in `[auth] totp_required_roles`: with the role required and no code set up, that admin's sign-in is refused ("this role must use two-factor sign-in") and they can't reach Settings to enrol.
- **Sign-in lockouts are per node and kept in memory** (a restart clears them). They count the username and the address: anyone on an allowed network can lock the break-glass admin out for up to 15 minutes by failing five times, and behind a proxy with `trusted_proxies` unset every browser shares the proxy's count.

**HTTPS without a proxy.** Out of the box the UI and API on port 8053 are plain HTTP, so on a home network the sign-in form's password crosses the LAN in the clear. Wayline can serve them over HTTPS itself:
```toml
[api]
tls = { self_signed = true }                 # a certificate made on first start
# tls = { cert = "/etc/wayline/api.crt", key = "/etc/wayline/api.key" }   # or your own
```
- **Self-signed:** made once and kept in `<data_dir>/api-tls/` (`cert.pem`, `key.pem`), for `localhost`, the host's name (and `<name>.local`), and its addresses. Browsers warn until you trust it: accept the warning once, or import `cert.pem` into your computer's or browser's trusted certificates to make it go away. Delete the directory to make a new one (for a new address).
- **Your own certificate** (from your CA, or Let's Encrypt with a DNS challenge): PEM files, the server's certificate first; a renewal is picked up within 10 s, and a broken one keeps the previous certificate. With your own certificate the UI also sends HSTS (`Strict-Transport-Security`), so browsers stick to HTTPS for that name. A self-signed one doesn't: with HSTS a browser stops offering to proceed past the warning.
- The same port answers both: `http://` requests are redirected to `https://` (307, so turning TLS off later leaves no cached redirect), except `/livez`, `/readyz`, and `/healthz`, which keep answering health checks (`wayline health`, the Compose healthcheck) over plain HTTP.
- Over HTTPS the session cookie is `Secure` and HTTP Basic works, as behind a TLS proxy.
- `wayline ctl` and `wayline mcp --stdio` on the node use `https://` and trust its self-signed certificate by themselves. From another machine, copy `cert.pem` and pass `--ca-file cert.pem` (with `--url https://<node>:8053`).
- Changing `[api] tls` needs a restart. If the certificate can't be made or loaded, the API stays off (it's logged), rather than falling back to plain HTTP; DNS keeps answering.
- **Settings → System → Listener checks** shows the web UI's certificate: self-signed or yours, the names it covers, its SHA-256 fingerprint (compare it with your browser's before trusting it), and for your own, the days left, with the same health level and alerts as the DNS listeners' certificates ([Listener checks](monitoring.md#listener-checks)).

**Behind a reverse proxy or ingress,** tell Wayline which addresses are proxies so sign-in lockouts, break-glass networks, and the audit log use the real client address from `X-Forwarded-For` (otherwise everyone looks like the proxy, and one person's failed sign-ins lock out everyone):
```toml
[api]
trusted_proxies = ["10.42.0.5/32"]   # your ingress controller's address
```
The same list decides whose `X-Forwarded-Proto: https` counts: it is what lets HTTP Basic work and marks the session cookie `Secure` behind a TLS-terminating proxy. From anyone else the header is ignored, so a client on plain HTTP can't claim HTTPS. A proxy on the same host (Caddy or nginx on `127.0.0.1`) counts for that header without being listed, but not for `X-Forwarded-For`: to have the client address from it, list `127.0.0.1/32`. List only the proxies themselves, never your LAN, or any machine on it can forge the header. The client is the rightmost `X-Forwarded-For` entry that isn't a listed proxy. An entry that isn't a bare IPv4 or IPv6 address (one with a port, in brackets, a word such as `unknown`, an empty entry, or one that isn't text) stops the search there, and the client is then the address the request came from, the proxy's: make the proxy write bare addresses. The log says so at most once in ten minutes (info), naming the listed proxy that wrote the entry and never the entry itself. How this matters for break-glass sign-in is under **Break-glass sign-in** above.

### Audit log
Every change to users, passwords, two-factor sign-in, and API tokens, every sign-in, each account or address lockout, and every configuration reload that changed something is recorded: who (for API tokens, the token and its owner: `token:grafana (owner: ana)`), when, from which address, what changed (`role: viewer → operator`; reloads list the changed settings, never their values), and why, if the caller sent an `X-Wayline-Reason` header. Admins see it under **Settings → Audit log** or `GET /api/v1/audit`.

If the audit log can't be written (a full disk, a broken database), the change that failed to be recorded is logged as an error, and the next change first writes an `audit.gap` entry saying how many went unrecorded and why. Until that works, changes through the API and UI are refused with 503; DNS keeps answering.

Entries are kept for `[auth] audit_retention_days` (365 by default; 0 keeps them forever). Older ones are removed hourly, and each removal is itself recorded as `audit.trim` with a checkpoint hash. Otherwise entries can't be edited or deleted, and each is chained to the previous one with a BLAKE3 hash, so tampering with the database is detectable (after a trim, the chain is checked from the checkpoint):
```sh
wayline audit list -n 20                  # newest first; --action user. or config.reload
wayline audit verify                      # "ok: 42 entries, head 9f3c…" or "BROKEN at entry 17" (exit 1)
curl -s -H "Authorization: Bearer $TOKEN" http://dns.lan:8053/api/v1/audit/verify
```
Keep the `head` hash somewhere else from time to time: a later `verify` with a different head and fewer entries means entries were removed from the end.
