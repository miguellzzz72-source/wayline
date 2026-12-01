#!/usr/bin/env python3
"""REQ: DOC-006 (ADR-226) — tests for docs/index.py: the running guide's contents list, the stubs
that keep every old heading, the frozen list of anchors, and the proof that a move loses nothing.

Each case builds a small repository layout in a temporary folder. Standard library only; the
tests need Python 3.11 (docs/index.py reads topics.toml with tomllib).

Usage: python3 site/build.py --selftest   (or: python3 site/test_docs_index.py)
"""
import contextlib
import importlib.util
import io
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import build  # noqa: E402

SPEC = importlib.util.spec_from_file_location("docs_index", os.path.join(HERE, "..", "docs", "index.py"))
index = importlib.util.module_from_spec(SPEC)
try:
    SPEC.loader.exec_module(index)
except ModuleNotFoundError as e:   # tomllib, before Python 3.11 (CI has newer); anything else is a failure
    if e.name != "tomllib":
        raise
    index = None

RUNNING = """# Running

> Status note.

## Start
Start text with [Alerts](#alerts), [pods](#pods) and [the gate](v1-gate.md#top).

## Container image
Image text.

## Monitoring
Monitoring text: back at [Start](#start), [the image](#container-image), [alerts](#alerts), [pods](#pods).
See [the gate](v1-gate.md), ![shot](images/x.png), [an outside page](https://example.org/a#b) and `[code](#start)`.
```sh
## not a heading
[fenced](#start)
```

### Traffic map
Map text.

## Alerts
Alerts text with [the traffic map](#traffic-map).
[ref]: images/y.png

## Kubernetes (Helm)
Helm text with [alerts](#alerts).

### Pods
Pods text.

## Stop
Stop text.
"""

TOPICS = """[index]
after = "Start"

[[trouble]]
text = "Stopping"
heading = "Stop"

[[page]]
file = "monitoring"
title = "Monitoring and alerts"
description = "Dashboards and alerts."
order = 2
moved = true
sections = ["Monitoring", "Alerts"]

[[page]]
file = "kubernetes"
title = "Running on Kubernetes"
description = "The chart."
order = 1
moved = false
sections = ["Kubernetes (Helm)"]
"""


@unittest.skipIf(index is None, "docs/index.py needs Python 3.11 (tomllib)")
class DocsIndex(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.mkdtemp(prefix="docs-index-")
        self.write("docs/running.md", RUNNING)
        self.write("docs/v1-gate.md", "# Gate\n\n## Top\n")
        self.write("docs/running/topics.toml", TOPICS)
        self.write("docs/running/legacy-anchors.txt", "")
        self.assertEqual(index.freeze(self.root), [a for _, _, _, a in build.md_headings(RUNNING)])

    def tearDown(self):
        shutil.rmtree(self.root, ignore_errors=True)

    def write(self, rel, text):
        path = os.path.join(self.root, *rel.split("/"))
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8", newline="") as f:
            f.write(text)

    def read(self, rel):
        with open(os.path.join(self.root, *rel.split("/")), encoding="utf-8", newline="") as f:
            return f.read()

    def moved(self):
        """The fixture after `python3 docs/index.py`."""
        self.assertEqual(index.update(self.root), [])
        return self.read("docs/running.md"), self.read("docs/running/monitoring.md")

    def topics(self, old, new):
        self.assertIn(old, TOPICS)
        self.write("docs/running/topics.toml", TOPICS.replace(old, new))

    # --- a topic moves -------------------------------------------------------------------

    def test_doc_006_a_clean_tree_passes_and_generation_is_idempotent(self):
        self.moved()
        self.assertEqual(index.check(self.root), [])
        before = {p: self.read(p) for p in ("docs/running.md", "docs/running/monitoring.md")}
        self.assertEqual(index.update(self.root), [])
        self.assertEqual({p: self.read(p) for p in before}, before)

    def test_doc_006_a_a_page_marked_moved_gets_its_sections_unchanged(self):
        _, page = self.moved()
        head = "# Monitoring and alerts\n\nDashboards and alerts.\n\nBack to [running.md](../running.md).\n\n"
        self.assertTrue(page.startswith(head + "## Monitoring\n"))
        lines = RUNNING.split("\n")
        want = "\n".join(lines[lines.index("## Monitoring"):lines.index("## Kubernetes (Helm)")])
        # The two sections, line for line, except for the links that now cross files.
        for was, now in [
            ("[Start](#start), [the image](#container-image), [alerts](#alerts), [pods](#pods)",
             "[Start](../running.md#start), [the image](../running.md#container-image), [alerts](#alerts), [pods](../running.md#pods)"),
            ("[the gate](v1-gate.md), ![shot](images/x.png)", "[the gate](../v1-gate.md), ![shot](../images/x.png)"),
            ("[ref]: images/y.png", "[ref]: ../images/y.png"),
        ]:
            self.assertIn(was, want)
            want = want.replace(was, now)
        self.assertEqual(page[len(head):].rstrip("\n"), want.rstrip("\n"))
        self.assertTrue(page.endswith("\n") and not page.endswith("\n\n"))

    def test_doc_006_a_the_stub_keeps_the_heading_line_and_its_nesting(self):
        running, _ = self.moved()
        self.assertIn(
            "<!-- stubs:begin Monitoring -->\n## Monitoring\nMoved to [Monitoring and alerts](running/monitoring.md#monitoring).\n\n"
            "### Traffic map\nMoved to [Monitoring and alerts](running/monitoring.md#traffic-map).\n<!-- stubs:end Monitoring -->\n",
            running)
        self.assertIn("## Alerts\nMoved to [Monitoring and alerts](running/monitoring.md#alerts).\n", running)
        # The stubs have the same anchors as the headings they replace; the text is gone from the start page.
        self.assertTrue(build.md_anchors(running) >= build.md_anchors(RUNNING))
        self.assertNotIn("Map text.", running)
        self.assertNotIn("not a heading", running)
        # What did not move stays.
        self.assertIn("## Container image\nImage text.\n", running)
        self.assertIn("## Kubernetes (Helm)\nHelm text with [alerts](#alerts).\n", running)

    def test_doc_006_a_links_that_cross_files_are_rewritten_and_nothing_else(self):
        _, page = self.moved()
        self.assertIn("Monitoring text: back at [Start](../running.md#start), [the image](../running.md#container-image), "
                      "[alerts](#alerts), [pods](../running.md#pods).", page)
        self.assertIn("See [the gate](../v1-gate.md), ![shot](../images/x.png), [an outside page](https://example.org/a#b) "
                      "and `[code](#start)`.", page)          # a code span is not a link
        self.assertIn("[fenced](#start)\n", page)             # nor is fenced text
        self.assertIn("Alerts text with [the traffic map](#traffic-map).\n[ref]: ../images/y.png\n", page)
        # Text that stays keeps its links: the stub holds the anchor.
        running = self.read("docs/running.md")
        self.assertIn("Start text with [Alerts](#alerts), [pods](#pods) and [the gate](v1-gate.md#top).", running)

    def test_doc_006_a_a_link_to_a_section_on_another_moved_page_names_that_page(self):
        self.topics('order = 1\nmoved = false', 'order = 1\nmoved = true')
        self.assertEqual(index.update(self.root), [])
        self.assertIn("[alerts](#alerts), [pods](kubernetes.md#pods).", self.read("docs/running/monitoring.md"))
        self.assertIn("Helm text with [alerts](monitoring.md#alerts).\n", self.read("docs/running/kubernetes.md"))
        self.assertEqual(index.check(self.root), [])
        self.assertEqual(build.docs_link_errors(self.root, []), [])

    def test_doc_006_a_the_contents_list_names_the_moved_pages_and_the_pointers(self):
        running, _ = self.moved()
        self.assertIn(
            "<!-- index:begin -->\n## Where to find things\n" + index.INDEX_INTRO + "\n\n"
            "- [Monitoring and alerts](running/monitoring.md): Dashboards and alerts.\n\n"
            "**In trouble?**\n- Stopping: [Stop](#stop)\n<!-- index:end -->\n\n## Container image", running)
        self.assertNotIn("Running on Kubernetes", running)     # a page that has not moved is not listed

    def test_doc_006_a_a_pointer_follows_its_heading_to_the_page_it_moved_to(self):
        self.topics('heading = "Stop"', 'heading = "Alerts"')
        running, _ = self.moved()
        self.assertIn("- Stopping: [Alerts](running/monitoring.md#alerts)\n", running)

    def test_doc_006_a_a_move_changes_no_text_and_loses_no_heading(self):
        self.moved()
        self.assertEqual(index.lossless(self.root, RUNNING), [])
        # A line dropped from the page, or a line changed, is found.
        page = self.read("docs/running/monitoring.md")
        self.write("docs/running/monitoring.md", page.replace("Map text.\n", ""))
        self.assertTrue(any("lines differ" in e for e in index.lossless(self.root, RUNNING)))
        self.write("docs/running/monitoring.md", page.replace("Map text.", "Map text, changed."))
        self.assertTrue(any("doesn't hold its sections' text" in e for e in index.lossless(self.root, RUNNING)))
        self.write("docs/running/monitoring.md", page)
        # A stub that lost its heading is found.
        running = self.read("docs/running.md")
        self.write("docs/running.md", running.replace("### Traffic map\nMoved to [Monitoring and alerts](running/monitoring.md#traffic-map).\n", ""))
        self.assertTrue(any("headings of the old page" in e and "traffic-map" in e for e in index.lossless(self.root, RUNNING)))

    def test_doc_006_a_a_sentence_changed_on_purpose_after_the_move_is_declared(self):
        self.moved()
        page = self.read("docs/running/monitoring.md")
        self.write("docs/running/monitoring.md", page.replace("Map text.", "Map text, and more."))
        self.assertTrue(any("doesn't hold its sections' text" in e for e in index.lossless(self.root, RUNNING)))
        with mock.patch.object(index, "EDITED", [("Map text.", "Map text, and more.")]):
            self.assertEqual(index.lossless(self.root, RUNNING), [])
            self.write("docs/running/monitoring.md", page.replace("Map text.", "Map text, and less."))
            self.assertTrue(any("doesn't hold its sections' text" in e for e in index.lossless(self.root, RUNNING)))

    # --- what --check finds ----------------------------------------------------------------

    def test_doc_006_c_a_stale_stub_is_found(self):
        self.moved()
        running = self.read("docs/running.md")
        self.write("docs/running.md", running.replace("running/monitoring.md#alerts", "running/monitoring.md#alert"))
        errors = index.check(self.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("docs/running.md is out of date", errors[0])

    def test_doc_006_c_a_stale_contents_list_is_found(self):
        self.moved()
        self.topics('description = "Dashboards and alerts."', 'description = "Everything about monitoring."')
        errors = index.check(self.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("docs/running.md is out of date", errors[0])

    def test_doc_006_c_a_heading_added_to_a_page_needs_a_stub(self):
        self.moved()
        page = self.read("docs/running/monitoring.md")
        self.write("docs/running/monitoring.md", page.rstrip("\n") + "\n\n### Newest\nText.\n")
        errors = index.check(self.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("docs/running.md is out of date", errors[0])
        self.assertEqual(index.update(self.root), [])
        self.assertIn("### Newest\nMoved to [Monitoring and alerts](running/monitoring.md#newest).", self.read("docs/running.md"))
        self.assertEqual(index.check(self.root), [])

    def test_doc_006_c_a_section_that_is_marked_moved_but_not_moved_is_found(self):
        errors = index.check(self.root)
        self.assertEqual(len(errors), 2, errors)
        self.assertIn("docs/running.md is out of date", errors[0])
        self.assertIn("docs/running/monitoring.md is out of date", errors[1])

    def test_doc_006_c_a_heading_that_does_not_exist_is_found(self):
        self.moved()
        self.topics('sections = ["Kubernetes (Helm)"]', 'sections = ["Kubernetes (Helm)", "Nope"]')
        errors = index.check(self.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("the section \"Nope\" is not a heading of docs/running.md", errors[0])
        # On a page that moved, the heading is looked for on that page.
        self.topics('sections = ["Monitoring", "Alerts"]', 'sections = ["Monitoring", "Alerts", "Nope"]')
        errors = index.check(self.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("the section \"Nope\" is not on docs/running/monitoring.md", errors[0])

    def test_doc_006_c_a_pointer_to_a_heading_that_does_not_exist_is_found(self):
        self.moved()
        self.topics('heading = "Stop"', 'heading = "Nowhere"')
        errors = index.check(self.root)
        self.assertIn("the pointer \"Stopping\" names the heading \"Nowhere\"", errors[0])
        self.assertEqual(len(errors), 2, errors)               # (and the list is stale: it lacks that pointer)
        before = self.read("docs/running.md")
        self.assertNotEqual(index.update(self.root), [])
        self.assertEqual(self.read("docs/running.md"), before)  # nothing is written while there is a problem

    def test_doc_006_c_a_heading_on_two_pages_is_found(self):
        self.topics('sections = ["Kubernetes (Helm)"]', 'sections = ["Kubernetes (Helm)", "Alerts"]')
        errors = index.check(self.root)
        self.assertTrue(any("the section \"Alerts\" is on two pages" in e for e in errors), errors)
        self.assertNotEqual(index.update(self.root), [])       # and nothing is moved while it is
        self.assertEqual(self.read("docs/running.md"), RUNNING)
        self.assertFalse(os.path.exists(os.path.join(self.root, "docs", "running", "monitoring.md")))

    def test_doc_006_c_a_section_on_the_start_page_and_on_its_page_is_found(self):
        self.moved()
        self.write("docs/running.md", RUNNING)         # the text is back on the start page, and still on its page
        errors = index.check(self.root)
        self.assertTrue(any("the section \"Monitoring\" is on docs/running.md and on docs/running/monitoring.md" in e
                            for e in errors), errors)
        self.assertTrue(any("the section \"Alerts\" is on docs/running.md and on docs/running/monitoring.md" in e
                            for e in errors), errors)

    def test_doc_006_c_a_legacy_anchor_that_stops_resolving_is_found(self):
        running, _ = self.moved()
        self.assertEqual(index.check(self.root), [])
        for gone in ("## Container image\nImage text.\n",
                     "### Traffic map\nMoved to [Monitoring and alerts](running/monitoring.md#traffic-map).\n"):
            self.assertIn(gone, running)
            self.write("docs/running.md", running.replace(gone, ""))
            errors = [e for e in index.check(self.root) if "no longer resolves" in e]
            self.assertEqual(len(errors), 1, errors)
            self.assertIn("legacy-anchors.txt", errors[0])
        # A heading renamed without leaving a stub is the same problem.
        self.write("docs/running.md", running.replace("## Container image", "## The image"))
        self.assertTrue(any("#container-image no longer resolves" in e for e in index.check(self.root)))

    def test_doc_006_c_a_missing_list_of_anchors_is_found(self):
        self.moved()
        os.remove(os.path.join(self.root, "docs", "running", "legacy-anchors.txt"))
        errors = index.check(self.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("--freeze-anchors", errors[0])

    def test_doc_006_c_a_page_title_that_repeats_a_heading_is_found(self):
        self.topics('title = "Monitoring and alerts"', 'title = "Monitoring"')
        self.assertEqual(index.update(self.root), [])
        errors = index.check(self.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("the title repeats a heading", errors[0])

    def test_doc_006_c_planned_pages_generate_nothing(self):
        self.topics('order = 2\nmoved = true', 'order = 2\nmoved = false')
        self.assertEqual(index.check(self.root), [])
        self.assertEqual(index.update(self.root), [])
        self.assertEqual(self.read("docs/running.md"), RUNNING)
        self.assertFalse(os.path.exists(os.path.join(self.root, "docs", "running", "monitoring.md")))

    # --- text where only stubs belong ----------------------------------------------------------

    def text_in_a_region(self, text="My extra paragraph about alerts.\n", where="Alerts"):
        """The fixture after a move, with `text` inside the stub region of `where` (a merge can leave it there)."""
        running, _ = self.moved()
        anchor = where.lower()
        stub = "## {}\nMoved to [Monitoring and alerts](running/monitoring.md#{}).\n".format(where, anchor)
        self.assertIn(stub, running)
        self.write("docs/running.md", running.replace(stub, stub + "\n" + text, 1))
        return self.read("docs/running.md")

    def test_doc_006_c_text_in_a_stub_region_is_reported_with_its_line_and_page(self):
        running = self.text_in_a_region()
        line = running.split("\n").index("My extra paragraph about alerts.") + 1
        errors = index.check(self.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("docs/running.md:{}:".format(line), errors[0])
        self.assertIn("this section moved to docs/running/monitoring.md: make the change there", errors[0])
        self.assertIn("{}: My extra paragraph about alerts.".format(line), errors[0])
        # A second region, on the same page, is named by its own lines.
        stub = "## Monitoring\nMoved to [Monitoring and alerts](running/monitoring.md#monitoring).\n"
        self.write("docs/running.md", running.replace(stub, stub + "And a line here.\n", 1))
        self.assertEqual(len([e for e in index.check(self.root) if "make the change there" in e]), 2)

    def test_doc_006_c_an_update_does_not_overwrite_text_in_a_stub_region(self):
        self.text_in_a_region()
        before = {p: self.read(p) for p in ("docs/running.md", "docs/running/monitoring.md")}
        errors = index.update(self.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("make the change there", errors[0])
        self.assertEqual({p: self.read(p) for p in before}, before)
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            self.assertEqual(index.main([], self.root), 1)
            self.assertEqual(index.main(["--check"], self.root), 1)
        self.assertEqual(out.getvalue(), "")                     # nothing written, nothing "OK"
        self.assertIn("My extra paragraph about alerts.", err.getvalue())
        self.assertEqual({p: self.read(p) for p in before}, before)

    def test_doc_006_c_text_outside_the_stub_regions_is_left_alone(self):
        running, _ = self.moved()
        end = "<!-- stubs:end Monitoring -->\n"
        last = "<!-- stubs:end Alerts -->\n"
        self.assertIn(end, running)
        self.write("docs/running.md", running.replace(end, end + "\nBetween two regions.\n").replace(last, last + "\nAfter the last.\n"))
        self.assertEqual(index.check(self.root), [])
        self.assertEqual(index.update(self.root), [])
        self.assertIn("Between two regions.\n", self.read("docs/running.md"))
        self.assertIn("After the last.\n", self.read("docs/running.md"))

    # --- a heading of a moved page is renamed --------------------------------------------------

    def renamed(self, level, old, new, alias=True):
        """The fixture after a move, with the heading `old` of the page renamed `new` (and, for a section, in topics.toml)."""
        self.moved()
        page = self.read("docs/running/monitoring.md")
        self.assertIn("#" * level + " " + old + "\n", page)
        self.write("docs/running/monitoring.md", page.replace("#" * level + " " + old + "\n", "#" * level + " " + new + "\n"))
        if level == 2:
            self.topics('sections = ["Monitoring", "Alerts"]', 'sections = ["Monitoring", "{}"]'.format(new))
        if alias:
            self.alias(level, old, new)

    def alias(self, level, old, new, page="monitoring"):
        entry = '\n[[alias]]\npage = "{}"\nlevel = {}\nold = "{}"\nnew = "{}"\n'.format(page, level, old, new)
        self.write("docs/running/topics.toml", self.read("docs/running/topics.toml") + entry)

    def test_doc_006_c_an_alias_keeps_the_old_anchor_of_a_renamed_heading(self):
        self.renamed(3, "Traffic map", "Traffic map and legend")
        self.assertEqual(index.update(self.root), [])
        running = self.read("docs/running.md")
        self.assertIn("### Traffic map and legend\nMoved to [Monitoring and alerts](running/monitoring.md#traffic-map-and-legend).\n\n"
                      "### Traffic map\nMoved to [Monitoring and alerts](running/monitoring.md#traffic-map-and-legend).\n"
                      "<!-- stubs:end Monitoring -->\n", running)
        self.assertEqual(index.check(self.root), [])            # the frozen anchor resolves, through the alias
        before = {p: self.read(p) for p in ("docs/running.md", "docs/running/monitoring.md")}
        self.assertEqual(index.update(self.root), [])
        self.assertEqual({p: self.read(p) for p in before}, before)

    def test_doc_006_c_an_alias_keeps_the_stub_region_of_a_renamed_section(self):
        self.renamed(2, "Alerts", "Alerts and alarms")
        self.assertEqual(index.update(self.root), [])
        running = self.read("docs/running.md")
        self.assertIn("<!-- stubs:begin Alerts and alarms -->\n## Alerts and alarms\n"
                      "Moved to [Monitoring and alerts](running/monitoring.md#alerts-and-alarms).\n\n## Alerts\n"
                      "Moved to [Monitoring and alerts](running/monitoring.md#alerts-and-alarms).\n<!-- stubs:end Alerts and alarms -->\n", running)
        self.assertNotIn("stubs:begin Alerts -->", running)
        self.assertEqual(index.check(self.root), [])
        before = self.read("docs/running.md")
        self.assertEqual(index.update(self.root), [])
        self.assertEqual(self.read("docs/running.md"), before)

    def test_doc_006_c_a_renamed_heading_without_an_alias_says_what_to_add(self):
        self.renamed(3, "Traffic map", "Traffic map and legend", alias=False)
        self.assertEqual(index.update(self.root), [])           # the stub follows the heading, so the old anchor is gone
        errors = index.check(self.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("#traffic-map no longer resolves", errors[0])
        self.assertIn("[[alias]]", errors[0])
        self.renamed(2, "Alerts", "Alerts and alarms", alias=False)
        errors = index.update(self.root)
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("no stubs for \"Alerts and alarms\"", errors[0])
        self.assertIn("[[alias]]", errors[0])
        self.assertNotIn("restore", errors[0])

    def test_doc_006_c_an_alias_that_points_nowhere_is_found(self):
        self.moved()
        for entry, want in [
            ((3, "Gone", "Nope"), "the alias \"Gone\" points to \"Nope\", which is not a heading of docs/running/monitoring.md"),
            ((3, "Traffic map", "Alerts"), "the alias \"Traffic map\" is still a heading of docs/running/monitoring.md"),
            ((3, "Gone", "Alerts", "kubernetes"), "the alias \"Gone\" is for the page kubernetes, which has not moved"),
            ((3, "Gone", "Alerts", "nowhere"), "the alias \"Gone\" is for the page nowhere, which is not in topics.toml"),
            ((9, "Gone", "Alerts"), "the alias \"Gone\" has the level 9"),
        ]:
            self.write("docs/running/topics.toml", TOPICS)
            self.alias(*entry)
            errors = index.check(self.root)
            self.assertTrue(any(want in e for e in errors), (want, errors))
            before = self.read("docs/running.md")
            self.assertNotEqual(index.update(self.root), [])
            self.assertEqual(self.read("docs/running.md"), before)
        self.write("docs/running/topics.toml", TOPICS + '\n[[alias]]\nold = "Gone"\n')
        self.assertTrue(any("alias 1 lacks page, level, new" in e for e in index.check(self.root)))

    # --- line ends ---------------------------------------------------------------------------------

    def test_doc_006_c_files_with_crlf_line_ends_pass_and_are_written_with_lf(self):
        self.moved()
        paths = ("docs/running.md", "docs/running/monitoring.md", "docs/running/topics.toml", "docs/running/legacy-anchors.txt")
        for rel in paths:
            self.write(rel, self.read(rel).replace("\n", "\r\n"))
        self.assertEqual(index.check(self.root), [])
        self.assertEqual(build.docs_link_errors(self.root, []), [])         # the docs check reads them the same way
        self.assertEqual(index.lossless(self.root, RUNNING.replace("\n", "\r\n")), [])
        before = {p: self.read(p) for p in paths}
        self.assertEqual(index.update(self.root), [])
        self.assertEqual({p: self.read(p) for p in paths}, before)         # nothing to write, so nothing is touched
        # What does get written has LF line ends, whatever the files had.
        page = self.read("docs/running/monitoring.md")
        self.write("docs/running/monitoring.md", page.rstrip("\r\n") + "\r\n\r\n### Newest\r\nText.\r\n")
        self.assertEqual(index.update(self.root), [])
        self.assertIn("### Newest\nMoved to [Monitoring and alerts](running/monitoring.md#newest).", self.read("docs/running.md"))
        self.assertNotIn("\r", self.read("docs/running.md"))
        self.assertEqual(index.check(self.root), [])

    # --- the frozen list -----------------------------------------------------------------------

    def test_doc_006_c_freezing_adds_new_anchors_and_never_removes(self):
        before = index.frozen_anchors(self.root)
        self.assertIn("container-image", before)
        self.write("docs/running.md", RUNNING.replace("## Container image", "## The image") + "\n## Added\n")
        self.assertEqual(index.freeze(self.root), ["the-image", "added"])
        after = index.frozen_anchors(self.root)
        self.assertEqual(after, before + ["the-image", "added"])
        self.assertEqual(index.freeze(self.root), [])           # nothing new: nothing changes
        self.assertIn("container-image", index.frozen_anchors(self.root))
        self.assertTrue(any("#container-image no longer resolves" in e for e in index.check(self.root)))

    def test_doc_006_c_the_checker_understands_the_new_layout_in_the_fixture(self):
        self.moved()
        warnings = []
        self.write("docs/help/topics.json", '{"topics": [{"id": "a", "docs": "monitoring#alerts"}, {"id": "b", "docs": "stop"}]}\n')
        self.assertEqual(build.docs_link_errors(self.root, warnings), [])
        self.assertEqual(warnings, [])


class DocsIndexPython(unittest.TestCase):
    """docs/index.py reads topics.toml with tomllib, which Python 3.11 added: an older Python gets one line, not a traceback."""
    SCRIPT = os.path.join(HERE, "..", "docs", "index.py")

    @unittest.skipIf(index is None, "docs/index.py needs Python 3.11 (tomllib)")
    def test_doc_006_c_the_message_names_the_python_it_needs(self):
        self.assertIsNone(index.python_problem((3, 11, 0)))
        self.assertIsNone(index.python_problem((3, 12, 3, "final", 0)))
        self.assertIsNone(index.python_problem())               # this interpreter runs the tests
        message = index.python_problem((3, 10, 12, "final", 0))
        self.assertIn("Python 3.11 or newer", message)
        self.assertIn("this is Python 3.10", message)
        self.assertNotIn("\n", message)

    def test_doc_006_c_an_old_python_gets_one_line_and_exit_code_2(self):
        code = "import runpy, sys; sys.version_info = (3, 10, 12, 'final', 0); runpy.run_path(sys.argv[1], run_name='__main__')"
        got = subprocess.run([sys.executable, "-c", code, self.SCRIPT, "--check"], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             universal_newlines=True)
        self.assertEqual(got.returncode, 2, got.stderr)
        self.assertEqual(got.stdout, "")
        self.assertEqual(got.stderr.count("\n"), 1, got.stderr)
        self.assertIn("needs Python 3.11 or newer", got.stderr)
        self.assertNotIn("Traceback", got.stderr)


if __name__ == "__main__":
    unittest.main()
