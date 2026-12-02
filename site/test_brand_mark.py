#!/usr/bin/env python3
"""Tests for the check that the four copies of the brand mark draw the same shapes
(`build.brand_errors`): the site's logo file, the inline logo in the site header, the web UI's
Logo component and the web UI's favicon.

Each case builds a small repository layout in a temporary folder. Standard library only.

Usage: python3 site/build.py --selftest   (or: python3 site/test_brand_mark.py)
"""
import inspect
import os
import shutil
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import build  # noqa: E402

REFERENCE = "site/assets/logo.svg"
HEADER = "site/partials/header.html"
LOGO = "ui/src/lib/components/Logo.svelte"
FAVICON = "ui/public/favicon.svg"
COPIES = [HEADER, LOGO, FAVICON]

# The four files hold the same shapes in four different layouts: a standalone file with a comment
# and a label, an inline one-liner with a class on the paths and another icon after it, a component
# with its own script, class and style, and a minified file.
LOGO_SVG = """<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64" role="img" aria-label="Name">
  <!-- A mast with two flags. -->
  <rect width="64" height="64" rx="14" fill="#0b3a5b"/>
  <rect x="17" y="10" width="4" height="44" rx="2" fill="#e8eef6"/>
  <path d="M21 16 C31 13 39 19 49 15 L49 22 C39 26 31 20 21 23 Z" fill="#e4572e"/>
  <path d="M21 28 C29 26 35 30 43 27 L43 32 C35 35 29 31 21 33 Z" fill="#1f9d55"/>
  <circle cx="19" cy="54" r="5" fill="none" stroke="#e8eef6" stroke-width="3"/>
</svg>
"""
HEADER_HTML = """<header class="top">
  <a class="logo" href="index.html">
    <svg viewBox="0 0 64 64" aria-hidden="true"><rect width="64" height="64" rx="14" fill="#0b3a5b"/><rect x="17" y="10" width="4" height="44" rx="2" fill="#e8eef6"/><path class="yarn" d="M21 16 C31 13 39 19 49 15 L49 22 C39 26 31 20 21 23 Z" fill="#e4572e"/><path class="yarn" d="M21 28 C29 26 35 30 43 27 L43 32 C35 35 29 31 21 33 Z" fill="#1f9d55"/><circle cx="19" cy="54" r="5" fill="none" stroke="#e8eef6" stroke-width="3"/></svg>
    Name
  </a>
  <a class="icon-link" href="https://example.test/"><svg viewBox="0 0 16 16" aria-hidden="true"><path fill="currentColor" d="M8 0C3.58 0 0 3.58 0 8z"/></svg></a>
</header>
"""
LOGO_SVELTE = """<script lang="ts"></script>

<svg class="logo" viewBox="0 0 64 64" aria-hidden="true">
  <rect width="64" height="64" rx="14" fill="#0b3a5b" />
  <rect x="17" y="10" width="4" height="44" rx="2" fill="#e8eef6" />
  <path
    d="M21 16 C31 13 39 19 49 15
       L49 22 C39 26 31 20 21 23 Z"
    fill="#E4572E"
  />
  <path d="M21 28 C29 26 35 30 43 27 L43 32 C35 35 29 31 21 33 Z" fill="#1f9d55" />
  <circle cx="19" cy="54" r="5" fill="none" stroke="#e8eef6" stroke-width="3" />
</svg>

<style>
  .logo {
    width: 24px;
    height: 24px;
  }
</style>
"""
FAVICON_SVG = (
    '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">'
    '<rect width="64" height="64" rx="14" fill="#0b3a5b"/>'
    '<rect x="17" y="10" width="4" height="44" rx="2" fill="#e8eef6"/>'
    '<path d="M21 16 C31 13 39 19 49 15 L49 22 C39 26 31 20 21 23 Z" fill="#e4572e"/>'
    '<path d="M21 28 C29 26 35 30 43 27 L43 32 C35 35 29 31 21 33 Z" fill="#1f9d55"/>'
    '<circle cx="19" cy="54" r="5" fill="none" stroke="#e8eef6" stroke-width="3"/></svg>\n'
)


class BrandMark(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.mkdtemp(prefix="brand-mark-")
        self.reset()

    def reset(self):
        self.write(REFERENCE, LOGO_SVG)
        self.write(HEADER, HEADER_HTML)
        self.write(LOGO, LOGO_SVELTE)
        self.write(FAVICON, FAVICON_SVG)

    def tearDown(self):
        shutil.rmtree(self.root, ignore_errors=True)

    def path(self, rel):
        return os.path.join(self.root, *rel.split("/"))

    def write(self, rel, text):
        os.makedirs(os.path.dirname(self.path(rel)), exist_ok=True)
        with open(self.path(rel), "w", encoding="utf-8") as f:
            f.write(text)

    def read(self, rel):
        with open(self.path(rel), encoding="utf-8") as f:
            return f.read()

    def change(self, rel, old, new):
        text = self.read(rel)
        self.assertIn(old, text, "the fixture of {} has no {!r}".format(rel, old))
        self.write(rel, text.replace(old, new, 1))

    def check(self):
        return build.brand_errors(self.root)

    def test_brand_mark_four_agreeing_copies_have_no_errors(self):
        self.assertEqual(self.check(), [])

    def test_brand_mark_layout_comments_classes_case_and_the_outer_svg_are_ignored(self):
        # The fixtures differ in all of these on purpose; they must still count as one mark.
        self.assertNotEqual(self.read(HEADER).count("class=\"yarn\""), 0)
        self.assertIn("<!--", self.read(REFERENCE))
        self.assertIn("#E4572E", self.read(LOGO))
        self.assertIn("role=\"img\"", self.read(REFERENCE))
        self.assertNotIn("role=", self.read(FAVICON))
        self.assertEqual(self.check(), [])

    def test_brand_mark_an_icon_after_the_mark_in_the_header_is_not_compared(self):
        self.change(HEADER, 'd="M8 0C3.58 0 0 3.58 0 8z"', 'd="M1 1"')
        self.assertEqual(self.check(), [])

    def test_brand_mark_one_changed_attribute_in_any_one_copy_is_caught(self):
        for rel in COPIES:
            with self.subTest(copy=rel):
                self.reset()
                self.change(rel, "#1f9d55", "#2f9d55")
                errors = self.check()
                self.assertEqual(len(errors), 1, errors)
                self.assertTrue(errors[0].startswith(rel + ":"), errors[0])
                self.assertIn("fill", errors[0])
                self.assertIn("#1f9d55", errors[0])
                self.assertIn("#2f9d55", errors[0])
                self.assertIn(REFERENCE, errors[0])

    def test_brand_mark_a_changed_attribute_in_the_reference_names_every_copy(self):
        self.change(REFERENCE, 'rx="14"', 'rx="12"')
        errors = self.check()
        self.assertEqual(len(errors), 3, errors)
        for rel, e in zip(COPIES, errors):
            self.assertTrue(e.startswith(rel + ":"), e)
            self.assertIn("rx", e)

    def test_brand_mark_a_changed_path_is_caught(self):
        self.change(LOGO, "C31 13 39 19 49 15", "C31 13 39 19 49 16")
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn(LOGO, errors[0])
        self.assertIn("<path>", errors[0])

    def test_brand_mark_a_changed_stroke_is_caught(self):
        self.change(FAVICON, 'stroke-width="3"', 'stroke-width="2"')
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("stroke-width", errors[0])

    def test_brand_mark_an_added_attribute_is_caught(self):
        self.change(HEADER, '<circle cx="19"', '<circle opacity="0.5" cx="19"')
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("opacity", errors[0])

    def test_brand_mark_an_extra_or_missing_shape_is_caught(self):
        self.change(FAVICON, "</svg>", '<circle cx="1" cy="1" r="1" fill="#fff"/></svg>')
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("shapes", errors[0])
        self.reset()
        self.change(LOGO, '  <circle cx="19" cy="54" r="5" fill="none" stroke="#e8eef6" stroke-width="3" />\n', "")
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("shapes", errors[0])

    def test_brand_mark_a_different_kind_of_shape_is_caught(self):
        self.change(HEADER, '<circle cx="19" cy="54" r="5"', '<ellipse cx="19" cy="54" r="5"')
        self.change(HEADER, 'stroke-width="3"/></svg>', 'stroke-width="3"></ellipse></svg>')
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("<ellipse>", errors[0])

    def test_brand_mark_a_changed_view_box_is_caught(self):
        self.change(LOGO, 'viewBox="0 0 64 64"', 'viewBox="0 0 32 32"')
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("viewBox", errors[0])

    def test_brand_mark_a_missing_copy_or_a_file_without_a_mark_is_an_error(self):
        os.remove(self.path(FAVICON))
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn(FAVICON, errors[0])
        self.write(FAVICON, "<p>no picture here</p>\n")
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn(FAVICON, errors[0])

    def test_brand_mark_a_missing_reference_is_one_error_not_one_per_copy(self):
        os.remove(self.path(REFERENCE))
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn(REFERENCE, errors[0])

    def test_brand_mark_an_empty_picture_is_an_error(self):
        for rel in [REFERENCE] + COPIES:
            self.write(rel, '<svg viewBox="0 0 64 64"></svg>\n')
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("no shapes", errors[0])

    def test_brand_mark_the_check_runs_with_the_site_check(self):
        self.assertIn("brand_errors(ROOT)", inspect.getsource(build.main))


if __name__ == "__main__":
    unittest.main()
