#!/usr/bin/env python3
"""REQ: DOC-006 (ADR-226) — the running guide as a start page and topic pages.

`docs/running.md` is the start page. The topics listed in `docs/running/topics.toml` live on pages
of their own under `docs/running/` (`moved = true`). This script keeps what the start page generates:

- a "Where to find things" list of the moved pages (between `<!-- index:begin -->` and
  `<!-- index:end -->`) with a few pointers for when something is wrong, and
- for each moved section, its heading and every heading under it, in the original order, as a stub:
  the same heading line (so the same anchor) and one line, "Moved to [page](running/page.md#anchor).".
  GitHub can't send a link with a fragment to another file, so an old `running.md#anchor` link, in a
  forum post, a unit file or a release's notes, lands on the heading and is one click from the text.

To move a topic, set `moved = true` for its page in `topics.toml` and run this script: it takes the
sections out of `running.md` unchanged (only the links that now cross files are rewritten), starts
the page (title, one sentence, a link back) and writes the stubs. `--check` fails when a generated
part is out of date, when `topics.toml` names a heading that doesn't exist or gives one heading to
two pages, or when an anchor of `docs/running/legacy-anchors.txt` no longer resolves in `running.md`
(as text or as a stub), or when a stub region holds anything but stubs (text edited into a moved
section's old place is reported, with the page it belongs on, and never overwritten). That list is
frozen: an anchor is never removed, and a renamed heading leaves a stub (for a heading of a moved
page, an `[[alias]]` in `topics.toml` names its old text and its new one, and this script writes the stub).

Usage: python3 docs/index.py [--check | --freeze-anchors | --lossless <git revision>]
  (no option)       moves the topics marked `moved` and rewrites the generated parts
  --check           writes nothing; exits 1 and says what is wrong
  --freeze-anchors  adds the start page's current heading anchors to the frozen list (never removes)
  --lossless REV    compares with docs/running.md as it was in REV: the split must have lost nothing
"""
import os
import re
import subprocess
import sys


def python_problem(version=None):
    """What to tell someone whose Python is older than 3.11, which added tomllib (topics.toml), or None."""
    have = tuple((version or sys.version_info)[:2])
    return None if have >= (3, 11) else "docs/index.py needs Python 3.11 or newer (this is Python {}.{}): try python3.11 docs/index.py".format(*have)


if __name__ == "__main__" and python_problem():
    print(python_problem(), file=sys.stderr)
    sys.exit(2)

import tomllib  # noqa: E402  (after the check above, so an older Python gets a line, not a traceback)
from collections import Counter  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path.insert(0, os.path.join(ROOT, "site"))
import build  # noqa: E402  (the docs check's own heading and link scanner: one slugger for both)

START = "docs/running.md"
PAGES = "docs/running"
TOPICS = PAGES + "/topics.toml"
LEGACY = PAGES + "/legacy-anchors.txt"
BACK = "Back to [running.md](../running.md)."
MARK = re.compile(r"^<!-- (stubs|index):(begin|end)(?: (.+?))? -->$")
MOVED_LINE = re.compile(r"^Moved to \[.+\]\(.+\)\.$")
INDEX_INTRO = ("Some topics have a page of their own, listed here; the rest is on this page, below. "
               "The headings of a topic that moved stay on this page and point to its new place.")


# --- files and topics ---------------------------------------------------------------------------


def read(root, rel):
    """The file's text with LF line ends (a Windows checkout may have CRLF), or None."""
    path = os.path.join(root, *rel.split("/"))
    if not os.path.isfile(path):
        return None
    with open(path, encoding="utf-8", newline="") as f:
        return f.read().replace("\r\n", "\n")


def write(root, rel, text):
    path = os.path.join(root, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write(text)


def page_path(p):
    return "{}/{}.md".format(PAGES, p["file"])


def load_topics(root, errors):
    """topics.toml with its pages in order, or None (problems go to `errors`)."""
    text = read(root, TOPICS)
    if text is None:
        errors.append("{} is missing".format(TOPICS))
        return None
    try:
        data = tomllib.loads(text)
    except tomllib.TOMLDecodeError as e:
        errors.append("{}: {}".format(TOPICS, e))
        return None
    pages, names = [], set()
    for i, p in enumerate(data.get("page", []), 1):
        missing = [k for k in ("file", "title", "description", "order", "sections") if k not in p]
        if missing:
            errors.append("{}: page {} lacks {}".format(TOPICS, i, ", ".join(missing)))
        elif p["file"] in names:
            errors.append("{}: the page {} is listed twice".format(TOPICS, p["file"]))
        else:
            names.add(p["file"])
            p.setdefault("moved", False)
            pages.append(p)
    pages.sort(key=lambda p: (p["order"], p["file"]))
    aliases = []
    for i, a in enumerate(data.get("alias", []), 1):
        missing = [k for k in ("page", "old", "level", "new") if k not in a]
        if missing:
            errors.append("{}: alias {} lacks {}".format(TOPICS, i, ", ".join(missing)))
        else:
            aliases.append(a)
    return {"index": data.get("index", {}), "trouble": data.get("trouble", []), "pages": pages, "aliases": aliases}


# --- headings, sections and generated regions ---------------------------------------------------


def find_regions(lines, errors):
    """{"index" | "stubs:<H2 text>": (begin line, end line)}, the generated regions (0-based)."""
    found, opened = {}, None
    for i, line in enumerate(lines):
        m = MARK.match(line)
        if not m:
            continue
        kind, edge, name = m.groups()
        key = "index" if kind == "index" else "stubs:" + (name or "")
        if edge == "begin" and opened is None:
            opened = (key, i)
        elif edge == "end" and opened and opened[0] == key:
            if key in found:
                errors.append("{}: the region {} appears twice".format(START, key))
            found[key], opened = (opened[1], i), None
        else:
            errors.append("{}:{}: {} has no matching begin marker".format(START, i + 1, line))
    if opened:
        errors.append("{}:{}: the region {} is never closed".format(START, opened[1] + 1, opened[0]))
    return found


def h2_sections(lines, regions=None):
    """{H2 text: (first line, end)} for the sections written out in full (0-based, the end exclusive):
    a section runs to the next heading of level 1 or 2, the next generated region or the file's end."""
    regions = regions or {}
    inside = lambda i: any(b <= i <= e for b, e in regions.values())
    heads = [(n - 1, level, text) for n, level, text, _ in build.md_headings("\n".join(lines)) if not inside(n - 1)]
    marks = sorted(i for b, e in regions.values() for i in (b, e))
    limit = len(lines) - 1 if lines and lines[-1] == "" else len(lines)
    out = {}
    for k, (i, level, text) in enumerate(heads):
        if level == 2:
            ends = [limit] + [j for j, lv, _ in heads[k + 1:] if lv <= 2][:1] + [m for m in marks if m > i][:1]
            out.setdefault(text, (i, min(ends)))
    return out


def heads_between(lines, first, end):
    """(line index, level, text, anchor) of the headings on lines first..end-1."""
    return [(n - 1, level, text, anchor) for n, level, text, anchor in build.md_headings("\n".join(lines))
            if first <= n - 1 < end]


def stubs(p, lines, first, end):
    """The stub lines for the section of page `p` on lines first..end-1 of the page."""
    out = []
    for i, _, _, anchor in heads_between(lines, first, end):
        out += [lines[i], "Moved to [{}](running/{}.md#{}).".format(p["title"], p["file"], anchor), ""]
    return out[:-1]


def region_of(topics, p, s, regions):
    """The key of the stub region of the section `s` of page `p`: its own, or that of the heading it was renamed from."""
    old = [a["old"] for a in topics["aliases"] if a["page"] == p["file"] and a["new"] == s and a["level"] == 2]
    return next(("stubs:" + n for n in [s] + old if "stubs:" + n in regions), None)


def alias_stubs(topics, pages, errors):
    """{(page file, H2 section): [the stub lines of each alias that points into it]}. A heading of a moved page that was
    renamed keeps a stub for its old text, so that its old anchor, which links outside the repository use, still resolves."""
    out = {}
    for a in topics["aliases"]:
        who = "{}: the alias \"{}\"".format(TOPICS, a["old"])
        page = next((p for p in topics["pages"] if p["file"] == a["page"]), None)
        body = pages.get(a["page"]) if page and page["moved"] else None
        if page is None or not page["moved"]:
            errors.append("{} is for the page {}, which {}".format(who, a["page"], "is not in topics.toml" if page is None else "has not moved"))
        elif a["level"] not in range(2, 7):
            errors.append("{} has the level {} (a heading is level 2 to 6)".format(who, a["level"]))
        elif body is not None:
            psecs, heads = h2_sections(body), build.md_headings("\n".join(body))
            found = [(s, anchor) for s in page["sections"] if s in psecs
                     for _, _, text, anchor in heads_between(body, *psecs[s]) if text == a["new"]]
            if not found:
                errors.append("{} points to \"{}\", which is not a heading of {}".format(who, a["new"], page_path(page)))
            elif any(text == a["old"] for _, _, text, _ in heads):
                errors.append("{} is still a heading of {}".format(who, page_path(page)))
            else:
                s, anchor = found[0]
                out.setdefault((a["page"], s), []).extend(
                    ["", "#" * a["level"] + " " + a["old"], "Moved to [{}](running/{}.md#{}).".format(page["title"], page["file"], anchor)])
    return out


def text_in_stubs(p, lines, first, end):
    """The problem, or None, when the stub region on lines first..end-1 of the start page holds more than
    stubs (a heading, its "Moved to" line, blank lines): that text would be lost the next time the stubs are written."""
    loose = [(i + 1, l) for i, l in enumerate(lines[first:end], first)
             if l.strip() and not build.MD_HEADING.match(l) and not MOVED_LINE.match(l)]
    if not loose:
        return None
    shown = ["  {}: {}".format(n, l[:100]) for n, l in loose[:8]] + (["  and {} more".format(len(loose) - 8)] if len(loose) > 8 else [])
    return "\n".join(["{}:{}: this section moved to {}: make the change there; these lines are not part of a stub:".format(
        START, loose[0][0], page_path(p))] + shown)


# --- links that cross files ---------------------------------------------------------------------


def map_links(lines, fn):
    """The lines with every link destination outside code replaced by fn(destination)."""
    outside = {n - 1 for n, _ in build.md_lines("\n".join(lines))}
    out = []
    for i, line in enumerate(lines):
        if i in outside:
            masked = build.MD_CODE_SPAN.sub(lambda m: "x" * len(m.group()), line)
            spans = [m.span(1) for m in build.MD_LINK.finditer(masked)]
            ref = build.MD_REF_DEF.match(masked)
            for a, b in sorted(spans + ([ref.span(1)] if ref else []), reverse=True):
                angled = line[a:b].startswith("<") and line[a:b].endswith(">")
                new = fn(line[a + 1:b - 1] if angled else line[a:b])
                line = line[:a] + ("<" + new + ">" if angled else new) + line[b:]
        out.append(line)
    return out


def rewrite_for(page, where):
    """fn(destination) for text that moves from docs/running.md to the page `page` (in docs/running/):
    a link to a heading that lives elsewhere now names the file, a relative path gains `../`.
    `where` maps an anchor of the start page to (page file, or None for the start page; new anchor)."""
    def fn(dest):
        if not dest or re.match(r"^(?:[A-Za-z][A-Za-z0-9+.-]*:|/)", dest):
            return dest
        path, mark, frag = dest.partition("#")
        if path not in ("", "running.md", "./running.md"):
            return "../" + dest
        if frag not in where:
            return "../running.md" + mark + frag if path else dest
        there, anchor = where[frag]
        if there == page:
            return "#" + anchor
        return "../running.md#" + frag if there is None else "{}.md#{}".format(there, anchor)
    return fn


# --- the generated parts ------------------------------------------------------------------------


def generate(root):
    """(files, errors): the files that change, {path: text}, when the topics are applied: the start
    page (sections of a moved page that are still text on it are taken out, the stubs and the
    contents list rewritten) and each page that gets new sections. Nothing is written."""
    errors = []
    topics, running = load_topics(root, errors), read(root, START)
    if running is None:
        errors.append(START + " is missing")
    if topics is None or running is None:
        return {}, errors
    claims = {}
    for p in topics["pages"]:
        for s in p["sections"]:
            if s in claims:
                errors.append("{}: the section \"{}\" is on two pages, {} and {}".format(TOPICS, s, claims[s], p["file"]))
            claims.setdefault(s, p["file"])
    moved = [p for p in topics["pages"] if p["moved"]]

    lines = running.split("\n")
    regions = find_regions(lines, errors)
    keys = [(p, region_of(topics, p, s, regions)) for p in moved for s in p["sections"]]
    stray = [text_in_stubs(p, lines, regions[k][0] + 1, regions[k][1]) for p, k in keys if k]
    errors += [e for e in stray if e]       # the line numbers are those of the file, so this comes before anything moves
    secs = h2_sections(lines, regions)
    heads = build.md_headings(running)
    where = {anchor: (None, anchor) for _, _, _, anchor in heads}       # old anchor -> where it lives now
    old = {s: [a for n, _, _, a in heads if first <= n - 1 < end] for s, (first, end) in secs.items()}
    old.update({k[6:]: [a for n, _, _, a in heads if b <= n - 1 <= e] for k, (b, e) in regions.items() if k.startswith("stubs:")})

    # 1. Take the sections of the moved pages that are still text on the start page.
    pages, taken, text_of = {}, {}, {}      # page file -> its lines; page file -> sections taken; section -> its lines
    for p in moved:
        disk = read(root, page_path(p))
        pages[p["file"]] = disk.split("\n") if disk is not None else None
        for s in p["sections"]:
            if s in secs and disk is not None and s in h2_sections(disk.split("\n")):
                errors.append("{}: the section \"{}\" is on {} and on {}".format(TOPICS, s, START, page_path(p)))
            elif s in secs:
                taken.setdefault(p["file"], []).append(s)
    for s, (first, end) in sorted(((s, secs[s]) for ss in taken.values() for s in ss), key=lambda x: -x[1][0]):
        text_of[s] = lines[first:end]
        lines[first:end] = ["<!-- stubs:begin {} -->".format(s), "<!-- stubs:end {} -->".format(s), ""]
    for p in moved:
        if p["file"] in taken:
            body = pages[p["file"]] or ["# " + p["title"], "", p["description"].strip(), "", BACK, ""]
            pages[p["file"]] = body + [l for s in taken[p["file"]] for l in text_of[s]]
        elif pages[p["file"]] is None:
            errors.append("{} is missing: {} is marked moved and holds none of its sections".format(page_path(p), p["file"]))

    # 2. Where every old anchor lives now, then the links of the text that just moved.
    for p in moved:
        body = pages.get(p["file"])
        if body is not None:
            psecs = h2_sections(body)
            for s in p["sections"]:
                if s in psecs:
                    now = [a for _, _, _, a in heads_between(body, *psecs[s])]
                    where.update({a: (p["file"], n) for a, n in zip(old.get(s, now), now)})
    for p in moved:
        for s in taken.get(p["file"], []):
            body = pages[p["file"]]
            first, end = h2_sections(body)[s]
            body[first:end] = map_links(body[first:end], rewrite_for(p["file"], where))

    # 3. The stubs (the current headings, then those an alias keeps), then the contents list.
    extra = alias_stubs(topics, pages, errors)
    for p in moved:
        body = pages.get(p["file"])
        psecs = h2_sections(body) if body is not None else {}
        for s in p["sections"]:
            region = find_regions(lines, [])
            key = region_of(topics, p, s, region)
            if s not in psecs:
                errors.append("{}: the section \"{}\" is not on {}".format(TOPICS, s, page_path(p)))
            elif key is None:
                errors.append("{}: no stubs for \"{}\": a heading that was renamed needs an [[alias]] for its old text in {}".format(START, s, TOPICS))
            else:
                b, e = region[key]
                lines[b:e + 1] = (["<!-- stubs:begin {} -->".format(s)] + stubs(p, body, *psecs[s]) + extra.get((p["file"], s), [])
                                  + ["<!-- stubs:end {} -->".format(s)])
    for p in topics["pages"]:
        if not p["moved"]:
            errors += ["{}: the section \"{}\" is not a heading of {}".format(TOPICS, s, START) for s in p["sections"] if s not in secs]
    regions = find_regions(lines, [])
    if moved or "index" in regions:
        place = {}
        for _, _, text, anchor in heads_between(lines, 0, len(lines)):
            place.setdefault(text, (None, anchor))
        for p in moved:
            for _, _, text, anchor in build.md_headings("\n".join(pages.get(p["file"]) or [])):
                place[text] = (p["file"], anchor)
        block = index_block(topics, moved, place, errors)
        if "index" in regions:
            lines[regions["index"][0]:regions["index"][1] + 1] = block
        else:
            after = topics["index"].get("after", "Start")
            sections = h2_sections(lines, regions)
            if after in sections:
                lines[sections[after][1]:sections[after][1]] = block + [""]
            else:
                errors.append("{}: [index] after = \"{}\" is not a section of {}".format(TOPICS, after, START))
    files = {} if any(stray) else {START: "\n".join(lines)}     # not "out of date": regenerating it would lose that text
    for p in moved:
        if p["file"] in taken:
            files[page_path(p)] = "\n".join(pages[p["file"]]).rstrip("\n") + "\n"
    return files, errors


def index_block(topics, moved, place, errors):
    out = ["<!-- index:begin -->", "## " + topics["index"].get("heading", "Where to find things"), INDEX_INTRO, ""]
    out += ["- [{}](running/{}.md): {}".format(p["title"], p["file"], p["description"].strip()) for p in moved]
    pointers = []
    for t in topics["trouble"]:
        if t.get("heading") not in place or "text" not in t:
            errors.append("{}: the pointer \"{}\" names the heading \"{}\", which doesn't exist".format(
                TOPICS, t.get("text"), t.get("heading")))
            continue
        page, anchor = place[t["heading"]]
        pointers.append("- {}: [{}]({}#{})".format(t["text"], t["heading"], "running/{}.md".format(page) if page else "", anchor))
    return out + (["", "**In trouble?**"] + pointers if pointers else []) + ["<!-- index:end -->"]


# --- the commands -------------------------------------------------------------------------------


def frozen_anchors(root):
    text = read(root, LEGACY)
    return None if text is None else [l.strip() for l in text.split("\n") if l.strip() and not l.startswith("#")]


def check(root):
    """The problems with the generated parts, the topics and the frozen anchors."""
    files, errors = generate(root)
    errors += ["{} is out of date: run python3 docs/index.py and commit the result".format(path)
               for path, text in sorted(files.items()) if read(root, path) != text]
    frozen = frozen_anchors(root)
    if frozen is None:
        errors.append("{} is missing: run python3 docs/index.py --freeze-anchors".format(LEGACY))
    else:
        have = build.md_anchors(read(root, START) or "")
        errors += ["{}: the anchor #{} no longer resolves in {} (keep the heading, leave a stub, or for a heading of a topic page "
                   "add an [[alias]] for its old text to {})".format(LEGACY, a, START, TOPICS) for a in frozen if a not in have]
    for p in (load_topics(root, []) or {"pages": []})["pages"]:
        body = files.get(page_path(p)) or read(root, page_path(p))
        if p["moved"] and body is not None:
            slugs = [build.gh_anchor(build.md_plain(text)) for _, _, text, _ in build.md_headings(body)]
            if not body.startswith("# {}\n".format(p["title"])):
                errors.append("{} must start with the title \"{}\" (topics.toml)".format(page_path(p), p["title"]))
            elif slugs[0] in slugs[1:]:
                errors.append("{}: the title repeats a heading, so that heading's anchor would get a -1".format(page_path(p)))
    return errors


def update(root, say=lambda line: None):
    """Writes what generate() says (nothing at all when there is a problem); returns the problems."""
    files, errors = generate(root)
    for path, text in ({} if errors else files).items():
        if read(root, path) != text:
            write(root, path, text)
            say("wrote " + path)
    return errors


def freeze(root):
    """Adds the anchors of the start page's headings that the frozen list lacks; returns them."""
    frozen = frozen_anchors(root) or []
    new = [a for a in dict.fromkeys(a for _, _, _, a in build.md_headings(read(root, START))) if a not in frozen]
    if new or read(root, LEGACY) is None:
        write(root, LEGACY, "# Every heading anchor of docs/running.md, one per line. Frozen: links outside the repository use\n"
                            "# them, so an anchor is never removed and a renamed heading leaves a stub. docs/index.py checks it.\n"
                            + "".join(a + "\n" for a in frozen + new))
    return new


# Words changed on purpose after a move, as (the old text, the new text): the proof applies them to the old
# page first, so that it still says "nothing was lost" and every other difference is still found.
EDITED = [
    # A shell comment that said "below" for a section that is now on another page.
    ('TOKEN=tt_...   # create one under "API tokens" below', 'TOKEN=tt_...   # create one under "API tokens" in users-and-sign-in.md'),
]


def lossless(root, base):
    """Problems with the claim that the split lost nothing, compared with `base`, the text of the start page before it."""
    base = base.replace("\r\n", "\n")
    for was, now in EDITED:
        base = base.replace(was, now)
    errors, old = [], base.split("\n")
    pages = [(p, (read(root, page_path(p)) or "").split("\n")) for p in (load_topics(root, errors) or {"pages": []})["pages"] if p["moved"]]
    lines = (read(root, START) or "").split("\n")
    skip = {i for b, e in find_regions(lines, errors).values() for i in range(b, e + 1)}

    def prose(ls, skip=()):
        """The lines that carry text (not blank, not a heading), with link targets masked."""
        heads = {n - 1 for n, *_ in build.md_headings("\n".join(ls))}
        return [l for i, l in enumerate(map_links(ls, lambda d: "()")) if i not in heads and i not in skip and l.strip()]

    now, secs = prose(lines, skip), h2_sections(old)
    for p, body in pages:
        if BACK not in body:
            errors.append("{} has no \"{}\" line".format(page_path(p), BACK))
            continue
        after = body[body.index(BACK) + 1:]
        now += prose(after)
        want = [l for s in p["sections"] if s in secs for l in old[secs[s][0]:secs[s][1]]]
        strip = lambda ls: "\n".join(map_links(ls, lambda d: "()")).strip("\n")
        if len(p["sections"]) != sum(s in secs for s in p["sections"]) or strip(want) != strip(after):
            errors.append("{} doesn't hold its sections' text as it was".format(page_path(p)))
    a, b = Counter(prose(old)), Counter(now)
    if a != b:
        errors.append("lines differ: {} only before (for example: {}), {} only now (for example: {})".format(
            sum((a - b).values()), next(iter(a - b), ""), sum((b - a).values()), next(iter(b - a), "")))
    lost = sorted(build.md_anchors(base) - build.md_anchors("\n".join(lines)))
    if lost:
        errors.append("headings of the old page that {} lost: {}".format(START, ", ".join(lost)))
    return errors


def main(argv, root=ROOT):
    if "--freeze-anchors" in argv:
        print("{} anchors added to {}".format(len(freeze(root)), LEGACY))
        return 0
    if "--lossless" in argv:
        rev = argv[argv.index("--lossless") + 1]
        got = subprocess.run(["git", "show", "{}:{}".format(rev, START)], cwd=root, capture_output=True, text=True, encoding="utf-8")
        errors = [got.stderr.strip()] if got.returncode else lossless(root, got.stdout)
        edited = sum(was in got.stdout.replace("\r\n", "\n") for was, _ in EDITED)
        print("\n".join("error: " + e for e in errors) if errors else "lossless OK: nothing of {} at {} was lost{}".format(
            START, rev, " (apart from {} line(s) changed on purpose: EDITED in docs/index.py)".format(edited) if edited else ""))
        return 1 if errors else 0
    errors = check(root) if "--check" in argv else update(root, print)
    for e in errors:
        print("error: " + e, file=sys.stderr)
    if "--check" in argv and not errors:
        print("docs index OK")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
