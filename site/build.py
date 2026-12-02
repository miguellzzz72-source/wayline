#!/usr/bin/env python3
"""Builds the Wayline project site into site/_site (ADR-012, DOC-001/004/005).

No dependencies beyond the Python standard library (3.6+). It:
  1. injects the shared header/footer partials into every page,
  2. renders the Standards table and cards from site/data/standards.json,
  3. fails if a ticked roadmap task cites a requirement whose RFCs are missing from that file,
  4. checks that every internal link and asset reference resolves,
  5. renders the "For nerds" page from site/data/architecture.json and fails if it disagrees
     with the repo (crates, Cargo dependencies, public types, ADR/requirement IDs, paths),
  6. checks the links into docs/ (headings and anchors, from the docs themselves, the site, the README,
     the UI and the chart notes, and the help topics) and the size of each docs page (DOC-006, DOC-005),
  7. fails if the four copies of the brand mark (the site's logo file, the inline logo in the site header,
     the web UI's Logo component and its favicon) don't draw the same shapes.

Usage: python3 site/build.py [--check] [--selftest]
  --check     builds into a temp dir and only validates
  --selftest  runs the tests of the docs checks (site/test_docs_links.py, site/test_docs_index.py,
              site/test_brand_mark.py)
"""
import datetime
import difflib
import html
import json
import os
import posixpath
import re
import shutil
import subprocess
import sys
import tempfile
from urllib.parse import unquote

SITE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(SITE)
PAGES = ["index.html", "start.html", "faq.html", "kubernetes.html","install.html", "how-it-works.html", "groups.html", "agents.html", "monitoring.html", "kubernetes-workloads.html", "failover-drills.html", "tour.html",
         # ADR-122 — the Guides menu.
         "guides.html", "guide-settings.html", "guide-cluster.html", "guide-kubernetes.html", "guide-upgrades.html",
         "guide-blocking.html", "guide-devices.html", "guide-encrypted.html", "guide-changes.html", "guide-monitoring.html",
         "guide-users.html",
         "config.html", "helm-values.html", "glossary.html", "performance.html", "standards.html", "decisions.html", "nerds.html",
         # The Developers section (Reference menu): how to work on and extend Wayline.
         "developers.html", "dev-gates.html", "dev-budgets.html", "dev-api.html", "dev-cluster.html", "dev-icons.html",
         "dev-ui-tests.html", "dev-svelte.html", "dev-languages.html"]
STATUS_ORDER = {"supported": 0, "partial": 1, "planned": 2}


def read(path):
    with open(path, encoding="utf-8") as f:
        return f.read()


def build_stamp():
    sha = os.environ.get("GITHUB_SHA", "")
    if not sha:
        try:
            sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT).decode().strip()
        except Exception:
            sha = "local"
    return "{} · {}".format(datetime.date.today().isoformat(), sha[:7])


def req_link(r):
    return '<a class="req" href="https://github.com/miguellzzz72-source/wayline/blob/main/spec/01-requirements.md">{}</a>'.format(
        html.escape(r)
    )


def render_standards(page, data):
    items = sorted(data["standards"], key=lambda s: (STATUS_ORDER[s["status"]], int(s["rfc"])))
    counts = {k: sum(1 for s in items if s["status"] == k) for k in STATUS_ORDER}
    summary = (
        '<p class="muted"><b>{supported}</b> supported · <b>{partial}</b> partial · <b>{planned}</b> planned</p>'.format(**counts)
    )
    rows, cards = [], []
    for s in items:
        rfc, title, status = s["rfc"], html.escape(s["title"]), s["status"]
        link = "https://www.rfc-editor.org/rfc/rfc{}".format(rfc)
        rows.append(
            '      <tr><td><a href="{link}">RFC {rfc}</a></td><td>{title}</td>'
            '<td><span class="pill {status}">{status}</span></td><td>{reqs}</td></tr>'.format(
                link=link, rfc=rfc, title=title, status=status, reqs=" ".join(req_link(r) for r in s["reqs"])
            )
        )
        svg = read(os.path.join(SITE, "diagrams", s["diagram"] + ".svg")).strip()
        cards.append(
            '    <article class="card" id="rfc{rfc}"><h3><a href="{link}">RFC {rfc}</a> '
            '<span class="pill {status}">{status}</span></h3><p><b>{title}.</b> {summary}</p>\n{svg}\n    </article>'.format(
                rfc=rfc, link=link, status=status, title=title, summary=html.escape(s["summary"]), svg=svg
            )
        )
    page = page.replace("<!-- @standards-summary -->", summary)
    page = page.replace("<!-- @standards-rows -->", "\n".join(rows))
    page = page.replace("<!-- @standards-cards -->", "\n".join(cards))
    return page


# REQ: DOC-002/003 (T4.6) — the configuration reference, rendered from the JSON Schema the
# binary prints (`wayline config schema`), committed as docs/config-schema.json and kept
# current by a test in wayline-config. Sections follow the order of a typical config.
CONFIG_ORDER = [
    "config_version", "node", "listen", "upstream", "upstream_group", "route", "list", "filter",
    "group", "client", "clients", "record", "local", "access", "ratelimit", "special", "cache",
    "telemetry", "api", "auth", "cluster",
]


def _resolve(s, defs):
    """Follows $ref / single allOf / Option (anyOf with null); returns (schema, ref name)."""
    name = None
    for _ in range(8):
        if "$ref" in s:
            name = s["$ref"].split("/")[-1]
            s = dict(defs[name], **{k: v for k, v in s.items() if k != "$ref"})
        elif "allOf" in s and len(s["allOf"]) == 1:
            s = dict(s["allOf"][0], **{k: v for k, v in s.items() if k != "allOf"})
        elif "anyOf" in s and any(x.get("type") == "null" for x in s["anyOf"]):
            rest = [x for x in s["anyOf"] if x.get("type") != "null"]
            s = dict(rest[0], **{k: v for k, v in s.items() if k != "anyOf"}) if len(rest) == 1 else s
            if len(rest) != 1:
                break
        else:
            break
    return s, name


def _enum_values(s):
    if "enum" in s:
        return [str(v) for v in s["enum"]]
    alts = s.get("oneOf") or s.get("anyOf") or []
    vals = []
    for a in alts:
        if "const" in a:
            vals.append(str(a["const"]))
        elif "enum" in a:
            vals += [str(v) for v in a["enum"]]
        else:
            return None
    return vals or None


def _type_label(s, defs):
    s, name = _resolve(s, defs)
    vals = _enum_values(s)
    if vals:
        return " | ".join('"{}"'.format(v) for v in vals)
    t = s.get("type")
    if isinstance(t, list):
        t = [x for x in t if x != "null"]
        t = t[0] if len(t) == 1 else "/".join(t)
    if t == "array":
        return "list of " + _type_label(s.get("items", {}), defs)
    if t == "object" and name:
        return name
    if t:
        return {"integer": "integer", "string": "string", "boolean": "true/false", "number": "number"}.get(t, t)
    alts = s.get("oneOf") or s.get("anyOf")
    if alts:
        kinds = sorted({a.get("type", "?") for a in alts})
        if kinds == ["integer", "string"]:
            return "size (bytes or \"32MiB\")"
        return " or ".join(kinds)
    return name or "value"


def _toml(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, str):
        return json.dumps(v)
    if isinstance(v, (int, float)):
        return str(v)
    if isinstance(v, list):
        return "[" + ", ".join(_toml(x) for x in v) + "]" if len(json.dumps(v)) < 60 else "[…]"
    if v is None:
        return "(none)"
    return "{…}"


def _is_table(s, defs):
    r, _ = _resolve(s, defs)
    return r.get("type") == "object" and "properties" in r


def _section(path, s, defs, array, out):
    s, _ = _resolve(s, defs)
    if s.get("type") == "array":
        s, _ = _resolve(s.get("items", {}), defs)
        array = True
    head = "[[{}]]".format(path) if array else "[{}]".format(path)
    anchor = "cfg-" + path.replace(".", "-")
    out.append('<section class="cfg" id="{}"><h3><a href="#{}"><code>{}</code></a></h3>'.format(anchor, anchor, head))
    desc = s.get("description", "")
    if desc:
        out.append("<p>{}</p>".format(_md(desc)))
    rows, nested = [], []
    for key, p in sorted(s.get("properties", {}).items()):
        r, _ = _resolve(p, defs)
        if _is_table(p, defs) or (r.get("type") == "array" and _is_table(r.get("items", {}), defs) and key not in ("rules",)):
            nested.append((key, p))
            continue
        d = p.get("default", r.get("default"))
        rows.append(
            "<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td></tr>".format(
                html.escape(key),
                html.escape(_type_label(p, defs)),
                "<code>{}</code>".format(html.escape(_toml(d))) if "default" in p or "default" in r else "",
                _md(p.get("description", r.get("description", ""))),
            )
        )
    if rows:
        out.append('<div class="table-wrap"><table><thead><tr><th>Key</th><th>Type</th><th>Default</th><th>Meaning</th></tr></thead><tbody>')
        out += rows
        out.append("</tbody></table></div>")
    out.append("</section>")
    for key, p in nested:
        _section(path + "." + key, p, defs, False, out)


def _md(text):
    """Backticks → <code>, the rest escaped; one paragraph."""
    parts = text.replace("\n", " ").split("`")
    return "".join("<code>{}</code>".format(html.escape(x)) if i % 2 else html.escape(x) for i, x in enumerate(parts))


def render_config(page, schema):
    defs = schema.get("$defs", {})
    props = schema["properties"]
    order = [k for k in CONFIG_ORDER if k in props] + sorted(k for k in props if k not in CONFIG_ORDER)
    out, toc = [], []
    scalars = [k for k in order if not _is_table(props[k], defs) and _resolve(props[k], defs)[0].get("type") != "array"]
    if scalars:
        out.append('<section class="cfg" id="cfg-top"><h3><a href="#cfg-top">Top level</a></h3><div class="table-wrap"><table><thead><tr><th>Key</th><th>Type</th><th>Default</th><th>Meaning</th></tr></thead><tbody>')
        for k in scalars:
            p = props[k]
            out.append("<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td></tr>".format(
                k, html.escape(_type_label(p, defs)), "<code>{}</code>".format(html.escape(_toml(p["default"]))) if "default" in p else "", _md(p.get("description", ""))))
        out.append("</tbody></table></div></section>")
    for k in order:
        if k in scalars:
            continue
        array = _resolve(props[k], defs)[0].get("type") == "array"
        toc.append('<a href="#cfg-{}"><code>{}</code></a>'.format(k, ("[[{}]]" if array else "[{}]").format(k)))
        _section(k, props[k], defs, array, out)
    page = page.replace("<!-- @config-toc -->", " · ".join(toc))
    return page.replace("<!-- @config-reference -->", "\n".join(out))


# REQ: DOC-006, OPS-003 — every Helm chart value with its default and meaning, read from the
# chart's own values.yaml (its comments are the documentation), so the page can't drift.
HELM_VALUES = os.path.join(ROOT, "deploy", "helm", "wayline", "values.yaml")
HELM_SCHEMA = os.path.join(ROOT, "deploy", "helm", "wayline", "values.schema.json")
_KEY = re.compile(r'^( *)([A-Za-z0-9_.-]+|"[^"]+"):(?: +(.*))?$')
_REQ = re.compile(r"^REQ: [^—]+— ")


def _desc(lines):
    text = " ".join(x.strip() for x in lines).strip()
    text = _REQ.sub("", text)
    return text[:1].upper() + text[1:]


def parse_values(text):
    """values.yaml → [[path, default or None, description, example]], standard library only.

    Covers what the chart uses: nested maps, scalars, flow lists and maps, and `|` blocks. A
    comment block directly above a key describes it; one directly below a key and followed by
    a blank line is that key's example (commented-out YAML)."""
    lines = text.split("\n")
    rows, stack, pending, last = [], [], [], None
    i = 0
    while i < len(lines):
        raw = lines[i]
        s = raw.strip()
        if not s:
            if pending and last is not None and pending[0] == "after":
                rows[last][3] = "\n".join(pending[1:])
            pending, last = [], None
            i += 1
            continue
        if s.startswith("#"):
            if not pending:
                pending = ["after" if last is not None else "before"]
            pending.append(s[1:])
            i += 1
            continue
        m = _KEY.match(raw)
        if not m:
            i += 1
            continue
        ind, key, val = len(m.group(1)), m.group(2).strip('"'), (m.group(3) or "").strip()
        while stack and stack[-1][0] >= ind:
            stack.pop()
        path = ".".join([k for _, k in stack] + [key])
        desc = _desc(pending[1:]) if pending else ""
        pending = []
        if val.startswith("|"):
            block, i = [], i + 1
            while i < len(lines) and (not lines[i].strip() or len(lines[i]) - len(lines[i].lstrip()) > ind):
                block.append(lines[i])
                i += 1
            while block and not block[-1].strip():
                block.pop()
            cut = min((len(b) - len(b.lstrip()) for b in block if b.strip()), default=0)
            rows.append([path, "\n".join(b[cut:] for b in block), desc, ""])
            last = len(rows) - 1
            continue
        if val:
            rows.append([path, val, desc, ""])
        else:
            stack.append((ind, key))
            rows.append([path, None, desc, ""])
        last = len(rows) - 1
        i += 1
    return rows


def helm_values_errors(rows):
    """Every key the chart's schema knows must be in values.yaml (and so on the page)."""
    schema = json.loads(read(HELM_SCHEMA))
    paths = {r[0] for r in rows}
    errs = []

    def walk(prefix, s):
        for k, p in s.get("properties", {}).items():
            path = prefix + k
            if path not in paths:
                errs.append("helm-values: {} is in values.schema.json but not in values.yaml".format(path))
            walk(path + ".", p)

    walk("", schema)
    return errs


def render_helm_values(page, rows):
    def cell(v):
        if v is None:
            return ""
        if "\n" in v:
            return "<pre><code>{}</code></pre>".format(html.escape(v))
        return "<code>{}</code>".format(html.escape(v))

    def row(r, rel):
        ex = '<pre class="ex"><code>{}</code></pre>'.format(html.escape(r[3])) if r[3] else ""
        return '<tr id="v-{}"><td><code>{}</code></td><td>{}</td><td>{}{}</td></tr>'.format(
            r[0].replace(".", "-"), html.escape(rel), cell(r[1]), _md(r[2]), ex)

    head = '<div class="table-wrap"><table><thead><tr><th>Key</th><th>Default</th><th>Meaning</th></tr></thead><tbody>'
    tops = [r for r in rows if "." not in r[0]]
    out, toc = [], []
    out.append('<section class="cfg helm" id="v-top"><h3><a href="#v-top">Top level</a></h3>' + head)
    out += [row(r, r[0]) for r in tops if r[1] is not None]
    out.append("</tbody></table></div></section>")
    for t in tops:
        if t[1] is not None:
            continue
        toc.append('<a href="#v-{0}"><code>{0}</code></a>'.format(t[0]))
        out.append('<section class="cfg helm" id="v-{0}"><h3><a href="#v-{0}"><code>{0}</code></a></h3>'.format(t[0]))
        if t[2]:
            out.append("<p>{}</p>".format(_md(t[2])))
        inner = [r for r in rows if r[0].startswith(t[0] + ".") and (r[1] is not None or r[2])]
        if inner:
            out.append(head)
            out += [row(r, r[0][len(t[0]) + 1:]) for r in inner]
            out.append("</tbody></table></div>")
        out.append("</section>")
    page = page.replace("<!-- @values-toc -->", " · ".join(toc))
    return page.replace("<!-- @values-reference -->", "\n".join(out))


# REQ: DOC-002/003 (T4.7) — the performance page shows the newest bench-full result in
# site/data/bench/ (harness numbers only) and publishes every result file next to it.
BENCH_DIR = os.path.join(SITE, "data", "bench")


def _us(v):
    return "{:.0f} µs".format(v) if v < 1000 else "{:.1f} ms".format(v / 1000)


def render_transports(name):
    """T9.13 — the newest `bench/run.sh transports` result: cache hits per transport."""
    d = json.loads(read(os.path.join(BENCH_DIR, name)))
    host, s = d["host"], d["summary"]
    out = ['<div class="card bench">', "<h3>By transport</h3>"]
    out.append(
        "<p><b>{cpu}</b> ({cores} threads, {arch}) · {date} · "
        '<a href="data/bench/{name}">raw results (JSON)</a></p>'.format(
            cpu=html.escape(host["cpu"]), cores=host["cores"], arch=host["arch"],
            date=d["started"][:10], name=name,
        )
    )
    out.append('<div class="table-wrap"><table><thead><tr><th>Transport</th><th class="num">Peak qps</th>'
               '<th class="num">p50 at 50%</th><th class="num">p99 at 50%</th><th class="num">Loss</th></tr></thead><tbody>')
    labels = {"cache-hot": "UDP", "cache-hot/tcp": "TCP", "cache-hot/dot": "DoT", "cache-hot/doh": "DoH (HTTP/2)"}
    for key, label in labels.items():
        c = s.get(key)
        if not c:
            continue
        at = (c.get("at_load") or {}).get("50", {})
        lat = at.get("latency_us", c["latency_us"])
        out.append(
            '<tr><td>{l}</td><td class="num">{q:,.0f}</td><td class="num">{p50}</td><td class="num">{p99}</td>'
            '<td class="num">{loss:.2f}%</td></tr>'.format(l=label, q=c["qps"], p50=_us(lat["p50"]), p99=_us(lat["p99"]),
                                                          loss=c["loss_pct"])
        )
    out.append("</tbody></table></div>")
    out.append('<p class="muted">The same cache-hit corpus over each transport, from one node with a throwaway '
               "certificate. UDP, TCP, and DoT from dnsperf; DoH from h2load (RFC 8484 GET). The load generator "
               "runs on the same machine, so compare the rows with each other rather than with other hosts.</p>")
    out.append("</div>")
    return out


def render_bench(page):
    files = sorted(f for f in os.listdir(BENCH_DIR) if f.endswith(".json"))
    full = [f for f in files if f.endswith("-full.json")]
    if not full:
        sys.exit("site/data/bench has no bench-full results")
    name = full[-1]
    d = json.loads(read(os.path.join(BENCH_DIR, name)))
    host, srv, s = d["host"], d["server"], d["summary"]
    raw = "data/bench/" + name
    rev = d["git"]["rev"][:7]
    out = ['<div class="card bench">']
    out.append(
        "<p><b>{cpu}</b> ({cores} threads, {arch}, Linux {kernel}) · {workers} DNS workers · {date} · "
        'commit <a href="https://github.com/miguellzzz72-source/wayline/commit/{full}">{rev}</a> · '
        '<a href="{raw}">raw results (JSON)</a></p>'.format(
            cpu=html.escape(host["cpu"]), cores=host["cores"], arch=host["arch"],
            kernel=html.escape(host["kernel"].split("-")[0]), workers=srv["workers"],
            date=d["started"][:10], full=d["git"]["rev"], rev=rev, raw=raw,
        )
    )
    out.append('<div class="table-wrap"><table><thead><tr><th>Corpus</th><th class="num">Peak qps</th>'
               '<th>Load</th><th class="num">Offered qps</th><th class="num">p50</th><th class="num">p99</th>'
               '<th class="num">Loss</th></tr></thead><tbody>')
    for corpus in ("cache-hot", "blocked", "miss-heavy"):
        c = s.get(corpus)
        if not c:
            continue
        loads = c.get("at_load") or {}
        rows = [(pct, l["offered_qps"], l["latency_us"], l["loss_pct"]) for pct, l in sorted(loads.items(), key=lambda x: int(x[0]))]
        if not rows:
            rows = [("fixed", c["qps"], c["latency_us"], c["loss_pct"])]
        for i, (pct, qps, lat, loss) in enumerate(rows):
            out.append(
                "<tr>{head}<td>{load}</td><td class=\"num\">{qps:,.0f}</td><td class=\"num\">{p50}</td>"
                "<td class=\"num\">{p99}</td><td class=\"num\">{loss:.2f}%</td></tr>".format(
                    head='<td rowspan="{n}"><code>{c}</code></td><td class="num" rowspan="{n}">{peak}</td>'.format(
                        n=len(rows), c=corpus, peak="{:,.0f}".format(c["qps"]) if loads else "—")
                    if i == 0 else "",
                    load=(pct + "%") if pct != "fixed" else "fixed rate", qps=qps,
                    p50=_us(lat["p50"]), p99=_us(lat["p99"]), loss=loss,
                )
            )
    out.append("</tbody></table></div>")
    out.append(
        "<p class=\"muted\">Server: ready in {ready:.0f} ms, filter ready in {filt:.1f} s, {idle:.0f} MiB idle and {peak:.0f} MiB peak RSS "
        "with {n} blocklists loaded. {runs} runs of {dur} s per corpus; each number is the median across runs. "
        "Load generator: dnsperf {tool}, {threads} threads, {clients} clients.</p>".format(
            ready=srv["ready_ms"], filt=srv.get("filter_ready_s", 0), idle=srv["idle_rss_kib"] / 1024,
            peak=srv["peak_rss_kib"] / 1024, n=len(srv.get("lists", [])), runs=d["params"]["runs"],
            dur=d["params"]["duration_s"], tool=html.escape(d["tools"]["dnsperf"]),
            threads=d["params"]["threads"], clients=d["params"]["clients"],
        )
    )
    out.append("</div>")
    transports = [f for f in files if f.endswith("-transports.json")]
    if transports:
        out += render_transports(transports[-1])
    return page.replace("<!-- @bench -->", "\n".join(out)), files


# REQ: DOC-006 — the decisions explorer: every ADR in spec/11-decisions.md, parsed and rendered
# here (a small Markdown subset: paragraphs, nested lists, tables, inline code, bold, italics),
# with its status, the requirements it cites, and the ADRs it mentions and that mention it.
AREAS = {
    "DNS": "DNS core", "UPS": "Upstreams", "FLT": "Filtering", "OBS": "Observability",
    "CLU": "Clustering and HA", "API": "API and UI", "AGT": "Agents", "OPS": "Deployment and operations",
    "DOC": "Site and docs", "NFR": "Performance and footprint",
}
STATUS_TEXT = {
    "accepted": "Agreed with the project owner.",
    "proposed": "Chosen during implementation where the specification left a gap. It is in effect, "
                "and waits for the owner's review.",
}


def md_inline(s, link=None):
    """One line of Markdown. `link(adr_id)` is the address of an ADR the text names (`ADR-061`), or
    None to leave the name plain; with no `link`, every name stays plain."""
    s = html.escape(s, quote=False)
    codes = []

    def code(m):
        codes.append(m.group(1))
        return "\x00{}\x00".format(len(codes) - 1)

    s = re.sub(r"`([^`]+)`", code, s)
    s = re.sub(r"\*\*(.+?)\*\*", r"<b>\1</b>", s)
    s = re.sub(r"(?<![\w*])\*(?![\s*])(.+?)(?<![\s*])\*(?![\w*])", r"<i>\1</i>", s)
    s = re.sub(r"\[([^\]]+)\]\((https?://[^)\s]+)\)", r'<a href="\2">\1</a>', s)
    def adr(m):
        href = link(m.group(0)) if link else None
        return '<a href="{}">{}</a>'.format(href, m.group(0)) if href else m.group(0)

    s = re.sub(r"\bADR-\d{3}\b", adr, s)
    return re.sub("\x00(\\d+)\x00", lambda m: "<code>{}</code>".format(codes[int(m.group(1))]), s)


LIST_RE = re.compile(r"^(\s*)(?:- |(\d+)\. )(.*)$")


def md_list(lines, link=None):
    out, stack = [], []
    for line in lines:
        m = LIST_RE.match(line)
        if not m:
            out.append(" " + md_inline(line.strip(), link))
            continue
        ind, tag = len(m.group(1)), "ol" if m.group(2) else "ul"
        while stack and ind < stack[-1][0]:
            out.append("</li></{}>".format(stack.pop()[1]))
        if not stack or ind > stack[-1][0]:
            out.append("<{}>".format(tag))
            stack.append((ind, tag))
        else:
            out.append("</li>")
        out.append("<li>" + md_inline(m.group(3), link))
    while stack:
        out.append("</li></{}>".format(stack.pop()[1]))
    return "".join(out)


def md_table(lines, link=None):
    rows = [[c.strip() for c in l.strip().strip("|").split("|")] for l in lines]
    rows = [r for r in rows if not all(re.fullmatch(r":?-{2,}:?", c) for c in r)]
    if not rows:
        return ""
    head = "".join("<th>{}</th>".format(md_inline(c, link)) for c in rows[0])
    body = "".join("<tr>{}</tr>".format("".join("<td>{}</td>".format(md_inline(c, link)) for c in r)) for r in rows[1:])
    return '<div class="table-wrap"><table><thead><tr>{}</tr></thead><tbody>{}</tbody></table></div>'.format(head, body)


def md_blocks(lines, link=None):
    out, i = [], 0
    while i < len(lines):
        line = lines[i]
        if not line.strip():
            i += 1
        elif line.lstrip().startswith("|"):
            j = i
            while j < len(lines) and lines[j].lstrip().startswith("|"):
                j += 1
            out.append(md_table(lines[i:j], link))
            i = j
        elif LIST_RE.match(line):
            j = i + 1
            while j < len(lines) and (LIST_RE.match(lines[j]) or (lines[j].startswith("  ") and lines[j].strip())):
                j += 1
            out.append(md_list(lines[i:j], link))
            i = j
        else:
            j = i
            while j < len(lines) and lines[j].strip() and not LIST_RE.match(lines[j]) and not lines[j].lstrip().startswith("|"):
                j += 1
            out.append("<p>{}</p>".format(md_inline(" ".join(l.strip() for l in lines[i:j]), link)))
            i = j
    return "\n".join(out)


ADR_HEAD = re.compile(r"^## (ADR-(\d{3})) — (.*?)(?: \(([^()]*)\))?\s*$")
SECTION = re.compile(r"^\*\*([A-Z][A-Za-z ]+):\*\*\s*(.*)$")


# REQ: DOC-005, DOC-006 (ADR-136) — the records live on part pages, so no page outgrows the page
# budget as decisions are added; decisions.html is their index. ADR-001 to ADR-150 are on pages
# of 50 (decisions-1 to 3). The records after them run three to six times longer, so from
# ADR-151 a page holds 10: decisions-4 is ADR-151 to 160, decisions-5 ADR-161 to 170, and so on.
ADRS_PER_PAGE = 50
LATER_PAGES_FROM = 151
ADRS_PER_LATER_PAGE = 10


def adr_page(num):
    """The part page that holds ADR number `num`."""
    if num < LATER_PAGES_FROM:
        part = (num - 1) // ADRS_PER_PAGE + 1
    else:
        part = (LATER_PAGES_FROM - 1) // ADRS_PER_PAGE + 1 + (num - LATER_PAGES_FROM) // ADRS_PER_LATER_PAGE
    return "decisions-{}.html".format(part)


def adr_href(adr_id):
    """A link to one decision record (`ADR-061`) on its part page."""
    return "{}#{}".format(adr_page(int(adr_id[4:])), adr_id.lower())


def parse_adrs():
    adrs, cur = [], None
    for line in read(os.path.join(ROOT, "spec", "11-decisions.md")).splitlines():
        m = ADR_HEAD.match(line)
        if m:
            cur = {"id": m.group(1), "num": int(m.group(2)), "title": m.group(3).strip(),
                   "status": (m.group(4) or "Proposed").strip(), "heading": line[3:].strip(), "lines": []}
            adrs.append(cur)
        elif line.startswith("## ") or line.startswith("# "):
            cur = None
        elif cur is not None:
            cur["lines"].append(line)
    return adrs


def render_decisions(page, reqs):
    """The index page (decisions.html) and the part pages, as `{name: html}`."""
    adrs = parse_adrs()
    known = {a["id"] for a in adrs}
    ids = [a["id"] for a in adrs]
    if len(ids) != len(known):
        sys.exit("spec/11-decisions.md: an ADR number is used twice")
    for a in adrs:
        body = "\n".join(a["lines"])
        a["mentions"] = sorted({x for x in re.findall(r"\bADR-\d{3}\b", body) if x in known and x != a["id"]})
        a["reqs"] = sorted({x for x in re.findall(r"\b[A-Z]{3}-\d{3}\b", body) if x in reqs})
        a["areas"] = sorted({r[:3] for r in a["reqs"] if r[:3] in AREAS})
    mentioned_by = {a["id"]: [] for a in adrs}
    for a in adrs:
        for x in a["mentions"]:
            mentioned_by[x].append(a["id"])
    counts = {}
    for a in adrs:
        counts[a["status"]] = counts.get(a["status"], 0) + 1
    legend = " ".join(
        '<span><span class="pill {c}">{s}</span> {n} · {t}</span>'.format(
            c=html.escape(s.lower()), s=html.escape(s), n=n, t=html.escape(STATUS_TEXT.get(s.lower(), "")))
        for s, n in sorted(counts.items(), key=lambda kv: -kv[1]))
    summary = '<p class="legend adr-legend">{} decisions. {}</p>'.format(len(adrs), legend)
    num_of = {a["id"]: a["num"] for a in adrs}
    parts = sorted({adr_page(a["num"]) for a in adrs}, key=lambda n: int(n[10:-5]))
    records = {n: [] for n in parts}
    index = []
    for a in sorted(adrs, key=lambda a: a["num"]):
        mine = adr_page(a["num"])

        def here(x, mine=mine):
            # Same part page: an anchor; another one: that page.
            return "#" + x.lower() if adr_page(num_of[x]) == mine else adr_href(x)

        sections, cur = [], None
        for line in a["lines"]:
            m = SECTION.match(line)
            if m:
                cur = [m.group(1), [m.group(2)] if m.group(2) else []]
                sections.append(cur)
            elif cur is None:
                if line.strip():
                    cur = ["Notes", [line]]
                    sections.append(cur)
            else:
                cur[1].append(line)
        gist = ""
        for label, lines in sections:
            if label == "Context" and lines:
                first = re.split(r"(?<=[.!?])\s", " ".join(l.strip() for l in lines if l.strip() and not LIST_RE.match(l)), 1)[0]
                gist = re.sub(r"<[^>]+>", "", md_inline(first))
                break

        # REQ: DOC-005 (ADR-136) — a decision named in the text links to the page that holds it,
        # as the chips do, so the link works without JavaScript and the link check sees it.
        def mention(x, here=here):
            return here(x) if x in known else None

        body = "".join('<h3>{}</h3>{}'.format(html.escape(label), md_blocks(lines, mention)) for label, lines in sections)
        chips = []
        if a["reqs"]:
            chips.append('<p class="chips"><span class="muted small">Requirements</span> ' + " ".join(
                '<span class="chip req" title="{}">{}</span>'.format(html.escape(reqs[r][0]), r) for r in a["reqs"]) + "</p>")
        if a["mentions"]:
            chips.append('<p class="chips"><span class="muted small">Builds on</span> ' + " ".join(
                '<a class="chip adr" href="{}">{}</a>'.format(here(x), x) for x in a["mentions"]) + "</p>")
        if mentioned_by[a["id"]]:
            chips.append('<p class="chips"><span class="muted small">Referenced by</span> ' + " ".join(
                '<a class="chip adr" href="{}">{}</a>'.format(here(x), x) for x in sorted(mentioned_by[a["id"]])) + "</p>")
        areas = "".join('<span class="chip area" data-area="{a}" title="{t}">{a}</span>'.format(a=x, t=html.escape(AREAS[x])) for x in a["areas"])
        gist_html = '<span class="adr-gist muted">{}</span>'.format(html.escape(gist)) if gist else ""
        # The index: one line per record, linking to its part page (the id is kept here too, so
        # an old decisions.html#adr-NNN link still lands on it without JavaScript).
        index.append(
            '<article class="adr adr-row card" id="{lid}" data-num="{num}" data-status="{st}" data-areas="{areas_attr}">'
            '<a class="adr-head" href="{href}"><span class="adr-id">{id}</span> <span class="adr-title">{title}</span></a>'
            '<span class="adr-meta"><span class="pill {st}">{status}</span>{areas}</span>{gist}</article>'.format(
                lid=a["id"].lower(), num=a["num"], st=html.escape(a["status"].lower()), areas_attr=" ".join(a["areas"]),
                href=adr_href(a["id"]), id=a["id"], title=md_inline(a["title"]), status=html.escape(a["status"]),
                areas=areas, gist=gist_html,
            )
        )
        records[mine].append(
            '<details class="adr card" id="{lid}" data-num="{num}" data-status="{st}" data-areas="{areas_attr}">'
            '<summary><span class="adr-head"><span class="adr-id">{id}</span> <span class="adr-title">{title}</span></span>'
            '<span class="adr-meta"><span class="pill {st}">{status}</span>{areas}</span>'
            '{gist}</summary>'
            '<div class="adr-body">{body}{chips}'
            '<p class="small adr-links"><a href="#{lid}">Link to this decision</a> · '
            '<a href="{gh}spec/11-decisions.md#{anchor}">In the specification</a></p></div></details>'.format(
                lid=a["id"].lower(), num=a["num"], st=html.escape(a["status"].lower()), areas_attr=" ".join(a["areas"]),
                id=a["id"], title=md_inline(a["title"]), status=html.escape(a["status"]), areas=areas,
                gist=gist_html,
                body=body, chips="".join(chips), gh=GH, anchor=gh_anchor(a["heading"]),
            )
        )
    def nav(current):
        links = ['<a href="decisions.html"{}>All decisions</a>'.format(' aria-current="page"' if current is None else "")]
        for n in parts:
            nums = [a["num"] for a in adrs if adr_page(a["num"]) == n]
            label = "ADR-{:03d} to {:03d}".format(min(nums), max(nums))
            links.append('<a href="{}"{}>{}</a>'.format(n, ' aria-current="page"' if n == current else "", label))
        return '<nav class="adr-parts" aria-label="Decision pages">{}</nav>'.format(" ".join(links))

    pages = {"decisions.html": page.replace("<!-- @decisions-summary -->", summary + nav(None)).replace(
        "<!-- @decisions -->", "\n".join(index))}
    for n in parts:
        nums = [a["num"] for a in adrs if adr_page(a["num"]) == n]
        span = "ADR-{:03d} to ADR-{:03d}".format(min(nums), max(nums))
        part = page.replace("<title>Decisions — Wayline</title>", "<title>Decisions {} — Wayline</title>".format(span))
        part = part.replace("<h1>Decisions</h1>", "<h1>Decisions <span class=\"muted\">{}</span></h1>".format(span))
        pages[n] = part.replace("<!-- @decisions-summary -->", nav(n)).replace("<!-- @decisions -->", "\n".join(records[n]))
    return pages


# REQ: API-011, DOC-006 (T3.11) — the glossary page, from the same file as the UI's "?" panels.
FLOW_TEXT = {
    "cache": "answered from memory",
    "local": "answered with your own names",
    "blocked": "blocked",
    "route": "sent to the server you chose for that domain",
    "upstream": "sent to a public DNS server",
    "refused": "refused",
}


def render_glossary(page):
    data = json.loads(read(os.path.join(ROOT, "docs", "help", "topics.json")))
    out = []
    for t in sorted(data["topics"], key=lambda t: t["title"].lower()):
        # REQ: DOC-006 (ADR-226) — `anchor` of the start page or `page#anchor` of a topic page;
        # a value in neither form is reported by docs_link_errors() and gets no link here.
        docs = (
            ' <a href="{}">Docs</a>'.format(help_docs_url(t["docs"]))
            if t.get("docs") and help_docs_url(t["docs"]) else ""
        )
        path = ' <span class="pill supported">{}</span>'.format(FLOW_TEXT[t["diagram"]]) if t.get("diagram") else ""
        out.append(
            '<article class="card term" id="{id}"><h3><a href="#{id}">{title}</a>{path}</h3>'
            '<p class="muted small">{term}</p><p>{summary}</p>'
            "<p><b>When:</b> {when}</p><p><b>Example:</b> {example}</p><p><b>Careful:</b> {caution}{docs}</p></article>".format(
                id=html.escape(t["id"]), title=html.escape(t["title"]), term=html.escape(t["term"]),
                summary=html.escape(t["summary"]), when=html.escape(t["when"]), example=html.escape(t["example"]),
                caution=html.escape(t["caution"]), docs=docs, path=path,
            )
        )
    return page.replace("<!-- @glossary -->", "\n".join(out))


# REQ: DOC-004, DOC-006 (T6.10) — the "For nerds" page: an interactive architecture view built
# from site/data/architecture.json and checked against the repo, so it can't drift. Arrows,
# "used by", line counts and dependency users come from the code, not from the JSON.
GH = "https://github.com/miguellzzz72-source/wayline/blob/main/"
GH_TREE = "https://github.com/miguellzzz72-source/wayline/tree/main/"


def cargo_deps(path):
    """Normal dependency names in one Cargo.toml (not dev- or build-dependencies)."""
    deps, on = set(), False
    for line in read(path).splitlines():
        s = line.strip()
        if s.startswith("["):
            h = s.strip("[]").strip()
            on = h == "dependencies" or (h.startswith("target.") and h.endswith(".dependencies")) or h == "workspace.dependencies"
            continue
        m = re.match(r"^([A-Za-z0-9_-]+)\s*(=|\.)", s)
        if on and m:
            deps.add(m.group(1))
    return deps


def gh_anchor(heading):
    """GitHub's heading anchor: lower case, punctuation dropped, spaces to hyphens (letters and
    digits of any script stay, as on GitHub; every ADR heading gives the same anchor either way)."""
    return re.sub(r"[^\w -]", "", heading.lower()).replace(" ", "-")


def repo_ids():
    adrs = {}
    for line in read(os.path.join(ROOT, "spec", "11-decisions.md")).splitlines():
        m = re.match(r"^## (ADR-\d{3})\b(.*)$", line)
        if m:
            adrs[m.group(1)] = (line[3:].strip(), gh_anchor(line[3:].strip()))
    # Requirement rows: spec/01, plus the agent requirements (AGT) defined in spec/13 §2.
    reqs = {}
    for spec in ("01-requirements.md", "13-agent-api-and-mcp.md"):
        for line in read(os.path.join(ROOT, "spec", spec)).splitlines():
            m = re.match(r"\|\s*([A-Z]{3}-\d{3})\s*\|\s*(P\d)\s*\|\s*(.*?)\s*\|\s*$", line)
            if m:
                reqs[m.group(1)] = (m.group(3), spec)
    return adrs, reqs


def rust_stats(src):
    files, lines = 0, 0
    for d, _, names in os.walk(src):
        for n in names:
            if n.endswith(".rs"):
                files += 1
                with open(os.path.join(d, n), encoding="utf-8") as f:
                    lines += sum(1 for _ in f)
    return files, lines


def public_types(src):
    names = set()
    for d, _, files in os.walk(src):
        for n in files:
            if n.endswith(".rs"):
                names |= set(re.findall(r"pub(?:\([a-z]+\))?\s+(?:struct|enum|trait|type)\s+([A-Z][A-Za-z0-9_]*)", read(os.path.join(d, n))))
    return names


def nerds_errors(arch, adrs, reqs):
    errors = []
    dirs = {d for d in os.listdir(os.path.join(ROOT, "crates")) if os.path.isfile(os.path.join(ROOT, "crates", d, "Cargo.toml"))}
    listed = set(arch["crates"])
    errors += ["architecture.json: crate {} is in crates/ but not described".format(c) for c in sorted(dirs - listed)]
    errors += ["architecture.json: crate {} is described but not in crates/".format(c) for c in sorted(listed - dirs)]
    layers = {l["id"] for l in arch["layers"]}
    all_deps = cargo_deps(os.path.join(ROOT, "Cargo.toml"))
    for c in dirs:
        all_deps |= cargo_deps(os.path.join(ROOT, "crates", c, "Cargo.toml"))

    def ids(where, item):
        for a in item.get("adrs", []):
            if a not in adrs:
                errors.append("architecture.json: {} cites {}, which spec/11 doesn't have".format(where, a))
        for r in item.get("reqs", []):
            if r not in reqs:
                errors.append("architecture.json: {} cites {}, which spec/01 doesn't have".format(where, r))
        code = item.get("code")
        if code and not os.path.exists(os.path.join(ROOT, code)):
            errors.append("architecture.json: {} points at {}, which doesn't exist".format(where, code))

    for name, c in arch["crates"].items():
        ids(name, c)
        if c["layer"] not in layers:
            errors.append("architecture.json: {} has unknown layer {}".format(name, c["layer"]))
        if name in dirs and c.get("types"):
            have = public_types(os.path.join(ROOT, "crates", name, "src"))
            errors += ["architecture.json: {} lists type {}, which the crate doesn't define".format(name, t) for t in c["types"] if t not in have]
    for p in arch["pipeline"]:
        ids("pipeline " + p["id"], p)
        if p["crate"] not in arch["crates"]:
            errors.append("architecture.json: pipeline {} names unknown crate {}".format(p["id"], p["crate"]))
    for sec in ("cluster", "agents", "formats"):
        for item in arch[sec]:
            ids("{} {}".format(sec, item.get("title") or item.get("name")), item)
    for g in arch["stack"]:
        for it in g["items"]:
            if it.get("crate") and it["crate"] not in all_deps:
                errors.append("architecture.json: stack entry {} names crate {}, which no Cargo.toml depends on".format(it["name"], it["crate"]))
    return errors


def _chips(item, adrs, reqs):
    out = []
    for a in item.get("adrs", []):
        title, anchor = adrs.get(a, (a, ""))
        out.append('<a class="chip adr" href="{}" title="{}">{}</a>'.format(adr_href(a), html.escape(title), a))
    for r in item.get("reqs", []):
        text, spec = reqs.get(r, ("", "01-requirements.md"))
        title = re.sub(r"\*\*|`", "", text)
        out.append('<a class="chip req" href="{}spec/{}" title="{}">{}</a>'.format(GH, spec, html.escape(title[:240]), r))
    return '<p class="chips">{}</p>'.format(" ".join(out)) if out else ""


def render_nerds(page, arch, adrs, reqs):
    crates = arch["crates"]
    ws = {}
    for name in crates:
        deps = cargo_deps(os.path.join(ROOT, "crates", name, "Cargo.toml"))
        ws[name] = sorted(d for d in deps if d in crates and d != name)
    users = {n: sorted(m for m in crates if n in ws[m]) for n in crates}

    # The diagram: one row per layer, crates spread evenly; arrows from a crate to what it uses.
    W, top, row_h, box_h = 1000, 10, 124, 66
    pos, labels, y = {}, [], top
    for layer in arch["layers"]:
        names = [n for n, c in crates.items() if c["layer"] == layer["id"]]
        if not names:
            continue
        labels.append('<text x="20" y="{}" class="arch-layer">{}</text>'.format(y + 12, html.escape(layer["title"])))
        n = len(names)
        bw = min(170.0, (W - 40 - (n - 1) * 14) / n) if layer["id"] != "bin" else W - 40
        total = n * bw + (n - 1) * 14
        x0 = (W - total) / 2
        for i, name in enumerate(names):
            pos[name] = (x0 + i * (bw + 14), y + 22, bw)
        y += row_h
    height = y - row_h + 22 + box_h + 16
    edges = []
    for a in crates:
        if a == "wayline":
            continue  # the binary uses nearly everything; listed in its panel instead
        for b in ws[a]:
            ax, ay, aw = pos[a]
            bx, by, bw = pos[b]
            x1, x2 = ax + aw / 2, bx + bw / 2
            if abs(ay - by) < 1:  # same row: an arc above
                y1 = ay
                d = "M{:.0f} {:.0f} C{:.0f} {:.0f} {:.0f} {:.0f} {:.0f} {:.0f}".format(x1, y1, x1, y1 - 34, x2, y1 - 34, x2, y1)
            elif ay > by:  # uses something above
                y1, y2 = ay, by + box_h
                d = "M{:.0f} {:.0f} C{:.0f} {:.0f} {:.0f} {:.0f} {:.0f} {:.0f}".format(x1, y1, x1, y1 - 40, x2, y2 + 40, x2, y2)
            else:
                y1, y2 = ay + box_h, by
                d = "M{:.0f} {:.0f} C{:.0f} {:.0f} {:.0f} {:.0f} {:.0f} {:.0f}".format(x1, y1, x1, y1 + 40, x2, y2 - 40, x2, y2)
            edges.append('<path class="arch-edge" data-from="{}" data-to="{}" d="{}" marker-end="url(#arch-arrow)"/>'.format(a, b, d))
    nodes = []
    for name, (x, yy, bw) in pos.items():
        c = crates[name]
        files, lines = rust_stats(os.path.join(ROOT, "crates", name, "src"))
        short = name.replace("wayline-", "") if name != "wayline" else "wayline (binary)"
        nodes.append(
            '<a class="arch-node layer-{layer}" href="#crate-{n}" data-crate="{n}">'
            '<rect x="{x:.0f}" y="{y}" width="{w:.0f}" height="{h}" rx="12"/>'
            # The trailing space keeps "net 2,391 lines" readable as one accessible text.
            '<text x="{cx:.0f}" y="{ty}" text-anchor="middle" class="arch-name">{short} </text>'
            '<text x="{cx:.0f}" y="{ty2}" text-anchor="middle" class="arch-meta">{lines:,} lines</text></a>'.format(
                layer=c["layer"], n=name, sum=html.escape(c["summary"]), x=x, y=yy, w=bw, h=box_h, cx=x + bw / 2,
                ty=yy + 29, ty2=yy + 51, short=html.escape(short), lines=lines,
            )
        )
    svg = (
        '<svg class="arch" viewBox="0 0 {W} {H:.0f}" role="group" aria-label="Crates and how they depend on each other">'
        '<defs><marker id="arch-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">'
        '<path d="M0 0 L10 5 L0 10 z" class="arch-arrowhead"/></marker></defs>'
        "{edges}{labels}{nodes}</svg>"
    ).format(W=W, H=height, labels="".join(labels), edges="".join(edges), nodes="".join(nodes))

    def link(n):
        return '<a href="#crate-{0}"><code>{0}</code></a>'.format(n)

    details = []
    for name, c in crates.items():
        files, lines = rust_stats(os.path.join(ROOT, "crates", name, "src"))
        layer = next(l["title"] for l in arch["layers"] if l["id"] == c["layer"])
        ext = sorted(d for d in cargo_deps(os.path.join(ROOT, "crates", name, "Cargo.toml")) if d not in crates)
        rows = []
        if c.get("types"):
            rows.append("<dt>Main types</dt><dd>{}</dd>".format(" ".join("<code>{}</code>".format(html.escape(t)) for t in c["types"])))
        if c.get("budget"):
            rows.append("<dt>Budget</dt><dd>{}</dd>".format(html.escape(c["budget"])))
        rows.append("<dt>Uses</dt><dd>{}</dd>".format(", ".join(link(d) for d in ws[name]) or "no other Wayline crate"))
        rows.append("<dt>Used by</dt><dd>{}</dd>".format(", ".join(link(d) for d in users[name]) or "nothing (it's the top)"))
        rows.append("<dt>Libraries</dt><dd>{}</dd>".format(", ".join("<code>{}</code>".format(html.escape(d)) for d in ext) or "none"))
        rows.append('<dt>Code</dt><dd><a href="{}{}">{}</a>: {:,} lines of Rust in {} files</dd>'.format(GH_TREE, c["code"], html.escape(c["code"]), lines, files))
        details.append(
            '<article class="card arch-detail" id="crate-{n}"><h3><code>{n}</code> <span class="pill layer">{layer}</span></h3>'
            "<p><b>{sum}</b></p><p>{detail}</p><dl>{rows}</dl>{chips}</article>".format(
                n=name, layer=html.escape(layer), sum=html.escape(c["summary"]), detail=html.escape(c["detail"]),
                rows="".join(rows), chips=_chips(c, adrs, reqs),
            )
        )

    pipe = []
    for i, p in enumerate(arch["pipeline"], 1):
        pipe.append(
            '<li><details><summary><span class="step-n">{i}</span> {title} <span class="muted small">{crate}</span></summary>'
            "<p>{sum}</p>{chips}</details></li>".format(
                i=i, title=html.escape(p["title"]), crate=html.escape(p["crate"]), sum=html.escape(p["summary"]), chips=_chips(p, adrs, reqs)
            )
        )

    def cards(items, key="title"):
        out = []
        for it in items:
            code = ' <a class="small" href="{}{}">code</a>'.format(GH, it["code"]) if it.get("code") else ""
            out.append('<article class="card"><h3>{}</h3><p>{}{}</p>{}</article>'.format(
                html.escape(it[key]), html.escape(it["summary"]), code, _chips(it, adrs, reqs)))
        return "\n".join(out)

    # The tech stack as one card per area: each library with why it's there, and (for Rust
    # crates) small chips naming the Wayline crates that use it, from Cargo.toml.
    stack = []
    for g in arch["stack"]:
        items = []
        for it in g["items"]:
            where = ""
            if it.get("crate"):
                used = sorted(n for n in crates if it["crate"] in cargo_deps(os.path.join(ROOT, "crates", n, "Cargo.toml")))
                where = '<p class="used">used in {}</p>'.format(" ".join(
                    '<a class="chip crate" href="#crate-{}">{}</a>'.format(u, html.escape(u.replace("wayline-", "") if u != "wayline" else "binary"))
                    for u in used))
            items.append("<li><b>{}</b><p>{}</p>{}</li>".format(html.escape(it["name"]), html.escape(it["why"]), where))
        stack.append('<article class="card stack-card"><h3>{}</h3><ul class="stack-list">{}</ul></article>'.format(
            html.escape(g["group"]), "".join(items)))
    stack = ['<div class="stack-grid">'] + stack + ["</div>"]

    # The release gates, straight from spec/00 §5.
    gates = []
    in5 = False
    for line in read(os.path.join(ROOT, "spec", "00-overview.md")).splitlines():
        if line.startswith("## 5."):
            in5 = True
            continue
        if in5 and line.startswith("## "):
            break
        m = re.match(r"^\|\s*([^|]+?)\s*\|\s*([^|]+?)\s*\|\s*$", line)
        if in5 and m and m.group(1) not in ("Metric",) and not set(m.group(1)) <= set("-: "):
            gates.append("<tr><td>{}</td><td>{}</td></tr>".format(html.escape(m.group(1)), html.escape(m.group(2))))
    if not gates:
        sys.exit("spec/00 §5 has no metrics table")

    total_files, total_lines = 0, 0
    for name in crates:
        f, l = rust_stats(os.path.join(ROOT, "crates", name, "src"))
        total_files, total_lines = total_files + f, total_lines + l
    page = page.replace("<!-- @arch-stats -->", "{} crates · {:,} lines of Rust in {} files · {} decisions recorded (ADRs)".format(
        len(crates), total_lines, total_files, len(adrs)))
    page = page.replace("<!-- @arch-diagram -->", svg)
    page = page.replace("<!-- @arch-details -->", "\n".join(details))
    page = page.replace("<!-- @arch-pipeline -->", "\n".join(pipe))
    page = page.replace("<!-- @arch-cluster -->", cards(arch["cluster"]))
    page = page.replace("<!-- @arch-agents -->", cards(arch["agents"]))
    page = page.replace("<!-- @arch-stack -->", "\n".join(stack))
    page = page.replace("<!-- @arch-formats -->", cards(arch["formats"], "name"))
    page = page.replace("<!-- @arch-gates -->", "\n".join(gates))
    return page


def expand_ids(text):
    """'UPS-001, 005, 006' -> {'UPS-001','UPS-005','UPS-006'}"""
    ids = set()
    for m in re.finditer(r"([A-Z]{3})-(\d{3})((?:\s*,\s*\d{3})*)", text):
        prefix = m.group(1)
        ids.add("{}-{}".format(prefix, m.group(2)))
        for extra in re.findall(r"\d{3}", m.group(3)):
            ids.add("{}-{}".format(prefix, extra))
    return ids


def rfcs_in(text):
    out = set()
    for m in re.finditer(r"RFC\s*(\d{4})(?:\s*[–-]\s*(\d{4}))?", text):
        lo = int(m.group(1))
        hi = int(m.group(2)) if m.group(2) else lo
        if hi - lo <= 10:
            out.update(str(n) for n in range(lo, hi + 1))
    return out


def coverage_errors(data):
    """DOC-004: every RFC cited by a requirement of a ticked task must be listed."""
    roadmap = read(os.path.join(ROOT, "spec", "10-roadmap-and-tasks.md"))
    reqs_md = read(os.path.join(ROOT, "spec", "01-requirements.md"))
    ticked = set()
    for line in roadmap.splitlines():
        if line.startswith("- [x]"):
            # Only the requirement list in *( … )*, not IDs mentioned in notes.
            for group in re.findall(r"\*\(([^)]*)\)\*", line):
                ticked |= expand_ids(group)
    row_rfcs = {}
    for line in reqs_md.splitlines():
        m = re.match(r"\|\s*([A-Z]{3}-\d{3})\s*\|", line)
        if m:
            row_rfcs[m.group(1)] = rfcs_in(line)
    listed = set()
    for s in data["standards"]:
        listed |= rfcs_in("RFC " + s["rfc"] + " " + s["title"])
    errors = []
    for req in sorted(ticked):
        for rfc in sorted(row_rfcs.get(req, ())):
            if rfc not in listed:
                errors.append("{} (ticked) cites RFC {} but site/data/standards.json does not list it".format(req, rfc))
    return errors


def link_errors(out_dir, names):
    errors = []
    records = {}
    for name in names:
        text = read(os.path.join(out_dir, name))
        for ref in re.findall(r'(?:href|src)="([^"#]+)"', text):
            if re.match(r"^(https?:|mailto:)", ref):
                continue
            if not os.path.exists(os.path.join(out_dir, ref)):
                errors.append("{}: broken link {}".format(name, ref))
        # REQ: DOC-005 (ADR-136) — a link to a decision record, another page's or an anchor on this
        # one, names the part page that holds it.
        for part, anchor in re.findall(r'href="((?:decisions-\d+\.html)?)#(adr-\d{3})"', text):
            target = part or name
            if target not in records:
                path = os.path.join(out_dir, target)
                records[target] = set(re.findall(r'\bid="(adr-\d{3})"', read(path))) if os.path.exists(path) else set()
            if anchor not in records[target]:
                errors.append("{}: {}#{} is not on that page ({} holds it)".format(
                    name, part, anchor, adr_page(int(anchor[4:]))))
    return errors


# REQ: DOC-006 — links into the docs are checked, so a renamed or moved heading can't silently break
# the site, the README, the "?" help in the UI, the chart notes or the docs themselves.
# REQ: DOC-005 — the size guard on every docs page (DOC-005 holds site pages to 500 KiB).
#
# GitHub documents that it truncates a rendered README beyond 500 KiB (512,000 bytes), and a docs
# page that long is also slow to open from a phone or a Pi. A page over the warning size should be
# split before it gets near the limit; a page at the limit fails the check.
DOCS_WARN_BYTES = 450000
DOCS_MAX_BYTES = 512000

# Historical records name sections as they were: their links are neither rewritten nor checked.
DOCS_LINK_SKIP = ("spec/10-roadmap-and-tasks.md", "spec/11-decisions.md", "docs/review/", "docs/design/")

# REQ: DOC-006 (ADR-226) — where a help topic's `docs` points. The running guide is a start page
# (docs/running.md) and topic pages under docs/running/, so a topic gives either an `anchor` of the
# start page (every heading it ever had still resolves there, as content or as a stub) or
# `page#anchor`, an anchor of docs/running/<page>.md. ui/src/lib/help.ts (docsUrl) and
# render_glossary() build the same links from it; keep the three together.
HELP_DOCS_PAGE = "docs/running.md"
HELP_DOCS_DIR = "docs/running"
HELP_DOCS_ANCHOR = re.compile(r"^[\w-]+$")
HELP_DOCS_PAGE_ANCHOR = re.compile(r"^([a-z0-9][a-z0-9-]*)#([\w-]+)$")


def help_docs_target(docs):
    """(path in the repository, anchor) a help topic's `docs` names, or None when it is neither
    form: `anchor` (a heading of docs/running.md) or `page#anchor` (a heading of docs/running/<page>.md)."""
    m = HELP_DOCS_PAGE_ANCHOR.match(docs)
    if m:
        return "{}/{}.md".format(HELP_DOCS_DIR, m.group(1)), m.group(2)
    if HELP_DOCS_ANCHOR.match(docs):
        return HELP_DOCS_PAGE, docs
    return None


def help_docs_url(docs):
    """The GitHub link for a help topic's `docs`, or None when the value isn't a valid form."""
    target = help_docs_target(docs)
    return "{}{}#{}".format(GH, target[0], target[1]) if target else None

REPO_URL = re.compile(r"^https://github\.com/miguellzzz72-source/wayline/(?:blob|tree)/main/")
# `docs/x.md#anchor` anywhere in a source file: a GitHub URL, a relative path (`../../docs/...`) or a
# bare path. The anchor must have at least one character, so a template such as `#${t.docs}` is not a link.
DOC_REF = re.compile(
    r"(?<![\w.-])(?:https://github\.com/miguellzzz72-source/wayline/(?:blob|tree)/main/|((?:\.\./)+))?"
    r"(docs/[A-Za-z0-9_./-]*\.md)#([A-Za-z0-9_.%~-]+)"
)
MD_FENCE = re.compile(r"^\s*(`{3,}|~{3,})")
MD_HEADING = re.compile(r"^ {0,3}#{1,6}(?:[ \t]+(.*?))?[ \t]*$")
MD_INLINE = re.compile(r"(`+)(.+?)\1|!?\[([^\]]*)\]\([^)]*\)|<[A-Za-z/!][^>]*>|\*\*|\*|__")
MD_CODE_SPAN = re.compile(r"(`+).+?\1")
MD_LINK = re.compile(r"\]\(\s*(<[^>\n]*>|[^)\s]*)")
MD_REF_DEF = re.compile(r"^ {0,3}\[[^\]]+\]:\s*(<[^>\n]*>|\S+)")


def md_lines(text):
    """(line number, line) for the lines of a Markdown text outside fenced code blocks."""
    fence = None
    for n, line in enumerate(text.split("\n"), 1):
        s = line.strip()
        m = MD_FENCE.match(line)
        if fence:
            if s and set(s) == {fence[0]} and len(s) >= len(fence):
                fence = None
            continue
        if m and not (m.group(1)[0] == "`" and "`" in s[len(m.group(1)):]):
            fence = m.group(1)
            continue
        yield n, line


def md_plain(text):
    """A heading's text as GitHub renders it: code marks, links, tags and emphasis marks removed."""
    def one(m):
        if m.group(1):
            return m.group(2)
        return m.group(3) if m.group(3) is not None else ""
    return MD_INLINE.sub(one, text)


def md_headings(text):
    """(line number, level, text, anchor) for each heading of one Markdown text outside code, in
    order: the text as written (closing #s dropped) and the anchor GitHub gives it. A repeated
    heading gets -1, -2, ... the way GitHub numbers them (a heading that already ends in -1 counts too)."""
    seen, found = {}, []
    for n, line in md_lines(text):
        m = MD_HEADING.match(line)
        if not m:
            continue
        title = re.sub(r"[ \t]+#+[ \t]*$", "", m.group(1) or "")
        mark = line.lstrip(" ")
        base = anchor = gh_anchor(md_plain(title))
        while anchor in seen:
            seen[base] += 1
            anchor = "{}-{}".format(base, seen[base])
        seen[anchor] = 0
        found.append((n, len(mark) - len(mark.lstrip("#")), title, anchor))
    return found


def md_anchors(text):
    """The anchors GitHub gives the headings of one Markdown text (see md_headings)."""
    return {anchor for _, _, _, anchor in md_headings(text)}


def md_links(text):
    """(line number, destination) for each link outside code: [x](dest), ![x](dest), [x]: dest."""
    for n, line in md_lines(text):
        line = MD_CODE_SPAN.sub(lambda m: "x" * len(m.group()), line)
        for m in MD_LINK.finditer(line):
            yield n, m.group(1).strip("<>")
        m = MD_REF_DEF.match(line)
        if m:
            yield n, m.group(1).strip("<>")


def link_target(src, dest):
    """(path in the repository, anchor) a link written in file `src` points at, or None when it
    leaves the repository (another site, mailto:). Paths are relative to the repository root."""
    m = REPO_URL.match(dest)
    if m:
        dest, base = dest[m.end():], ""
    elif re.match(r"^(?:[A-Za-z][A-Za-z0-9+.-]*:|//)", dest):
        return None
    else:
        base = posixpath.dirname(src)
    path, _, frag = dest.partition("#")
    path = unquote(path.split("?")[0])
    if path.startswith("/"):
        path, base = path[1:], ""
    path = posixpath.normpath(posixpath.join(base, path)) if path else src
    return path, unquote(frag)


def docs_link_errors(root=ROOT, warnings=None):
    """The problems with links into the docs, as "file:line: message" strings, and (appended to
    `warnings` when given) the docs pages that are getting too long. Checks:
      (a) links inside docs/**/*.md: an in-page `#x` or a `file.md#x` must have a heading,
      (b) `docs/<page>.md#x` in the site, README, CONTRIBUTING, deploy/ and ui/src/,
      (c) the `docs` anchor of each help topic in docs/help/topics.json (the UI and the glossary
          add the page, see HELP_DOCS_PAGE),
    and the size of every docs page. Standard library only; reads files in the repository and
    never fetches a URL."""
    found = []           # (file, line, message)
    anchors = {}         # repo path -> set of anchors, or None when the file does not exist

    def rel(path):
        return os.path.relpath(path, root).replace(os.sep, "/")

    def anchors_of(path):
        if path not in anchors:
            full = os.path.join(root, *path.split("/"))
            anchors[path] = md_anchors(read(full)) if os.path.isfile(full) else None
        return anchors[path]

    def skipped(path):
        return any(path == s or (s.endswith("/") and path.startswith(s)) for s in DOCS_LINK_SKIP)

    def walk(sub, keep):
        """Repository paths under `sub` (a folder) that `keep` accepts, in a stable order."""
        for dirpath, dirs, files in os.walk(os.path.join(root, *sub.split("/"))):
            dirs[:] = sorted(d for d in dirs if d not in ("node_modules", "_site", ".git"))
            for f in sorted(files):
                path = rel(os.path.join(dirpath, f))
                if keep(path):
                    yield path

    def check(src, line, shown, path, frag):
        if path == ".." or path.startswith("../"):
            found.append((src, line, "link {} leaves the repository".format(shown)))
            return
        if not path.endswith(".md"):
            return
        have = anchors_of(path)
        if have is None:
            found.append((src, line, "link {} points at {}, which does not exist".format(shown, path)))
        elif frag and frag not in have:
            near = difflib.get_close_matches(frag, sorted(have), n=1)
            found.append((src, line, "link {} has no matching heading in {}{}".format(
                shown, path, " (closest: #{})".format(near[0]) if near else "")))

    # (a) Markdown pages of the docs.
    for src in walk("docs", lambda p: p.endswith(".md") and not skipped(p)):
        for line, dest in md_links(read(os.path.join(root, *src.split("/")))):
            target = link_target(src, dest)
            if target:
                check(src, line, dest, target[0], target[1])

    # (b) references from everything else that points readers at the docs.
    sources = [p for p in ("README.md", "CONTRIBUTING.md") if os.path.isfile(os.path.join(root, p))]
    sources += walk("site", lambda p: p.endswith(".html") and p.count("/") <= 2)  # the pages and partials
    sources += walk("deploy", lambda p: True)    # includes the chart's notes
    sources += walk("ui/src", lambda p: True)
    for src in sources:
        with open(os.path.join(root, *src.split("/")), "rb") as f:
            raw = f.read()
        if b".md#" not in raw:
            continue
        text = raw.decode("utf-8", "replace")
        for m in DOC_REF.finditer(text):
            line = text.count("\n", 0, m.start()) + 1
            base = posixpath.dirname(src) if m.group(1) else ""
            path = posixpath.normpath(posixpath.join(base, (m.group(1) or "") + m.group(2)))
            check(src, line, m.group(0), path, unquote(m.group(3).rstrip(".,")))

    # (c) the help topics' `docs` anchors.
    topics = os.path.join(root, "docs", "help", "topics.json")
    if os.path.isfile(topics):
        text = read(topics)
        for t in json.loads(text).get("topics", []):
            docs = t.get("docs")
            if not docs:
                continue
            at = text.count("\n", 0, max(text.find('"id": "{}"'.format(t.get("id"))), 0)) + 1
            where = 'help topic "{}"'.format(t.get("id"))
            target = help_docs_target(docs)
            if target is None:
                found.append(("docs/help/topics.json", at,
                              '{}: docs "{}" must be an anchor of {} or page#anchor, a heading of a page '
                              "under {}/ (the UI and the site add the folder and the .md)".format(
                                  where, docs, HELP_DOCS_PAGE, HELP_DOCS_DIR)))
                continue
            path, anchor = target
            have = anchors_of(path)
            if have is None:
                found.append(("docs/help/topics.json", at,
                              '{}: docs "{}" points at {}, which does not exist'.format(where, docs, path)))
            elif anchor not in have:
                near = difflib.get_close_matches(anchor, sorted(have), n=1)
                found.append(("docs/help/topics.json", at,
                              '{}: docs "{}" has no matching heading in {}{}'.format(
                                  where, docs, path, " (closest: #{})".format(near[0]) if near else "")))

    # Size of every docs page.
    for path in walk("docs", lambda p: p.endswith(".md")):
        size = os.path.getsize(os.path.join(root, *path.split("/")))
        if size >= DOCS_MAX_BYTES:
            found.append((path, 0, "{} is {:,} bytes, at or over the {:,}-byte limit (GitHub truncates "
                                   "a page beyond 500 KiB): split it".format(path, size, DOCS_MAX_BYTES)))
        elif size > DOCS_WARN_BYTES and warnings is not None:
            warnings.append("{} is {:,} bytes, over the {:,}-byte warning size (it fails at {:,}; GitHub "
                            "truncates a page beyond 500 KiB): consider splitting it".format(
                                path, size, DOCS_WARN_BYTES, DOCS_MAX_BYTES))

    found.sort(key=lambda e: (e[0], e[1]))
    return ["{}:{}: {}".format(f, n, msg) if n else msg for f, n, msg in found]


# The brand mark is drawn in four places: the site's logo file (the reference, the file the site's
# pages use as their icon), the inline logo in the site header, the web UI's Logo component and the
# web UI's favicon. The check below compares what they draw.
BRAND_REFERENCE = "site/assets/logo.svg"
BRAND_COPIES = ["site/partials/header.html", "ui/src/lib/components/Logo.svelte", "ui/public/favicon.svg"]
BRAND_SKIPPED_TAGS = ("title", "desc", "metadata")


def _brand_words(value):
    """An attribute value with its white space collapsed; a colour in lower case."""
    value = " ".join(value.split())
    return value.lower() if value.startswith("#") else value


def brand_shapes(text):
    """The first <svg> of a file as (viewBox, [(tag, {attribute: value})]): every element inside it in
    document order, with `class` left out and white space and comments ignored. The other attributes of
    the outer <svg> (xmlns, role, label, class, size) don't change what is drawn and are ignored too.
    Raises ValueError when the file has no readable <svg>."""
    import xml.etree.ElementTree as ET
    m = re.search(r"<svg\b.*?</svg>", text, re.S)
    if not m:
        raise ValueError("has no <svg> picture")
    try:
        root = ET.fromstring(m.group(0))
    except ET.ParseError as e:
        raise ValueError("has a picture that is not plain SVG ({})".format(e))
    shapes = []
    for el in root.iter():
        tag = el.tag.rsplit("}", 1)[-1] if isinstance(el.tag, str) else ""
        if el is root or tag in BRAND_SKIPPED_TAGS or not tag:
            continue
        shapes.append((tag, {k: _brand_words(v) for k, v in el.attrib.items() if k != "class"}))
    return _brand_words(root.get("viewBox", "")), shapes


def _brand_difference(want, got):
    """One sentence on the first way two pictures differ, or "" when they draw the same."""
    (want_box, want_shapes), (got_box, got_shapes) = want, got
    if want_box != got_box:
        return "viewBox is {!r}, expected {!r}".format(got_box, want_box)
    for n, ((wtag, wattrs), (gtag, gattrs)) in enumerate(zip(want_shapes, got_shapes), 1):
        if wtag != gtag:
            return "shape {} is <{}>, expected <{}>".format(n, gtag, wtag)
        for key in sorted(set(wattrs) | set(gattrs)):
            if wattrs.get(key) != gattrs.get(key):
                return "shape {} (<{}>): {} is {!r}, expected {!r}".format(
                    n, wtag, key, gattrs.get(key, "(missing)"), wattrs.get(key, "(missing)"))
    if len(want_shapes) != len(got_shapes):
        return "has {} shapes, expected {}".format(len(got_shapes), len(want_shapes))
    return ""


def brand_errors(root=ROOT):
    """The four copies of the brand mark must draw the same shapes: BRAND_REFERENCE and each of
    BRAND_COPIES, compared element by element (tag, geometry, fill and stroke attributes, in order)
    and by viewBox. Returns the errors as strings, one per copy that differs."""
    def load(rel):
        try:
            with open(os.path.join(root, *rel.split("/")), encoding="utf-8") as f:
                return brand_shapes(f.read())
        except OSError as e:
            raise ValueError("cannot be read ({})".format(e.strerror or e))

    try:
        want = load(BRAND_REFERENCE)
    except ValueError as e:
        return ["{}: the brand mark {}".format(BRAND_REFERENCE, e)]
    if not want[1]:
        return ["{}: the brand mark has no shapes".format(BRAND_REFERENCE)]
    errors = []
    for rel in BRAND_COPIES:
        try:
            got = load(rel)
        except ValueError as e:
            errors.append("{}: the brand mark {}".format(rel, e))
            continue
        why = _brand_difference(want, got)
        if why:
            errors.append("{}: the brand mark differs from {}: {}. The same shapes are drawn in {}; "
                          "copy them from {}".format(rel, BRAND_REFERENCE, why,
                                                     ", ".join([BRAND_REFERENCE] + BRAND_COPIES), BRAND_REFERENCE))
    return errors


def selftest():
    """Runs the tests of the docs checks: site/test_docs_links.py (links, anchors, size),
    site/test_docs_index.py (docs/index.py: the start page's contents list and stubs) and
    site/test_brand_mark.py (the four copies of the brand mark)."""
    import unittest
    sys.path.insert(0, SITE)
    suite = unittest.defaultTestLoader.loadTestsFromNames(["test_docs_links", "test_docs_index", "test_brand_mark"])
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    sys.exit(0 if result.wasSuccessful() else 1)


def main():
    if "--selftest" in sys.argv:
        selftest()
    check_only = "--check" in sys.argv
    out = tempfile.mkdtemp() if check_only else os.path.join(SITE, "_site")
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    shutil.copytree(os.path.join(SITE, "assets"), os.path.join(out, "assets"))
    header = read(os.path.join(SITE, "partials", "header.html"))
    footer = read(os.path.join(SITE, "partials", "footer.html")).replace("@@BUILD@@", build_stamp())
    data = json.loads(read(os.path.join(SITE, "data", "standards.json")))
    for s in data["standards"]:
        if s["status"] not in STATUS_ORDER:
            sys.exit("standards.json: bad status {!r} for RFC {}".format(s["status"], s["rfc"]))
    arch = json.loads(read(os.path.join(SITE, "data", "architecture.json")))
    adrs, reqs = repo_ids()
    values_rows = parse_values(read(HELM_VALUES))
    written = []
    for name in PAGES:
        page = read(os.path.join(SITE, name))
        slug = name[:-5]
        h = header.replace('data-page="{}"'.format(slug), 'data-page="{}" aria-current="page"'.format(slug))
        # A page inside the Reference menu marks the menu as current too.
        h = re.sub(r'<details class="sub" data-group="([^"]*)">',
                   lambda m: '<details class="sub{}">'.format(" current" if slug in m.group(1).split() else ""), h)
        page = page.replace("<!-- @header -->", h).replace("<!-- @footer -->", footer)
        if name == "config.html":
            page = render_config(page, json.loads(read(os.path.join(ROOT, "docs", "config-schema.json"))))
        if name == "helm-values.html":
            page = render_helm_values(page, values_rows)
        if name == "glossary.html":
            page = render_glossary(page)
        if name == "performance.html":
            page, bench_files = render_bench(page)
            os.makedirs(os.path.join(out, "data", "bench"), exist_ok=True)
            for bf in bench_files:
                shutil.copy(os.path.join(BENCH_DIR, bf), os.path.join(out, "data", "bench", bf))
        if name == "standards.html":
            page = render_standards(page, data)
        if name == "nerds.html":
            page = render_nerds(page, arch, adrs, reqs)
        # The decisions index and its part pages come from one template.
        generated = render_decisions(page, reqs) if name == "decisions.html" else {name: page}
        for gname, gpage in generated.items():
            if "<!-- @" in gpage:
                sys.exit("{}: unreplaced marker".format(gname))
            with open(os.path.join(out, gname), "w", encoding="utf-8") as f:
                f.write(gpage)
            written.append(gname)
    with open(os.path.join(out, ".nojekyll"), "w") as f:
        f.write("")
    doc_warnings = []
    errors = (coverage_errors(data) + nerds_errors(arch, adrs, reqs) + helm_values_errors(values_rows)
              + link_errors(out, written) + docs_link_errors(ROOT, doc_warnings) + brand_errors(ROOT))
    for w in doc_warnings:
        print("warning: " + w, file=sys.stderr)
    for e in errors:
        print("error: " + e, file=sys.stderr)
    if errors:
        sys.exit(1)
    sizes = {n: os.path.getsize(os.path.join(out, n)) for n in written}
    for n, sz in sizes.items():
        if sz > 500 * 1024:
            sys.exit("{} is {} KiB (> 500 KiB page budget, DOC-005)".format(n, sz // 1024))
    print("site OK: " + ", ".join("{} {:.1f} KiB".format(n, sz / 1024) for n, sz in sizes.items()))
    if not check_only:
        print("built into " + out)


if __name__ == "__main__":
    main()
