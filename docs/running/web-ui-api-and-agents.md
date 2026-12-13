# Web UI, API and agents

The web UI and its health views, the API and the command line client, and the tools and plans for AI agents.

Back to [running.md](../running.md).

## Web UI
Open `http://<server>:8053/` in a browser. On first start it asks for the setup token (see [Users and sign-in](users-and-sign-in.md#users-and-sign-in)) and creates the first admin.

| Page | What it shows |
|---|---|
| Dashboard | queries, blocked %, cache hits, upstream latency, active clients, each with its change against the previous period; one chart whose hover gives the exact figures for each moment (totals and blocked, or the split by status; the Advanced view adds traffic by group and upstream exchanges), with a **Table** view and the change markers; the [service level](monitoring.md#service-level-objectives) (each objective's last 30 days, error budget left, and burn rates); where time goes; top domains, blocked names, and clients with their groups, one line each (click a name to open the query log, tap a count for the full name); upstream share and health. In a cluster, **Showing** switches between every node together, one node, or one site's nodes (remembered in your browser) |
| Query log | search by name (contains, exact, subdomains, wildcard, regex, or none of these), client, status, type, response code (each can be turned around: "not"), slowness, and time; choose a display **Timezone** (browser local, UTC, or any IANA zone, remembered in your browser) with day separators on multi-day views and full date + timezone tooltips; each row shows the winning upstream (when forwarded), how long it took and how much of that was the upstream; **Explain & rule** explains the decision, shows cached or local answer records, and opens the quick-rule form, while blocked rows also offer a one-click **Allow** (with **Undo**). Filters live in the URL, so a search can be bookmarked or shared. **Live** streams new matching queries as they happen (the newest 500 stay on screen) |
| Explain | why any name is or isn't blocked for any device, along with currently known local or cached answer records |
| Clients, Groups, Lists, Upstreams | devices seen and configured; groups and their lists; list download state and size; upstream health (Healthy, Benched, or Probing: the circuit breaker's closed, open, and half-open), traffic, failures by kind (timeouts, connection errors, SERVFAIL, ...), and latency; sortable columns on the main tables |
| Settings | your password and two-factor sign-in, the language of the pages ([Language](#language)), how domain names are drawn ([Domain icons](#domain-icons)), testing a translation of the UI ([Language packs](#language-packs-for-translators)), API tokens, users, the audit log and the backup download (admins; [Backups](../running.md#backups-and-moving-to-a-new-machine)), system information, and the cache ([Cache tools](../running.md#cache-tools)) |

Every chart has a **Table** view. The UI follows the system's light or dark theme (or pick one in the header) and works on phones. Upstreams, lists, and groups can be added and changed on their pages ([Changing the configuration in the UI](#changing-the-configuration-in-the-ui)).

The menu ends with the health icon ([Health](#health)), links to the project on GitHub and its site (plain links: the UI fetches nothing from the internet), then this node's name and version.

The UI is in English, French, Russian and Simplified Chinese ([Language](#language)). For developers, `?lang=en-XA` before the `#` (`http://<server>:8053/?lang=en-XA#/`) shows it with accented, longer text for that one page load, to find text that does not go through the translation layer; nothing is stored.

### Language
The web UI is in English, French (Français), Russian (Русский) and Simplified Chinese (简体中文). The first time a page loads, it uses the first of these that your browser's languages ask for, and English when none of them does.
- **Settings → Account → Language** changes it, in the Simple view and in the Advanced view, and so does a line under the **sign-in** page and the first-run page (where someone who cannot read the page can still find it: beside the page's own word for it, the setting's name is written in English). It lists **Browser's language** (follow your browser again), **English**, and each language by its own name with how complete its translation is, such as "Français · 99%". The completion is the share of the web UI's texts that the translation covers, rounded down, as the project's own check counts it; a text not translated yet shows in English. Choosing a language reloads the page, so unsaved changes on it are lost.
- The choice is yours and stays in this browser, for this Wayline address, as the theme does: nothing is sent to Wayline, kept on a node, copied to other nodes or written to the audit log, and a person who signs in at the same browser meets the same choice. A browser that does not let the page keep it says so, and the page stays as it is. `?lang=` before the `#` applies to one page load only; a choice made on such a page replaces it.
- The first load matches the tags the translations are named by (`fr-FR`, `ru-RU` and `zh-Hans`, which also answers `zh-CN` and `zh-SG`). A browser that lists only `fr`, `fr-CA` or `ru` shows English until French or Russian is chosen here, and Traditional Chinese is never given Simplified text.
- What stays in English in every language: the in-app help (the panel of each "?" button, marked as English text on a translated page), and what the server says (error details, alert text, the log, the audit log, the API, the command line and the agent tools).
- A language's file is downloaded only when it is chosen or matched: a page in English downloads nothing for the others.
- While a [test language pack](#language-packs-for-translators) is in use on a page, the pack decides its language: the setting is disabled there, with a sentence that says why, until the pack is removed. On the pages where the pack is paused (sign-in, setup, another user), the setting works.

### Domain icons
A small mark sits left of each name in the dashboard's **Top domains** and **Top blocked** lists and in the query log. The page draws it from data it already has, so nothing is fetched and nothing about your queries is sent to anyone: no favicon service is involved, and the page's content security policy still allows images only from itself.
- A **brand** Wayline knows gets its colour and logo mark: `netflix.com`, `www.youtube.com`, and a CDN name such as `nflxso.net` (Netflix). About a hundred and twenty brands are known, from two packs: [Simple Icons](https://simpleicons.org) (CC0) first, and [Bootstrap Icons](https://icons.getbootstrap.com) (MIT) for the marks Simple Icons has dropped (Microsoft and Teams, Amazon, LinkedIn, Slack, OpenAI, Xbox, Bing, Skype, Windows, Nintendo); see the [third-party notices](../third-party-notices.md). A few large companies' marks are in neither (Disney+, Hulu, Minecraft, Adobe, the BBC, Walmart, AWS): their names get a monogram.
- Every other name gets a **monogram**: its owner's first letter, in a colour that is always the same for that owner. A name of your own network (`.arpa`, `.lan`, `.local`, Kubernetes) gets a small house. A blocked name's mark is drained of most of its colour. When a privacy level hides names, there are no icons.
- **Settings → Account → Domain icons** picks the style (**Brand and monogram**, **Monogram only**, or **Off**) and the size (**Default**, 20 px, or **Small**, 16 px). The choice is kept for you in this browser. With **Monogram only** or **Off**, the brand marks aren't even downloaded.

### Language packs (for translators)
**Settings → Account → Test a language pack** (in the Advanced view) lets someone translating Wayline see their translation in this web UI before sending it to the project: type a language tag (`de`, `pt-BR`, `zh-Hant`), download the template (`<tag>.json`, every English text of this build) and the notes for translators, fill in the translations, choose the file, and the card checks it with the same rules the project's check applies: what breaks a rule (shown in English), what is missing, what is left over. **Use this pack…** then shows the UI in that language in this browser, and **Download for a pull request** gives the file in the exact form the project keeps. The project site's page [Write a language pack](https://miguellzzz72-source.github.io/wayline/dev-languages.html) is the whole path, with examples, from the template to the pull request.
- The file stays in this browser, for this Wayline address. Nothing about it is sent to Wayline, kept on a node, copied to other nodes, backed up or written to the audit log.
- It is yours: it shows only while you are signed in. Someone else who signs in at the same browser sees their usual language, and a banner that says another user of this browser loaded a test pack.
- It is removed at the next page load after any upgrade (of the web UI or the server, a rollback or a downgrade included; after an upgrade of the server alone, at the first page after you sign in), 7 days after you loaded it (sooner if this computer's clock is set back to before that time), when the copy kept in the browser can't be read, when it could not be checked twice in a row (an error in the check itself, not a finding about your file), when a page can't be drawn with it (the page then loads once more without it), or with **Remove** in the banner or the card. A tab left open never removes or replaces a pack you loaded in another tab since.
- While it is in use, an English banner above every page names the file and its fingerprint. The sign-in, setup and two-factor screens stay in your usual language unless you choose **Show the test pack on this page** (one page load). When you sign out, or your session ends, the page reloads in your usual language (if you signed in with a sign-in provider, signing out takes you to the provider's sign-out first, and the page it sends you back to, or the one Back returns to, is in your usual language), and the pack is back when you sign in again. While a sign-out is still waiting for the server's answer, a sign-in page drawn meanwhile can show the pack's text until the answer comes, and a further click on **Sign out** waits for the same answer. `?lang=en` before the `#` shows real English for one page load.
- A pack can make a label say something other than what a button does: load only a pack you made, or one from someone you trust, and load other people's packs only on a test installation.
- The card's "texts translated" count is of the web UI's own texts. The in-app help (the tooltip and panel of each "?" button) and what the server says (error details and alert text) stay in English and are not in the count; on a translated page the help is marked as English text.

### Health
The icon at the bottom of the menu says how Wayline is doing, for every node of a cluster, and changes shape as well as color:

| Icon | Level | When |
|---|---|---|
| circle with a check (quiet) | healthy | nothing below |
| triangle with "!" (amber) | degraded | DNS answers, but something needs a look: one upstream isn't answering while its group still has others; a group runs on its [backup upstreams](../running.md#backup-upstreams) because every regular member is benched (`group_on_backup`); a cluster node is unreachable, not serving, or behind on configuration for a minute; a list fails to download, or [hasn't changed in 30 days](../running.md#lists-that-stopped-changing); a device was rate-limited in the last 5 minutes; SERVFAIL for 5% or more of the last 5 minutes' queries; a data disk is over 90% full; a [service-level objective](monitoring.md#service-level-objectives) burns its error budget fast; a [listener check](monitoring.md#listener-checks) fails twice in a row; a listener's certificate expires within 14 days; a node's history store (`rollups.db`) couldn't be opened, failed three minute flushes in a row, or failed a read in the last 5 minutes (`history_unavailable`: charts may miss data, DNS still answers, and it is never severe); a node's `WAYLINE_CLUSTER_SITE` is empty, so it uses its `[cluster] site` (`site_empty`: in Helm, a [`resolvers.site.valueFrom`](kubernetes.md) that resolved to nothing) |
| octagon with "×" (red) | severe | DNS is failing for some devices: no upstream in a group answers (its backups included), no node serves DNS (its listeners aren't bound, or none answers its own check), SERVFAIL for 25% or more, or a listener's certificate has expired |

Click it for every reason, its node, and a link to the page to look at. On a phone, where the menu is hidden, a dot on the menu button shows when the level isn't healthy. Device anomalies don't change the level; they have their own badge. A node in [maintenance](../running.md#taking-a-node-down-for-maintenance) is left out of the level (its conditions, and its being unreachable) and listed instead ("1 node in maintenance until 14:00 (SD card swap)"); a node in maintenance that still answers counts as serving. The same answer is at `GET /api/v1/system/health` and in the MCP tool `health`. Each condition is judged over a window it already has (the upstream's circuit breaker, the last 5 minutes, the cluster heartbeat), so one failed lookup doesn't change the icon.

The UI is part of the binary (about 100 KiB compressed). The page is served with a strict Content Security Policy and can't be framed.

### Service health overview
`GET /api/v1/health/overview` answers "is everything OK, and if not, what and since when" in one read, for the [Service health page](monitoring.md#service-health-page), scripts, wall displays, and agents (the MCP tool `health_overview` reads its summary). It adds no health model of its own:
- **The verdict** is the [Health](#health) level and its reasons, put in one sentence (`status.headline`, a code with its parameters and the same in English), with up to two more, and `earlier`: the newest problem in the range that has cleared since (a stretch whose share of queries answered SERVFAIL or served stale, every node together, passed the health thresholds; or an upstream benched and answering again). Every reason carries the numbers and names its sentence is made of (`params`), so a page can say it in your language.
- **Five signals.** Resolution over the last 5 minutes, judged with the health level's own SERVFAIL thresholds (degraded from 5 %, severe from 25 %, from 50 queries), with answers served stale counted against it, at least degraded while the availability [objective](monitoring.md#service-level-objectives) burns its budget fast, and never healthier than the level: the health level judges SERVFAIL per node, so one small node failing makes the tile red even when every node together is under 5 %. Latency p50 and p95 over the same 5 minutes against `[slo] latency_ms`, degraded only while the latency objective burns. Nodes answering, upstreams serving (the ones a node is configured with), and distinct clients (an estimate of the last closed 5-minute slot — null when no slot closed in the last 15 minutes — and peak over the range, with `windowSeconds` = 300 for 1 h / 6 h / 24 h or 3,600 for 7 d, `orMore` covering both `active` and `peak`, and `series.clientsOrMore` per bucket; absent at query-log privacy level 2 and above).
- **The evidence over the range** (`range=1h` in minutes, `6h` and `24h` in 5 minutes, `7d` in hours): answers, SERVFAIL split into what an upstream answered and what the resolver gave itself, answers served stale, latency percentiles, answers per node, answers per upstream. A bucket without data is null, never 0. Percentiles are estimates: the upper edge of the latency bucket they fall in (5000 means 5 s or more). Minutes shipped (ship mode) to the node you ask by nodes that no longer answer (a resolver pod a rollout replaced) count in the cluster's series, as on the Dashboard.
- **Nodes** say what was measured, and whose observation it is (`observer`). A node's DNS state comes from its own checks (ready, listener probes, answers in the last minute) as its heartbeats carry them, from every node that hears it: `answering`, `not_answering` (it says it can't), `no_contact` (linked to the node you ask but not heard there, heard by another: a link problem), `unreachable` (no node that answered hears it: nothing says whether it answers), `maintenance`, or `reachable` (a witness). A member the node you ask has no link to by design (another replica, when you ask a replica) is judged by the nodes that do hear it. Its `history` is separate: `ok`, `missing` (its part didn't arrive), `older_version` (it runs a build without this read), or `unavailable` (its history store fails, the reason `history_unavailable`).
- **Upstreams** by their configured name, never their address or URL: transport, groups, the worst circuit breaker and where it isn't closed, answers, share, success, and p95. One no node is configured with any more, that still has answers in the range, shows with its breaker `unknown` and isn't counted among the upstreams. Past 16, the quietest are summed into a row named `other` and marked `folded`.
- **What changed** is the [change markers](monitoring.md#change-markers) of every node, newest first (50; a summary has the 10 newest, each as its kind, node, time, and English sentence); **checks** (certificates, blocklists, storage, listeners, dropped analytics events, alerts, configuration, clocks) appear only where a source exists, each at the level of the health reasons it covers and in the words of those reasons (for example "2 node(s) behind the primary's configuration").

Parameters: `range` (`1h`, `6h` by default, `24h`, `7d`), `detail` (`full` by default, or `summary`: the verdict, the signals, the nodes that didn't answer and the 10 newest changes, at most 4 KB), and `scope` as for the other reads. Viewers, agents with `analytics:read`, and wall displays may read it. In a cluster the node you ask sends one read to every other node, which answers with what it has already summed (a few KiB on a home network, at most 256 KiB, and only for a range the overview itself asks for); a node that doesn't answer within 2 s is listed in `missingNodes` with why, and its row still shows what its heartbeats say. Each answer is worked out at most once every 10 s for a range, detail, and set of nodes, however many pages or agents ask at the same time, and at most two at once on a node (`Cache-Control: private, max-age=10`), on a thread apart from DNS; a caller that goes away doesn't stop it, and the next one gets it. An answer that takes longer than 20 s, the wait for its turn included (a stalled disk), is a 503 for the callers waiting for it, and the next question tries again. Nothing on the query path changed for it.

During a staged rollout, a node still on the older version answers no part: it is listed as `older_version`, and its own reasons aren't in the overview's level (the headline says the level is from the nodes that answered, `healthy_partial` when they found nothing). The health icon still includes them: it reads every node's reasons with a read older versions know. The two agree again once every node is upgraded.

What it can't see: answers a client rejects while the server reports success; a standalone node's own absence (ask it from elsewhere, or watch `up` in Prometheus); whether your devices fall back to a second resolver (run a [failover drill](../running.md#failover-drills)).

**Reading the answer.** For a page, a script, or an agent that binds to it:
- **Nodes are named by a label** (its pod, else its site, else its ID) wherever an answer names one: `nodes[].name`, an event's `node`, a reason's `node`, `missingNodes[].node`, and `nodes[].observer`. Join on `nodes[].name`, not on `id`; two nodes of one site with no pod name share a label.
- **`nodes[].seenAgoSeconds`** is the age of the freshest heartbeat any node had from the node. It is 0 for the node you ask, and for a node whose part of the read arrived: the part shows it answered just now, whatever its last heartbeat's age.
- **`signals.nodes.level`** comes from the health reasons about nodes (`node_down`, `not_serving`, `probe_failing`), not from the rows, so the two can differ: `node_down` also fires for a member that only the registry knows and that another node hears, whose row says `answering`. Show both.
- **`missingNodes[].reason` is `error`** also when the node refused the request because its clock differs from yours by more than a minute, and when its part couldn't be read.
- **`upstreams[].answers` has three states.** Left out: a node that counted the upstream didn't send its answers per bucket (each node sends them for its 8 busiest upstreams; `answersTotal` still holds every answer), and a summary has no rows. An array with `null` in a bucket no node has data for (a real 0 is a number). An array of nothing but `null`: the upstream has no answers in the range. Draw nothing for the first and the last.
- **A summary's events** (`detail=summary`, the MCP tool) are their own type, `HealthSummary` with `SummaryEvent`: `tUnixMs` (Unix milliseconds: work out "ago" from `generatedUnixSeconds` in the same answer), `kind`, `level`, `node`, and `text.text` (the English sentence), and no `t`, `code`, `params`, or `href`. In the full answer every event has `t` and every sentence a `code`.
- **Distinct clients notes (`signals.clients.note`).** Each note carries a stable `code`, English `text`, and optional `params`:

| Code | When | Parameters |
|---|---|---|
| `clients_privacy` | any node in scope is at query-log privacy level 2 or above (series hidden) | `privacyLevel` (the highest privacy level in scope) |
| `clients_not_recorded` | no closed slot has been recorded yet, or no privacy key is available | `reason` (optional: `"no_key"` when the privacy key could not be stored) |
| `clients_partial` | some node in scope is missing, runs an older build without client sets, or has no key | `nodes` (nodes that reported), `of` (total non-witness nodes in scope) |
| `clients_masked` | recent traffic on some node looks masked (counts are source addresses, not devices; series kept) | none |
| `clients_at_least` | counts are lower bounds (e.g. 7 days with two or more nodes, thinned sketches, or mixed keys) | none |

**Reasons and their parameters.** Every health reason has a `code`, its English `summary`, and `params`: the numbers and names the summary is made of, so a page can say it in the reader's language. Numbers are whole or decimal; texts are names or words as written (show them as text, never as markup). Those that come from a node's own part are cut at 64 characters in the overview; the reasons the asking node adds itself (`node_down`, `sync_lag`, `rollout_stuck`, `cluster_pinned`, `slo_burn`) are not, so don't rely on that length for them. A reason from a node on an older version has no `params`: treat them as optional. In the overview's headline and detail sentences the reason's node is also the parameter `node`.

| Code | Level | Parameters |
|---|---|---|
| `servfail_rate` | degraded from 5 %, severe from 25 % | `pct` (share of the last 5 minutes' queries, one decimal), `total` (those queries) |
| `rate_limited` | degraded | `total` (queries rate-limited in the last 5 minutes) |
| `disk_full` | degraded | `pct` (how full the data disk is, one decimal) |
| `upstream_group_down` | severe | `group`, `upstreams` (the group's upstreams that don't answer, backups included, in one comma-joined text) |
| `group_on_backup` | degraded | `group`, `backups` (its backups that answer, in one comma-joined text), `upstreams` (its regular members that don't, the same way): every regular member is benched and a backup answers |
| `upstream_down` | degraded | `upstream` (its name), `state` (the circuit breaker's own word, `open` or `half_open`; the English sentence says `half-open`) |
| `not_serving` | severe, degraded while another node serves | `cause` (`not_bound`: its listeners aren't bound or it is shutting down; `probes_fail`: every listener fails its own check), `listeners` (how many; only with `probes_fail`) |
| `probe_failing` | degraded | `kind` (`listener`, `web_ui`, or `target`), `target` (the node's own listener or a `[probe]` target), `failures` (in a row) |
| `cert_expiring` | degraded | `kind` (`listener` or `web_ui`), `target`, `days` (days left) |
| `cert_expired` | severe | `kind` (`listener` or `web_ui`), `target`, `days` (days since it expired: a positive number, where `cert_expiring` counts the days left) |
| `list_failing` | degraded | `list` (its name; the error is in `summary` only) |
| `list_stale` | degraded | `list`, `days` (since its content last changed) |
| `kubernetes_stale` | degraded | `seconds` (how old the workload table is) |
| `kubernetes_table_missing` | degraded | `seconds` (how long a resolver pod that stopped waiting for the cluster's workload table has gone without it) |
| `node_down` | degraded | `seconds` (since the node was last heard) |
| `sync_lag` | degraded | `versions` (how many configuration versions behind), `seconds` (for how long) |
| `rollout_stuck` | degraded | `seconds` (how long no canary node has been online) |
| `cluster_pinned` | degraded | `version` (the pinned version), `since` (RFC 3339), `by`, `reason` (the words given when pinning) |
| `slo_burn` | degraded | `objective` (`availability` or `latency`), `alert` (`fast` or `slow`: the pair of windows that burns) |
| `history_unavailable` | degraded, never severe | `op` (`open`, `write`, or `read`: what failed), `failures` (flushes in a row for `write`; errors since start for `open` and `read`) |
| `site_differs` | degraded, only while a group has `nodes` | `announced` (the site the node announced when it created or joined the cluster: the one its groups follow), `configured` (what `[cluster] site` says now) |
| `site_empty` | degraded | `site` (the site the node uses instead: its `[cluster] site`), `required` (`true` when the node must take its site from `WAYLINE_CLUSTER_SITE` and is not ready without it, else `false`) |

### Changing the configuration in the UI
The Upstreams page (servers and upstream groups), the Lists page, and the Groups page each end with a **Manage** table: every entry with where it comes from.

| Badge | Meaning |
|---|---|
| config file | defined in `wayline.toml`; **Edit** makes an override, **Remove** hides it |
| added here | made in the UI or API; **Remove** deletes it |
| overrides the file | the UI's version replaces the file's entry of that name; **Revert to the file** brings the file's version back |
| hidden | the file's entry is left out; **Revert to the file** brings it back |

Each change is checked first: **Check** shows what it will do and any warnings (an upstream group that would lose its last member, a list no group uses), and nothing is saved until **Apply**. For upstreams and lists, **Test it** also tries the draft from this node: an upstream is asked for the root's NS records (it shows the answer and the time, or the error: a bad URL, a TLS name that doesn't match, a timeout), and a list is downloaded and parsed (how many rules, and the first lines it can't use). The API calls are `POST /api/v1/checks/upstream` and `POST /api/v1/checks/list`, with the same body as saving; agents use the MCP tools `check_upstream` and `check_list`. An agent's list check says how many lines couldn't be used and why, but not their text, since that is whatever the URL served; people see the lines in the UI. When a TLS file an upstream draft names (`tls_ca`, `tls_client_cert`, `tls_client_key`) can't be used, an administrator is told why and anyone else only that it couldn't be, not what the file holds or why (the node's log has the detail). A valid certificate file builds, so the check then answers as for any upstream. A change that would leave the configuration invalid is refused with the reason, and nothing is saved: it is checked against the configuration this node applies, its config files (on a primary promoted after a failover, the cluster version it continues from) plus everything made in the UI, with the change. Operators and admins can make changes; every change is audited and reaches every node in a cluster.

Changes are stored in `state.db`, next to named devices and local names. **The config files are never rewritten**: what's in the files stays as written, and `wayline config check` on the files alone still shows the file configuration. Simple view shows the common fields; switch to Advanced for timeouts, TLS names, refresh intervals, blocked-answer modes, priorities, and colors.

**Keep it in Git.** On a node whose configuration comes from Git (`[cluster] config_source = "gitops"`, as with the Helm chart and Argo CD or Flux), the change works at once, but a rebuild from Git won't have it. After **Apply** the UI shows the TOML to add to the repository (with the Helm chart: under `config:` in the values) with a **Copy** button, or which block to remove. Once Git has it, **Revert to the file** removes the UI's copy. The API returns the same text as `keepInGit`. Credentials in an upstream, a list or a forwarded domain read `(hidden)` in that text: write the real values in when you add it to the repository.

The same through the API: `PUT` or `DELETE` on `/api/v1/upstreams/{name}`, `/api/v1/upstream-groups/{name}`, `/api/v1/lists/{name}`, and `/api/v1/groups/{name}`, with `?dryRun=true` to preview. The body has the same fields as the TOML section. `GET /api/v1/config/entries?kind=list` lists the entries with their sources. Credentials in an upstream's, a list's, an alert destination's or a forwarded domain's definition (a header's value, a plugin's `args`, the password and the query values of an address) are not shown back, to an administrator either: they read `(hidden)`, and writing the definition back as it was read keeps the stored values while the definition still goes where it went; a `(hidden)` with nothing to keep, or in a definition whose resolver, proxy, relay or TLS settings changed, is refused with `422` ([Configuration](../configuration.md#credentials-in-definitions)). Plugin upstreams (`exec://`, `unix://`) aren't made here: they're defined in the config file ([Plugin upstreams](../running.md#plugin-upstreams)).

**Export the settings made by hand.** `GET /api/v1/settings/export` answers with one TOML file (`application/toml`, `Content-Disposition: attachment`, `Cache-Control: no-store`) of the entries stored on this node: devices, local names, forwarded domains, quick rules, upstreams, upstream groups, lists, groups and schedules, and anomaly mutes only when named. `?kinds=client,record` chooses kinds (`upstream`, `upstream_group`, `list`, `schedule`, `group`, `client`, `record`, `forward`, `rule`, `anomaly_mute`); a kind that is not in the file, or never, is refused with a `400` (`invalid_parameter`) that says which. It needs the operator role (a viewer gets `403`), runs on a standalone node or on a cluster's primary (a replica answers `409` and names the primary), is audited as `settings.export` (counts, never the file), and is read-only: it takes no configuration lock and changes nothing. An agent token needs `config:read` plus any other scope that gives the operator role (a `config:write:*` scope, an `ops:*` scope or `dhcp:push`; a token with `config:read` alone is refused) and no group restriction (`403` otherwise). The file is not a backup and holds no user name or password in an address, no header value, query value or fragment, but it names your devices and addresses: keep it private. What it holds, what it leaves out and why: [Exporting settings](../running.md#exporting-settings). It has no MCP tool (`get_config` reads each section).

**Import a settings file.** `POST /api/v1/settings/import` takes the file as the request body (`text/plain`, at most 2 MiB, read as UTF-8) and answers with what an import adds, leaves alone or refuses, entry by entry. Without parameters it is a **preview** (`dryRun=true`) that stores nothing and answers with the configuration version it was made at (also the `ETag`). To apply, send `?dryRun=false` with that version as `If-Match` (a number, as the `ETag` gives it; a missing `If-Match` or `*` is a `400` that says to preview first): if the configuration changed in between, the answer is `412` and nothing was stored. `?kinds=client,group` reads only those kinds (the export's names). Each entry is `add`, `unchanged`, `conflict` (with `origin`: `stored`, `file` or `inherited`), `refused` (with `reason`), `needs_value` (with the `fields`) or `left_out`; an import never replaces an entry, never reads a path (a list's `path`, an upstream's certificate files), and creates no entry that had a credential taken out. An import takes only what the file holds (the export never writes a credential), and a credential in the file is never compared with an entry stored here. One refused entry makes an apply a `422` that stores nothing. The apply is one change (one configuration version, one reload); an `Idempotency-Key` makes a retry of the same body and version answer with the first answer, and the same key for another body is a `409`. If the reload fails after the change was stored, the answer is a `500` that names the entries saved and says the import can't be undone through the API. On a node whose configuration is from Git the answer holds `keepInGit`. It needs the operator role, runs on a standalone node or a cluster's primary (a replica answers `409` and names the primary), allows one import check at a time on a node (`503` and `Retry-After` otherwise, a preview included), and is audited as `settings.import` (counts and names, never the file). **An agent token is refused with `403`, whatever its scopes, and no MCP tool imports.** An import can't be undone: take a backup first (`wayline backup create`). See [Importing settings](../running.md#importing-settings).

## API
A REST API (JSON) listens on `0.0.0.0:8053` by default and also serves `/metrics` and the health probes:
```toml
[api]
enabled = true
listen = "0.0.0.0:8053"
```
- The full description is at `/api/v1/openapi.json` (OpenAPI 3.1), so any OpenAPI tool or AI agent can explore it. The same document is in the repository as `docs/api/openapi.json`.
- **Built-in API explorer:** under **Settings → API tokens**, expand **API explorer** (or click **Test in explorer** right after creating a token) to search endpoints, inspect parameters and example bodies, run calls with your current sign-in session or a pasted API token, and copy ready-to-use `curl` commands. Tokens pasted into the explorer stay in memory only, omit the browser's session cookie so you test only that token's own permissions, and never sign you out on `401`/`403`. Mutating routes default to `dryRun=true` wherever supported and ask for confirmation before sending a live change.
- Every endpoint except sign-in, `/auth/status`, the OpenAPI document, and the probes needs a sign-in ([Users and sign-in](users-and-sign-in.md#users-and-sign-in)). The listener also answers only clients inside `[access] allowed_networks`.
- Times take RFC 3339 (`2026-10-03T12:00:00Z`) or a relative offset (`-24h`, `-15m`). Lists come back as `{"items": [...]}`; the query log pages with `nextCursor` → `cursor`. Errors are `application/problem+json` with a stable `code` and a `hint` saying what to change.

| Endpoint | What it returns |
|---|---|
| `GET /api/v1/system/info` | version, node, uptime, listeners, query log on/off, active filter snapshot |
| `GET /api/v1/system/interfaces` | this node's network interfaces (`name`, `up`, `loopback`, assigned addresses) |
| `PUT` / `DELETE /api/v1/listen-interfaces/default` | bind this node's wildcard DNS listeners to specific network interfaces (or revert to the config file; node-local, admins only) |
| `GET /api/v1/system/health` | `healthy`, `degraded`, or `severe`, with every reason, its node, and where to look ([Health](#health)) |
| `GET /api/v1/health/overview?range=6h` | the level in one sentence, the signals, the series over the range, each node's DNS state and each upstream by name, what changed, and the checks; `detail=summary` for 4 KB of it ([Service health overview](#service-health-overview)) |
| `GET /api/v1/analytics/anomalies?acknowledged=false` | device anomalies from every node, each with its `id` and who acknowledged it; `POST /api/v1/analytics/anomalies/acknowledge` (or `/unacknowledge`) with `{"ids": [...], "note": "..."}` marks them seen ([Acknowledging](monitoring.md#acknowledging-findings)); `muted=true` also lists findings an [anomaly mute](monitoring.md#muting-a-kind-of-finding-for-a-device) matched, each with `mutedBy` |
| `PUT` / `DELETE /api/v1/anomaly-mutes/<name>` | mute kinds of finding for devices or groups, or remove the mute ([Muting](monitoring.md#muting-a-kind-of-finding-for-a-device)); listed by `GET /api/v1/config/entries?kind=anomaly_mute` |
| `GET /api/v1/stats/summary?from=-24h` | queries, blocked %, cache hit %, NXDOMAIN/SERVFAIL, active clients, latency by path |
| `GET /api/v1/stats/timeseries?step=minute&from=-1h` | counts per second or minute by status, type, and response code |
| `GET /api/v1/stats/top?kind=blocked&limit=10` | top `domains`, `blocked`, `nxdomain`, or `clients` (add `client=IP` for one device's domains; `hour=previous` for the last complete hour, and for clients `hour=rolling` for the last hour whatever the clock hour) |
| `GET /api/v1/stats/latency?by=upstream` | percentiles by `path`, `qtype`, `upstream`, or `stage` |
| `GET /api/v1/queries?name=ads&status=blocked&from=-1h` | the query log, newest first (filters: `name` + `match`, `client`, `status`, `qtype`, `rcode`, `upstream`, `minLatencyMs`, `from`, `to`; `nameNot`, `clientNot`, `statusNot`, `qtypeNot`, `rcodeNot` keep what a filter does not match). `client` is an address, a Kubernetes workload, or the name of a device from the device list (`client=living-room-tv`): the search then covers every address the device has, up to 64 (`clientTruncated` says when more were left out), or, for a device named only by its MAC, the addresses where that MAC is recognized now (each node looks that up for itself: the kernel's entries are per network segment, so a node that does not see the MAC is not listed as missing). A device with no address to search at on any node (a network alone, or a MAC recognized nowhere now) is a 404; at query-log privacy level 2 and above every device's name is a 422 (`privacy_level`); a device recognized by client ID is refused as before (`client_id_device_unsupported`). With `group`, a device is found by its name only if it is in that group |
| `GET /api/v1/audit?action=user.`, `GET /api/v1/audit/verify` | the audit log, newest first, and a check of its hash chain (admins) |
| `GET /api/v1/queries/stream?status=blocked` | live queries as Server-Sent Events (`event: query` with a query-log row, `event: dropped` with how many matching queries were skipped). Filters: `name` + `match` (not regex), `client`, `group`, `status`, `qtype`, `upstream`, `minLatencyMs`, and `nameNot`, `clientNot`, `statusNot`, `qtypeNot` to keep what a filter does not match; `rate` caps events per second (default 500, at most 2000). At most 16 streams per node; follows the query-log privacy level (level 3: off) |
| `GET /api/v1/explain?name=ads.example.com&client=192.168.1.20` | why a name is or isn't blocked for a device ([explain](../running.md#why-was-it-blocked-explain)) |
| `GET /api/v1/lists`, `/groups`, `/clients`, `/upstreams` | the running configuration with list download state and upstream health (each upstream's `failuresByKind` says whether its failures were timeouts, connection errors, bad replies, unresolved names, SERVFAIL, REFUSED, or other errors) |

The `upstream` filter (on `/queries`, the live tail, and in vqlog) takes an upstream's ID from `/api/v1/upstreams` and finds the forwarded queries it answered. When several devices ask the same name at once, one upstream answer serves them all, and each of their queries names that upstream. Queries logged by earlier builds carry none.

```sh
curl -sN -H "Authorization: Bearer $TOKEN" 'http://dns.lan:8053/api/v1/queries/stream?status=blocked'   # watch blocks live
TOKEN=tt_...   # create one under "API tokens" in users-and-sign-in.md
curl -s -H "Authorization: Bearer $TOKEN" 'http://dns.lan:8053/api/v1/stats/top?kind=blocked&limit=5'
curl -s -H "Authorization: Bearer $TOKEN" 'http://dns.lan:8053/api/v1/queries?client=192.168.1.20&limit=20'
```

### From the shell: `wayline ctl`
The same API from a terminal, with an API token (Settings → API tokens, or `POST /api/v1/tokens` from a signed-in session):
```sh
export WAYLINE_TOKEN=tt_...                 # or --token-file /path/to/token
wayline ctl status                          # version, uptime, the last day's numbers
wayline ctl queries --status blocked --from -1h
wayline ctl top blocked --limit 20
wayline ctl block tiktok.com --group kids --for 120 --note "homework time"
wayline ctl allow cdn.example.com --device living-room-tv
wayline ctl rules                           # quick rules; `ctl unrule <id>` removes one
wayline ctl pause --minutes 10              # `ctl resume` to undo
wayline ctl maintenance start --for 30m --reason "SD card swap"   # `ctl maintenance end` to undo
wayline ctl flush --name example.com --subtree
wayline ctl lists                           # with unique names and hits
wayline ctl plans                           # agents' pending changes; `ctl approve <id>` / `ctl reject <id>`
wayline ctl export-settings -o settings.toml   # the settings made by hand, as a file (docs/running.md, Exporting settings)
wayline ctl import-settings settings.toml      # what an import would add: nothing is changed (add --apply to import; it can't be undone)
wayline ctl get stats/latency by=upstream   # any endpoint (raw JSON)
wayline ctl put groups/kids --data '{"lists": ["oisd-small"]}'
```
- It talks to the node in `[api] listen` from your config (or `--url http://dns.lan:8053`), prints tables, and `--json` prints the API's own JSON for scripts. Errors show the API's explanation and hint; the exit status is non-zero.
- `block` and `allow` take `--dry-run` to see what would change. Rule IDs come from the domain (`block-tiktok-com`).

## AI agents and automation
Give an AI assistant (or any automation) an **agent token** instead of your own account. Create one in **Settings → API tokens → for an AI agent**, or with `POST /api/v1/tokens` from a signed-in session (the session cookie and `X-CSRF-Token`: a token can't create tokens):
```json
{"name": "assistant", "kind": "agent", "scopes": ["analytics:read", "config:read"], "group": "kids", "ratePerMinute": 60}
```

| Scope | Allows |
|---|---|
| `analytics:read` | statistics, top lists, latency, anomalies, explain, cluster status |
| `querylog:read` | the query log and live tail: who asked for what |
| `config:read` | lists, groups, devices, upstreams, local names, forwarded domains; and the settings export, with an operator-level role and no group restriction |
| `config:write:clients`, `config:write:records`, `config:write:forwards`, `config:write:rules`, `config:write:lists`, `config:write:groups`, `config:write:upstreams`, `config:write:ratelimit`, `config:write:anomalies` (`config:write:*` for all) | name and regroup devices; change local names; send domains to other servers; make quick rules; change lists, groups, and upstreams; change the rate limit; mute kinds of device anomaly |
| `ops:pause`, `ops:cache`, `ops:anomalies`, `ops:maintenance`, `ops:annotate` | pause blocking; flush the cache; acknowledge device anomalies; start and end [node maintenance](../running.md#taking-a-node-down-for-maintenance) (at most 2 hours); leave [notes](monitoring.md#change-markers) on the time charts |
| `dhcp:push` | push the leases of a DHCP server on another host (`POST /api/v1/dhcp/leases`) and **nothing else**: the token for a DHCP host, one for each host (it is not tied to a source name: trust it as much as the host; operator level, never a default scope, never granted to an OAuth sign-in for MCP, no MCP tool; it needs `X-Wayline-Reason` like every agent change, and `[agents] enabled = false` switches it off; see [OpenWrt](../openwrt.md#pushing-leases-from-another-host)) |
| `ops:drill` | start and end [failover drills](../running.md#failover-drills) (at most 5 minutes; never a default scope) |
| `cluster:admin` | promote a node to primary |
| `cluster:upgrade` | ask native nodes to [install a newer version](../running.md#upgrading-from-the-cluster) (admin level, never a default scope, never granted to an OAuth sign-in for MCP: make an agent token for it, as the chart's upgrade hook needs) |

The default is `analytics:read` and `config:read`: read-only, without the query log. A token never gets more than its owner's role allows. `config:read` also lets an agent read the MAC address of any address it asks about, through `identify_device` and explain (the same MAC addresses the device keys in `GET /api/v1/clients` show); a token limited to a group, or with `analytics:read` alone, doesn't get them. The router's lease list (`/api/v1/dhcp/leases`) stays closed to agents.

**What an agent can't do:**
- Anything not listed above is refused. That covers users, tokens, passwords, backups, and the audit log.
- With `group`, it sees and changes only that group's devices and queries, and other views are refused.
- An agent limited to a group, or without `querylog:read`, doesn't get what it couldn't read otherwise:
  - Deleting a copy stored in the UI that isn't in effect (a device of the config files has its name, or the devices made in the UI don't apply) answers that copy by its name only; the audit log keeps it whole.
  - A refused device change whose reasons can name devices it can't read says, instead of them, that the change conflicts with another device, which the answer doesn't name (the hint says what to do), or that the devices made through the API don't apply now; an operator sees why when making the change in the UI.
  - A delete it makes while the devices made through the API don't apply says that, without the reasons.
  - On a pinned cluster, a change it sends is refused with the pin and the sections it holds back, without the diff.

**Every change from an agent:**
- needs an `X-Wayline-Reason` header (refused with 400 without one);
- is recorded in the audit log as `agent:<token> (owner: <you>)`, with the agent software from `X-Wayline-Client`;
- can be tried first with `?dryRun=true`. That works for every change (devices, names, forwarded domains, quick rules, lists, groups, upstreams, promotion); the answer says what would change, with the numbers behind it (`impact`, `recentQueries`), and nothing changes.

**Limits:** agents get 120 requests a minute each (`[agents] rate_per_minute`, or the token's `ratePerMinute`). Over the limit, they get 429 with `Retry-After`.

**Kill switch:** `[agents] enabled = false` refuses every agent token at once, on every node of a cluster, while people and their own tokens keep working.

### MCP (Model Context Protocol)
Every node serves MCP at `http://<node>:8053/mcp` (Streamable HTTP), so agents like Claude can use Wayline directly. Authenticate with an agent token (`Authorization: Bearer tt_…`).

For agents that start their tools as a subprocess, use the stdio transport. It relays to a node (`WAYLINE_TOKEN` or `--token-file`; the address comes from `--url` or the config files):
```json
{"mcpServers": {"wayline": {"command": "wayline", "args": ["mcp", "--stdio", "--url", "http://192.168.1.2:8053"],
                             "env": {"WAYLINE_TOKEN": "tt_…"}}}}
```

| Tool | What it answers |
|---|---|
| `get_overview` | queries, blocked %, cache hits, NXDOMAIN, clients, latency for a window |
| `top_items` | top domains / blocked / NXDOMAIN / clients, per client or group |
| `search_queries` | the query log, filtered and paged (needs `querylog:read`) |
| `explain_decision` | why a name was blocked or routed for a client |
| `get_client_profile` | a device: identity, groups, recent and slow queries from every address it has |
| `latency_breakdown` | percentiles by stage, upstream, client, or query type |
| `health` | healthy, degraded, or severe, and why (start here when something seems wrong) |
| `health_overview` | the [Service health overview](#service-health-overview) in brief (at most 4 KB): the level in one sentence, a problem that cleared earlier, the signals, the nodes that didn't answer and why, and the 10 newest changes |
| `diagnose_incident` | why something broke: ranked hypotheses with evidence, what changed, affected dependents, devices with failures, and next steps |
| `blast_radius` | the observed graph around a subject at an instant: nodes, edges, provenance (declared, observed, inferred), confidence, and truncation |
| `upstream_health` | upstream health (healthy, benched, probing), latency |
| `list_effectiveness` | list sizes, updates, errors, hits, unique names, and overlap |
| `find_anomalies` | device anomalies from every node with evidence (including NXDOMAIN storms and DGA-like names), optionally only the unacknowledged ones, or with `muted` also the ones a mute matched |
| `list_anomaly_mutes` | the [anomaly mutes](monitoring.md#muting-a-kind-of-finding-for-a-device): devices or groups, kinds, end time, note (needs `config:read`) |
| `acknowledge_anomalies` | marks findings as seen on every node, or takes it back with `undo` (needs `ops:anomalies`; changes at once, audited) |
| `new_domains` | domains devices contacted for the first time, with DGA scores |
| `vqlog` | any count, top list, percentile, or time series over the query log, in one query (needs `querylog:read`; below) |
| `cluster_status` | members, roles, sync, versions, checks, each node's maintenance window |
| `list_annotations` | what changed and when: every node's [change markers](monitoring.md#change-markers), newest first (needs `analytics:read`) |
| `annotate` | leave a note on every time chart (needs `ops:annotate`; changes at once, audited) |
| `start_maintenance`, `end_maintenance` | put a node in [maintenance](../running.md#taking-a-node-down-for-maintenance) for up to 2 hours (not ready, still answering, alerts paused), or end it (needs `ops:maintenance`; changes at once, audited) |
| `plan_failover_drill` | plan a [failover drill](../running.md#failover-drills): the preview lists every precondition, the baseline, and the devices (needs `ops:drill` to apply; never a default scope) |
| `drill_report` | the newest drills, or one report: who followed, who was stuck, time to failover, who came back |
| `get_config` | one configuration section (no secrets) |

### Analytics in one query (vqlog)
`vqlog` is a small query language over the query log, for agents and for you: one query instead of many narrow tools, and never SQL. Stages are separated by `|`:
```text
from -24h | where status = blocked and group = kids | top 10 name
from -7d | where client = 192.168.1.20 | bucket 1h | stats count, p95(latency)
where name under roku.com | by client | stats count, distinct(name)
from -1h | where latency > 200 | by upstream | stats count, p50(latency), p99(latency)
from -1d | where status = blocked and (client = 192.168.1.20 or name under roku.com) | top 10 name
from -180d | where status = blocked | bucket 1d | stats count
```
| Stage | |
|---|---|
| `from TIME [to TIME]` | `-30m`, `-24h`, `-7d`, or RFC 3339 (default: the last 24 hours) |
| `where FIELD OP VALUE [and …] [or …]` | `and` binds tighter than `or`; a group in parentheses, `(A or B and C)`, is one term (one level deep). Fields `name`, `client`, `group`, `status`, `qtype`, `rcode`, `upstream`, `proto`, `latency`, `upstream_latency`; `=`, `!=`, `in (a, b)`, `not in (a, b)`; names also `~` (glob: `"*.tiktok.*"`), `has` (part of the name), `under` (the name and below); a client can be a CIDR (`192.168.2.0/24`); latencies `>`, `>=`, `<`, `<=` in ms |
| `bucket 5m` (`1h`, `1d`) | a time series: one row per bucket |
| `by KEY, …` | `name`, `domain` (the registrable domain), `client`, `group`, `status`, `qtype`, `rcode`, `upstream`, `proto` (up to three) |
| `stats …` | `count`, `distinct(KEY)`, and `avg`, `min`, `max`, `p50`, `p90`, `p95`, `p99` of `latency`, `upstream_latency`, `answers`, or `bytes` |
| `top N KEY` | the same as `by KEY \| stats count \| sort count desc \| limit N` |
| `sort COLUMN [asc\|desc]`, `limit N` | by any column; at most 200 rows (default 50) |

In the web UI, **Analyze** (under Monitor) runs vqlog: type a query or pick an example, run it or only estimate its cost, and click a name, domain, or client in the result to open those queries in the query log. The URL keeps the query, so a result can be shared.

`GET /api/v1/analytics/vqlog?q=…` (or the MCP tool `vqlog`) answers with a table (`columns`, `rows`; a `client` column comes with `clientName`), the query as it was understood (`query`, with the defaults filled in), and what it cost (`cost`: the rows it could read at most, then the rows scanned and matched). `dryRun=true` (`estimateOnly` in MCP) only estimates. Mistakes come back as 400 with a hint listing the choices (the groups, the statuses, …).

**Long windows.** The query log keeps `retention_days` (30 by default). For a window that reaches back further, or with the query log off, counts by at most one of `status`, `qtype`, `rcode`, `proto`, or `group` (as the key, the filter, or both, with buckets of `1h` or longer) come from the rollups instead, which keep hours for 400 days and days for good. The answer says so (`source: "rollups"`). Other queries over such a window cover what the query log still has, and say that in `note`.

**Limits:** a query that could read more than 100 million logged queries is refused (narrow the time or filter first). A scan stops at 2 million matching queries, 100,000 groups, or 25 seconds, and says so (`truncated`, `truncatedReason`); the numbers then cover the newest queries. It needs `querylog:read`, isn't available to agents restricted to a group, and sees what the privacy level lets the query log keep. On a cluster's primary it covers the query logs replicas ship to it.

**Signing in with SSO (OAuth).** Instead of pasting an agent token, an MCP client can sign you in through your OIDC provider (MCP's OAuth 2.1 flow). Set the provider and register the MCP client with it:
```toml
[auth.oidc]
public_url = "https://dns.example.com"
mcp_provider = "keycloak"            # one of your [[auth.oidc.provider]] ids
# mcp_audience = "https://dns.example.com/mcp"   # the default
```
- Wayline publishes `/.well-known/oauth-protected-resource` (RFC 9728) naming the provider as the authorization server, and answers an unauthenticated `/mcp` with a `WWW-Authenticate` header pointing there, so MCP clients find the sign-in on their own.
- At the provider, give the MCP client an audience of `https://dns.example.com/mcp` (Keycloak: an audience mapper; Authentik and others: the resource or audience setting) and offer the Wayline scopes (`analytics:read`, `config:write:rules`, ...) as optional client scopes. You consent to the ones the agent gets; with none, it gets the read-only default.
- The access token must be a JWT signed by the provider. It's checked for signature, issuer, audience, and expiry on every request; opaque tokens aren't supported.
- It acts as an agent for **your account**: never above your role, audited as `agent:oauth:<client> (owner: <you>)`. You must have signed in to the web UI with that provider once, so your account exists.

**Resources and prompts.** Besides tools, the server offers three read-only **resources** (JSON documents an assistant can attach) and four **prompts** (ready-made requests that walk the assistant through the right tools):

| Resource | What it holds |
|---|---|
| `wayline://cluster/status` | members, roles, sync, versions, checks, each node's machine |
| `wayline://config` | the running configuration without secrets (a header's value, a plugin's argument, and the password and query values of an address read `(hidden)`): upstreams, lists, groups (with their sources), devices, local names, forwarded domains, quick rules |
| `wayline://reports/daily` | the last 24 hours: totals, top domains, blocked names and clients, upstream health, anomalies |

| Prompt | Arguments | What it does |
|---|---|---|
| `investigate_device` | `client`, `window` | profile, anomalies, explanations, and latency for one device |
| `weekly_network_report` | | the week's numbers and the three things most worth attention |
| `tune_blocklists` | | dead or failing lists, likely false positives, and proposed plans |
| `upstream_health_review` | `window` | upstream health and latency, and a proposed strategy change |

Resources read the same REST routes with the agent's token, so scopes apply: a part the token can't read shows as an error. Prompts only suggest changes as plans; they never apply them.

**Changing things.** Write tools never change anything directly: each makes a *plan* (see [Plans and approval](#plans-and-approval)).

| Tool | Plans to | Scope |
|---|---|---|
| `plan_block_domain`, `plan_allow_domain` | block or allow a domain for everyone, devices, or groups, optionally for a while (a quick rule) | `config:write:rules` |
| `plan_rename_client`, `plan_assign_client` | rename a device; name a device and set its groups | `config:write:clients` |
| `plan_set_local_name`, `plan_remove_local_name` | answer a local name with your own records, or stop | `config:write:records` |
| `plan_forward_domain` | send a domain to other DNS servers | `config:write:forwards` |
| `plan_add_list` | add a filter list (URL or inline rules) | `config:write:lists` |
| `plan_update_group` | change a group's networks, lists, blocked answer, priority, or schedules | `config:write:groups` (+ `config:read`) |
| `plan_set_schedule` | make or change a weekly schedule (a bedtime, extra lists, blocked services) | `config:write:groups` |
| `plan_set_anomaly_mute`, `plan_remove_anomaly_mute` | mute kinds of device anomaly for devices or groups (at least one device or group and one kind; give a note and prefer an end time), or remove the mute | `config:write:anomalies` (+ `config:read`) |
| `plan_set_ratelimit` | change the per-client rate limit (queries per window, the action, exempt addresses, how clients are grouped) | `config:write:ratelimit` (+ `config:read`) |
| `plan_update_upstreams` | change or add an upstream server or upstream group | `config:write:upstreams` (+ `config:read`) |
| `apply_plan`, `discard_plan`, `list_plans` | make the planned change; drop a plan; list yours | the plan's scope |

A few low-risk operations act at once, without a plan, and are audited like any change: `flush_cache` (`ops:cache`), `pause_blocking` for 1 to 60 minutes and `resume_blocking` (`ops:pause`), `acknowledge_anomalies` (`ops:anomalies`), and `start_maintenance` for up to 2 hours and `end_maintenance` (`ops:maintenance`; the reason is shown with the window). Three checks change nothing but reach out from the node, so they're audited too and need the scope that would save the entry: `check_upstream` (`config:write:upstreams`) and `check_list` (`config:write:lists`) try a draft before a plan adds it, and `check_configured_list` (`config:write:lists`) is **Check now** of a list already configured, on the node that downloads lists (see [Filter lists](../running.md#filter-lists)). **Refresh now** is an operator's button: agent tokens are refused, and it has no tool. Every write tool needs a `reason`.

**How the tools behave:**
- **Cluster-wide by default.** `get_overview`, `top_items`, `search_queries`, `latency_breakdown`, and `get_client_profile` take `scope` (`cluster`, `site:<name>`, `node:<name>`, `node:local`), and every result has `missingNodes`: the nodes in scope that didn't answer within 2 seconds, so a partial answer is never mistaken for a whole one. Upstream health and anomalies are the connected node's own.
- **Side effects are stated.** Each tool's description starts with what it does ("Read-only.", "Plans a change", "Changes at once"), and its MCP annotations agree (`readOnlyHint`, `destructiveHint`).
- **Same checks as REST.** Every tool calls the REST API with the agent's own token, so its scopes, group restriction, rate limit, privacy level, and the kill switch all apply. A tool the token can't use answers with an error. The rate limit counts tool calls (requests to `/mcp`, and each message of a JSON-RPC batch, which holds at most 16), not the REST reads a tool makes, and the audit log records the agent's own address for changes made through a tool.
- **Capped results.** Results stop at 200 rows / 32 KiB, with a note to narrow or page.
- **Stable catalog.** It's committed as `docs/api/mcp-tools.json`, and CI checks it with the official MCP SDK (`deploy/mcp-e2e.sh`).

### Plans and approval
A `plan_*` tool asks the node what the change would do (the same dry run as `?dryRun=true`) and keeps the answer as a plan for 10 minutes. The agent gets a `planId` and a preview: before and after, how many recent queries it affects, and any warnings.

- **`apply_plan`** makes the change exactly as planned, on every node. If anything in the configuration changed since the plan was made, the plan is **stale** and nothing happens; the agent plans again. Applying twice changes nothing more.
- **Approval:** with `[agents] require_approval = true`, a plan waits for a person. Operators see **N agent changes to review** in the header and approve or reject on the **Agent changes** page (or `POST /api/v1/plans/{id}/approve` and `/reject`). Agent tokens can't approve anything, their own plans included. Approvals and rejections are audited.
- **Who did it:** the change is audited as the agent, with its owner, its MCP client, and the plan's reason. The approval is a separate audit entry under the operator's name.
- **What it would have done:** a plan tool takes `simulate` (`"24h"`, up to `"7d"`): the preview then carries `simulation`, the change replayed over the query log (see [Trying a change against yesterday's traffic](../running.md#trying-a-change-against-yesterdays-traffic)). Plans don't simulate unless the agent asks, because a simulation costs CPU on every node; an operator can make every plan simulate with `[simulate] plans_by_default = true` (Settings → Query handling → Change simulation). No agent tool can turn that on. If the node is busy with another simulation, the plan is made without it and its `note` says so. `simulate_change` previews a change's simulation without making a plan. Simulating needs the `querylog:read` scope too.
- `GET /api/v1/plans` lists plans for the last day (an agent token sees only its own).
- Plans live in the memory of the node that made them: a restart drops open plans (the agent just plans again). In a cluster, point agents at the node whose UI you use (normally the primary).
