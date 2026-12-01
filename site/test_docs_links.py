#!/usr/bin/env python3
"""REQ: DOC-006, DOC-005 — tests for the docs link, anchor and size check in site/build.py.

Each case builds a small repository layout in a temporary folder and runs
`build.docs_link_errors(root, warnings)` on it. Standard library only.

Usage: python3 site/build.py --selftest   (or: python3 site/test_docs_links.py)
"""
import os
import shutil
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import build  # noqa: E402

GH = "https://github.com/miguellzzz72-source/wayline/blob/main/"

RUNNING = (
    "# Running\n"            # 1
    "\n"                     # 2
    "## Start\n"             # 3
    "\n"                     # 4
    "## Clusters\n"          # 5
    "\n"                     # 6
    "See [start](#start) and [the guide](guide.md#setup).\n"  # 7
)
GUIDE = "# Guide\n\n## Setup\n"
TOPICS = '{"topics": [\n  {"id": "t1", "docs": "clusters"},\n  {"id": "t2"}\n]}\n'


class DocsLinks(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.mkdtemp(prefix="docs-links-")
        self.write("docs/running.md", RUNNING)
        self.write("docs/guide.md", GUIDE)
        self.write("docs/help/topics.json", TOPICS)
        self.write("site/page.html", '<a href="{}docs/running.md#clusters">Docs</a>\n'.format(GH))
        self.write("README.md", "See [start](docs/running.md#start).\n")
        self.write("CONTRIBUTING.md", "See [setup](docs/guide.md#setup).\n")
        self.write("deploy/compose/README.md", "See [clusters](../../docs/running.md#clusters).\n")
        self.write("deploy/helm/NOTES.txt", "More: docs/running.md#start\n")
        self.write("ui/src/App.svelte", '<a href="{}docs/running.md#start">x</a>\n'.format(GH))

    def tearDown(self):
        shutil.rmtree(self.root, ignore_errors=True)

    def write(self, rel, text):
        path = os.path.join(self.root, *rel.split("/"))
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)

    def append(self, rel, text):
        with open(os.path.join(self.root, *rel.split("/")), "a", encoding="utf-8") as f:
            f.write(text)

    def check(self):
        warnings = []
        errors = build.docs_link_errors(self.root, warnings)
        return errors, warnings

    def assertError(self, errors, *parts):
        """Exactly one error, and it says each of `parts` (file and line, the link, what is missing)."""
        self.assertEqual(len(errors), 1, errors)
        for p in parts:
            self.assertIn(p, errors[0])

    # --- a clean tree -----------------------------------------------------------------

    def test_doc_006_a_clean_tree_has_no_errors_and_no_warnings(self):
        self.assertEqual(self.check(), ([], []))

    # --- (a) links inside docs/**/*.md ---------------------------------------------------

    def test_doc_006_a_broken_in_page_link(self):
        self.append("docs/running.md", "Back to [nowhere](#nope).\n")  # line 8
        errors, _ = self.check()
        self.assertError(errors, "docs/running.md:8", "#nope", "no matching heading")

    def test_doc_006_a_broken_cross_file_anchor(self):
        self.append("docs/running.md", "Read [it](guide.md#missing).\n")
        errors, _ = self.check()
        self.assertError(errors, "docs/running.md:8", "guide.md#missing", "docs/guide.md")

    def test_doc_006_a_cross_file_link_to_a_missing_page(self):
        self.append("docs/running.md", "Read [it](gone.md#setup) or [that](gone2.md).\n")
        errors, _ = self.check()
        self.assertEqual(len(errors), 2, errors)
        self.assertIn("docs/gone.md", errors[0])
        self.assertIn("does not exist", errors[0])
        self.assertIn("docs/gone2.md", errors[1])

    def test_doc_006_a_a_suggestion_names_the_nearest_heading(self):
        self.append("docs/running.md", "Read [it](#clusterz).\n")
        errors, _ = self.check()
        self.assertError(errors, "#clusterz", "#clusters")

    def test_doc_006_a_duplicate_headings_get_numbered_anchors(self):
        self.write("docs/running.md", "# Running\n\n## Start\n\n## Clusters\n\n## Same\n\n## Same\n\n## Same\n\n"
                   "[a](#same) [b](#same-1) [c](#same-2)\n")
        self.assertEqual(self.check(), ([], []))
        self.append("docs/running.md", "[d](#same-3)\n")
        errors, _ = self.check()
        self.assertError(errors, "#same-3")

    def test_doc_006_a_anchors_follow_githubs_rules(self):
        self.write("docs/running.md", "\n".join([
            "# Running",
            "## Start",
            "## Clusters",
            "## Setting `loop_tag` in a cluster",
            "## Why was it blocked? (explain)",
            "## Names from your router (UniFi, OPNsense, MikroTik, FRITZ!Box)",
            "## Trying a [list](guide.md) **first**: shadow mode",
            "## Closing marks ##",
            "## <b>Tags</b> and `<name>` placeholders",
            "## Encrypted DNS (DoT, DoH & DoQ)",
            "",
            "[1](#setting-loop_tag-in-a-cluster) [2](#why-was-it-blocked-explain)",
            "[3](#names-from-your-router-unifi-opnsense-mikrotik-fritzbox)",
            "[4](#trying-a-list-first-shadow-mode) [5](#closing-marks)",
            "[6](#tags-and-name-placeholders) [7](#encrypted-dns-dot-doh--doq)",
            "",
        ]))
        self.assertEqual(self.check(), ([], []))
        # The underscore of `loop_tag` stays in the anchor; a spelling without it is a broken link.
        self.append("docs/running.md", "[8](#setting-loop-tag-in-a-cluster)\n")
        errors, _ = self.check()
        self.assertError(errors, "#setting-loop-tag-in-a-cluster")

    def test_doc_006_a_fenced_code_and_inline_code_are_not_headings_or_links(self):
        self.write("docs/running.md", "\n".join([
            "# Running",
            "## Start",
            "## Clusters",
            "```sh",
            "# not-a-heading",
            "echo '[x](#not-a-link)'",
            "```",
            "Inline `[y](#also-not-a-link)` is code, and [`code`](#running) is a link.",
            "~~~",
            "[z](#fenced-too)",
            "~~~",
            "",
        ]))
        self.assertEqual(self.check(), ([], []))
        self.append("docs/running.md", "A link to [the fenced one](#not-a-heading).\n")
        errors, _ = self.check()
        self.assertError(errors, "#not-a-heading")

    def test_doc_006_a_external_links_are_not_fetched_or_checked(self):
        self.append("docs/running.md",
                    "[a](https://example.org/docs/x.md#nope) [b](mailto:a@b.c) [c](//example.org/x.md#y)\n"
                    "[d](https://github.com/someone/else/blob/main/docs/running.md#nope)\n")
        self.assertEqual(self.check(), ([], []))

    # --- (b) docs links from the site, README, CONTRIBUTING, deploy and the UI -------------

    def test_doc_006_b_broken_site_link_in_the_absolute_github_form(self):
        self.write("site/page.html", '\n<a href="{}docs/running.md#gone">Docs</a>\n'.format(GH))
        errors, _ = self.check()
        self.assertError(errors, "site/page.html:2", "docs/running.md#gone", "no matching heading")

    def test_doc_006_b_broken_link_in_readme_and_contributing(self):
        self.write("README.md", "See [start](docs/running.md#starts).\n")
        self.write("CONTRIBUTING.md", "See [setup](docs/guide.md#setups).\n")
        errors, _ = self.check()
        self.assertEqual(len(errors), 2, errors)
        self.assertIn("CONTRIBUTING.md:1", errors[0])
        self.assertIn("README.md:1", errors[1])

    def test_doc_006_b_broken_relative_link_in_deploy_and_text_in_the_chart_notes(self):
        self.write("deploy/compose/README.md", "See [x](../../docs/running.md#nope).\n")
        self.write("deploy/helm/NOTES.txt", "More: docs/running.md#also-nope\n")
        errors, _ = self.check()
        self.assertEqual(len(errors), 2, errors)
        self.assertIn("deploy/compose/README.md:1", errors[0])
        self.assertIn("deploy/helm/NOTES.txt:1", errors[1])

    def test_doc_006_b_broken_link_in_the_ui_sources(self):
        self.write("ui/src/lib/x.ts", "const a = 1;\nconst u = `" + GH + "docs/running.md#nope`;\n")
        errors, _ = self.check()
        self.assertError(errors, "ui/src/lib/x.ts:2", "#nope")

    def test_doc_006_b_a_link_to_a_missing_docs_page(self):
        self.write("site/page.html", '<a href="{}docs/gone.md#x">Docs</a>\n'.format(GH))
        errors, _ = self.check()
        self.assertError(errors, "site/page.html:1", "docs/gone.md", "does not exist")

    def test_doc_006_b_a_template_without_an_anchor_is_not_a_link(self):
        self.write("ui/src/lib/help.ts", "return `" + GH + "docs/running.md#${t.docs}`;\n")
        self.assertEqual(self.check(), ([], []))

    # --- (c) the help topics ---------------------------------------------------------------

    def test_doc_006_c_help_topic_with_a_broken_anchor(self):
        self.write("docs/help/topics.json",
                   '{"topics": [\n  {"id": "t1", "docs": "clusters"},\n  {"id": "audit-log", "docs": "audit-log"}\n]}\n')
        errors, _ = self.check()
        self.assertError(errors, "docs/help/topics.json:3", "audit-log", "docs/running.md")

    def test_doc_006_c_help_topic_must_give_an_anchor_or_page_and_anchor(self):
        # A file name or a path is neither form (the UI and the site add the folder and the `.md`).
        for bad in ("running.md#clusters", "docs/running/monitoring.md#alerts", "monitoring/alerts", "monitoring#"):
            self.write("docs/help/topics.json", '{"topics": [{"id": "t1", "docs": "%s"}]}\n' % bad)
            errors, _ = self.check()
            self.assertError(errors, "docs/help/topics.json", "t1", "page#anchor")

    def test_doc_006_c_topics_without_docs_are_fine(self):
        self.write("docs/help/topics.json", '{"topics": [{"id": "t1"}, {"id": "t2", "docs": ""}]}\n')
        self.assertEqual(self.check(), ([], []))

    # --- the topic pages under docs/running/ -----------------------------------------------------

    def with_pages(self):
        self.write("docs/running/monitoring.md",
                   "# Monitoring and alerts\n\nBack to [running.md](../running.md).\n\n## Alerts\n"
                   "See [start](../running.md#start) and [kubernetes](kubernetes.md#scaling).\n")
        self.write("docs/running/kubernetes.md", "# Kubernetes\n\n## Scaling\nBack in [alerts](monitoring.md#alerts).\n")

    def test_doc_006_a_links_between_the_topic_pages_and_the_start_page_resolve(self):
        self.with_pages()
        self.assertEqual(self.check(), ([], []))
        self.append("docs/running/monitoring.md", "[gone](../running.md#nope) [also](kubernetes.md#nope)\n")
        errors, _ = self.check()
        self.assertEqual(len(errors), 2, errors)
        self.assertIn("docs/running/monitoring.md:7", errors[0])
        self.assertIn("docs/running.md", errors[0])
        self.assertIn("docs/running/kubernetes.md", errors[1])

    def test_doc_006_a_an_in_page_link_of_a_topic_page_is_checked_against_that_page(self):
        self.with_pages()
        self.append("docs/running/monitoring.md", "[start is on the other page](#start)\n")
        errors, _ = self.check()
        self.assertError(errors, "docs/running/monitoring.md:7", "#start", "docs/running/monitoring.md")

    def test_doc_006_b_references_to_a_topic_page_resolve_there(self):
        self.with_pages()
        self.write("site/page.html", '<a href="{}docs/running/monitoring.md#alerts">Docs</a>\n'.format(GH))
        self.write("README.md", "See [alerts](docs/running/monitoring.md#alerts).\n")
        self.write("deploy/helm/NOTES.txt", "More: docs/running/kubernetes.md#scaling\n")
        self.write("deploy/compose/README.md", "See [x](../../docs/running/kubernetes.md#scaling).\n")
        self.write("ui/src/App.svelte", '<a href="{}docs/running/kubernetes.md#scaling">x</a>\n'.format(GH))
        self.assertEqual(self.check(), ([], []))
        # The anchor must be on the new page: a heading that stayed on the start page isn't there.
        self.write("site/page.html", '<a href="{}docs/running/monitoring.md#start">Docs</a>\n'.format(GH))
        errors, _ = self.check()
        self.assertError(errors, "site/page.html:1", "docs/running/monitoring.md#start", "no matching heading")

    def test_doc_006_c_help_topic_with_a_page_and_an_anchor(self):
        self.with_pages()
        self.write("docs/help/topics.json",
                   '{"topics": [\n  {"id": "t1", "docs": "clusters"},\n  {"id": "t2", "docs": "monitoring#alerts"},\n'
                   '  {"id": "t3", "docs": "kubernetes#scaling"}\n]}\n')
        self.assertEqual(self.check(), ([], []))

    def test_doc_006_c_help_topic_whose_page_anchor_is_missing(self):
        self.with_pages()
        self.write("docs/help/topics.json",
                   '{"topics": [\n  {"id": "t1", "docs": "clusters"},\n  {"id": "t2", "docs": "monitoring#nope"}\n]}\n')
        errors, _ = self.check()
        self.assertError(errors, "docs/help/topics.json:3", "t2", "monitoring#nope", "docs/running/monitoring.md")

    def test_doc_006_c_help_topic_whose_page_does_not_exist(self):
        self.write("docs/help/topics.json", '{"topics": [{"id": "t1", "docs": "nowhere#alerts"}]}\n')
        errors, _ = self.check()
        self.assertError(errors, "docs/help/topics.json:1", "t1", "docs/running/nowhere.md", "does not exist")

    def test_doc_006_c_a_bare_anchor_is_still_an_anchor_of_the_start_page(self):
        # An anchor that moved to a topic page is no longer on the start page's own list of headings
        # once it is a stub: the stub keeps the heading, so the bare form still resolves.
        self.with_pages()
        self.append("docs/running.md", "\n## Alerts\nMoved to [Monitoring and alerts](running/monitoring.md#alerts).\n")
        self.write("docs/help/topics.json", '{"topics": [{"id": "t1", "docs": "alerts"}]}\n')
        self.assertEqual(self.check(), ([], []))

    def test_doc_006_c_the_two_forms_are_named_constants(self):
        self.assertEqual(build.HELP_DOCS_PAGE, "docs/running.md")
        self.assertEqual(build.HELP_DOCS_DIR, "docs/running")

    def test_doc_006_c_the_glossary_links_each_form_to_its_page(self):
        base = "https://github.com/miguellzzz72-source/wayline/blob/main/"
        self.assertEqual(build.help_docs_url("clusters"), base + "docs/running.md#clusters")
        self.assertEqual(build.help_docs_url("monitoring#alerts"), base + "docs/running/monitoring.md#alerts")

    # --- historical records stay as they are -------------------------------------------------

    def test_doc_006_historical_records_are_not_scanned(self):
        bad = "[a](#nope) [b](guide.md#nope)\n"
        for rel in ("docs/review/passes/01.md", "docs/design/x.md",
                    "spec/10-roadmap-and-tasks.md", "spec/11-decisions.md"):
            self.write(rel, bad)
        self.assertEqual(self.check(), ([], []))
        # The same text in a page that is scanned is two errors.
        self.write("docs/other.md", bad)
        errors, _ = self.check()
        self.assertEqual(len(errors), 2, errors)
        self.assertTrue(all(e.startswith("docs/other.md:1:") for e in errors), errors)

    def test_doc_006_a_link_into_a_design_note_is_still_checked_against_its_headings(self):
        self.write("docs/design/x.md", "# X\n\n## Part\n")
        self.append("docs/running.md", "[ok](design/x.md#part) [bad](design/x.md#nope)\n")
        errors, _ = self.check()
        self.assertError(errors, "design/x.md#nope")

    # --- the size guard (DOC-005 sets the 500 KiB precedent for site pages) -----------------

    def pad(self, rel, size):
        text = open(os.path.join(self.root, *rel.split("/")), encoding="utf-8").read()
        self.write(rel, text + "x" * (size - len(text.encode("utf-8"))))

    def test_doc_005_a_page_over_the_warning_line_warns_without_failing(self):
        self.pad("docs/running.md", build.DOCS_WARN_BYTES)
        self.assertEqual(self.check(), ([], []))
        self.pad("docs/running.md", build.DOCS_WARN_BYTES + 1)
        errors, warnings = self.check()
        self.assertEqual(errors, [])
        self.assertEqual(len(warnings), 1, warnings)
        self.assertIn("docs/running.md", warnings[0])
        self.assertIn("450,001", warnings[0])

    def test_doc_005_a_page_at_the_limit_fails(self):
        self.pad("docs/running.md", build.DOCS_MAX_BYTES - 1)
        errors, warnings = self.check()
        self.assertEqual(errors, [])
        self.assertEqual(len(warnings), 1, warnings)
        self.pad("docs/running.md", build.DOCS_MAX_BYTES)
        errors, warnings = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("docs/running.md", errors[0])
        self.assertIn("512,000", errors[0])
        self.assertEqual(warnings, [])

    def test_doc_005_the_limits_are_named_constants(self):
        self.assertEqual(build.DOCS_WARN_BYTES, 450000)
        self.assertEqual(build.DOCS_MAX_BYTES, 512000)


if __name__ == "__main__":
    unittest.main()
