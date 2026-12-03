#!/usr/bin/env python3
"""REQ: OPS-004 — tests for deploy/unraid/check_template.py.

Verifies that the real Unraid template and repository files pass, and that
breaking any checked invariant produces an error naming the line and problem.
"""
from __future__ import annotations

import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
import zlib
from pathlib import Path

UNRAID_DIR = Path(__file__).resolve().parent
REPO_ROOT = UNRAID_DIR.parents[1]
if str(UNRAID_DIR) not in sys.path:
    sys.path.insert(0, str(UNRAID_DIR))

import check_template  # noqa: E402


def make_png(width: int, height: int) -> bytes:
    """Build a minimal valid PNG header + IHDR chunk of the given dimensions."""
    ihdr_data = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    ihdr_crc = zlib.crc32(b"IHDR" + ihdr_data) & 0xFFFFFFFF
    ihdr = struct.pack(">I", len(ihdr_data)) + b"IHDR" + ihdr_data + struct.pack(">I", ihdr_crc)
    iend_crc = zlib.crc32(b"IEND") & 0xFFFFFFFF
    iend = struct.pack(">I", 0) + b"IEND" + struct.pack(">I", iend_crc)
    return b"\x89PNG\r\n\x1a\n" + ihdr + iend


def copy_fixture(dst: Path) -> Path:
    """Copy only the files check_template.py inspects into a temporary repo root."""
    files = [
        "deploy/unraid/wayline.xml",
        "deploy/unraid/README.md",
        "deploy/unraid/wayline.png",
        "deploy/compose/wayline.toml",
        "deploy/compose/compose.yaml",
        "docs/running.md",
        "crates/wayline-config/src/schema.rs",
        "crates/wayline/src/main.rs",
        "crates/wayline/src/auth_setup.rs",
        "crates/wayline/src/secret_path.rs",
    ]
    for rel in files:
        src = REPO_ROOT / rel
        out = dst / rel
        out.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, out)
    return dst


class UnraidTemplateCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = copy_fixture(Path(self._tmp.name))

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _replace(self, rel: str, old: str, new: str) -> None:
        path = self.root / rel
        text = path.read_text(encoding="utf-8")
        self.assertIn(old, text, f"fixture {rel} did not contain expected text: {old!r}")
        path.write_text(text.replace(old, new, 1), encoding="utf-8")

    def test_ops_004_real_repo_passes(self) -> None:
        errors = check_template.check_repo(REPO_ROOT)
        self.assertEqual(errors, [], f"unexpected errors on real repo: {errors}")

        proc = subprocess.run(
            [sys.executable, str(UNRAID_DIR / "check_template.py")],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, f"stderr={proc.stderr}\nstdout={proc.stdout}")

    def test_ops_004_broken_xml_parse_error_names_line(self) -> None:
        self._replace("deploy/unraid/wayline.xml", "<Name>Wayline</Name>", "<Name>Wayline</Broken>")
        errors = check_template.check_repo(self.root)
        self.assertTrue(errors, "expected parse error")
        joined = "\n".join(errors)
        self.assertIn("deploy/unraid/wayline.xml:4:", joined)
        self.assertIn("XML", joined)

    def test_ops_004_missing_required_container_elements(self) -> None:
        required_tags = [
            ("Name", "<Name>Wayline</Name>"),
            ("Repository", "<Repository>ghcr.io/miguellzzz72-source/wayline:latest</Repository>"),
            ("Network", "<Network>br0</Network>"),
            ("Privileged", "<Privileged>false</Privileged>"),
            ("ReadMe", "<ReadMe>https://github.com/miguellzzz72-source/wayline/blob/main/deploy/unraid/README.md</ReadMe>"),
            ("WebUI", "<WebUI>http://[IP]:[PORT:8053]/</WebUI>"),
            ("TemplateURL", "<TemplateURL>https://raw.githubusercontent.com/miguellzzz72-source/wayline/main/deploy/unraid/wayline.xml</TemplateURL>"),
            ("Icon", "<Icon>https://raw.githubusercontent.com/miguellzzz72-source/wayline/main/deploy/unraid/wayline.png</Icon>"),
            (
                "ExtraParams",
                "<ExtraParams>--user 99:100 --read-only --cap-drop ALL --security-opt no-new-privileges --restart unless-stopped</ExtraParams>",
            ),
        ]
        for tag, snippet in required_tags:
            with self.subTest(missing=tag):
                with tempfile.TemporaryDirectory() as td:
                    root = copy_fixture(Path(td))
                    xml_path = root / "deploy/unraid/wayline.xml"
                    xml_path.write_text(xml_path.read_text(encoding="utf-8").replace(snippet, ""), encoding="utf-8")
                    errors = check_template.check_repo(root)
                    joined = "\n".join(errors)
                    self.assertTrue(errors, f"expected error when <{tag}> is removed")
                    self.assertIn(tag, joined)
                    self.assertRegex(joined, r"deploy/unraid/wayline\.xml:\d+:")

        # Privileged=true must also fail naming its line.
        self._replace("deploy/unraid/wayline.xml", "<Privileged>false</Privileged>", "<Privileged>true</Privileged>")
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("Privileged", joined)
        self.assertIn("deploy/unraid/wayline.xml:11:", joined)

    def test_ops_004_webui_port_must_match_template_port(self) -> None:
        self._replace("deploy/unraid/wayline.xml", "http://[IP]:[PORT:8053]/", "http://[IP]:[PORT:8080]/")
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("8080", joined)
        self.assertIn("deploy/unraid/wayline.xml:19:", joined)

    def test_ops_004_port_not_in_default_configuration_fails(self) -> None:
        # Wrong port target in template.
        self._replace(
            "deploy/unraid/wayline.xml",
            'Target="9153" Default="9153" Mode="tcp"',
            'Target="9999" Default="9999" Mode="tcp"',
        )
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("9999", joined)
        self.assertIn("deploy/unraid/wayline.xml:33:", joined)

    def test_ops_004_port_wrong_protocol_fails(self) -> None:
        self._replace(
            "deploy/unraid/wayline.xml",
            'Target="8053" Default="8053" Mode="tcp"',
            'Target="8053" Default="8053" Mode="udp"',
        )
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("8053", joined)
        self.assertIn("udp", joined)
        self.assertIn("deploy/unraid/wayline.xml:32:", joined)

    def test_ops_004_compose_toml_override_causes_port_drift(self) -> None:
        toml_path = self.root / "deploy/compose/wayline.toml"
        toml_path.write_text(
            toml_path.read_text(encoding="utf-8") + '\n[api]\nlisten = "0.0.0.0:8080"\n',
            encoding="utf-8",
        )
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("8053", joined)
        self.assertIn("deploy/unraid/wayline.xml:32:", joined)

    def test_ops_004_compose_yaml_healthcheck_port_drift(self) -> None:
        self._replace(
            "deploy/compose/compose.yaml",
            "http://127.0.0.1:8053/readyz",
            "http://127.0.0.1:8080/readyz",
        )
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("8080", joined)
        self.assertIn("deploy/compose/compose.yaml:33:", joined)

    def test_ops_004_running_md_port_removed_causes_drift(self) -> None:
        self._replace(
            "docs/running.md",
            "-p 53:53/udp -p 53:53/tcp -p 8053:8053 -p 9153:9153",
            "-p 53:53/udp -p 53:53/tcp -p 8053:8053",
        )
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("9153", joined)
        self.assertIn("deploy/unraid/wayline.xml:33:", joined)

    def test_ops_004_path_mount_target_drift(self) -> None:
        cases = [
            ("/etc/wayline", "/etc/wayline-moved", 34),
            ("/var/lib/wayline", "/var/lib/wayline-moved", 35),
            ("/run/secrets", "/run/other-secrets", 36),
        ]
        for old_path, new_path, expected_line in cases:
            with self.subTest(path=old_path):
                with tempfile.TemporaryDirectory() as td:
                    root = copy_fixture(Path(td))
                    xml_path = root / "deploy/unraid/wayline.xml"
                    xml_path.write_text(
                        xml_path.read_text(encoding="utf-8").replace(f'Target="{old_path}"', f'Target="{new_path}"', 1),
                        encoding="utf-8",
                    )
                    errors = check_template.check_repo(root)
                    joined = "\n".join(errors)
                    self.assertIn(new_path, joined)
                    self.assertIn(f"deploy/unraid/wayline.xml:{expected_line}:", joined)

    def test_ops_004_default_data_dir_change_in_config_crate_fails(self) -> None:
        self._replace(
            "crates/wayline-config/src/schema.rs",
            'data_dir: SafeString::from("/var/lib/wayline"),',
            'data_dir: SafeString::from("/var/lib/wayline-v2"),',
        )
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("/var/lib/wayline-v2", joined)
        self.assertRegex(joined, r"crates/wayline-config/src/schema\.rs:\d+:")

    def test_ops_004_unknown_env_variable_fails(self) -> None:
        self._replace(
            "deploy/unraid/wayline.xml",
            'Target="WAYLINE_BOOTSTRAP_ADMIN_PASSWORD"',
            'Target="WAYLINE_BOOTSTRAP_ADMIN_PASS"',
        )
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("WAYLINE_BOOTSTRAP_ADMIN_PASS", joined)
        self.assertIn("deploy/unraid/wayline.xml:39:", joined)

    def test_ops_004_env_variable_removed_from_rust_sources_fails(self) -> None:
        self._replace("crates/wayline/src/main.rs", '"WAYLINE_LOG"', '"WAYLINE_LOG_LEVEL"')
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("WAYLINE_LOG", joined)
        self.assertIn("deploy/unraid/wayline.xml:37:", joined)

    def test_ops_004_extra_params_mismatch_fails(self) -> None:
        # Mutate XML ExtraParams.
        self._replace(
            "deploy/unraid/wayline.xml",
            "--user 99:100 --read-only",
            "--user 65532:65532 --read-only",
        )
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("ExtraParams", joined)
        self.assertIn("deploy/unraid/wayline.xml:27:", joined)
        self.assertIn("deploy/unraid/README.md:48:", joined)

    def test_ops_004_readme_extra_params_row_mismatch_fails(self) -> None:
        self._replace(
            "deploy/unraid/README.md",
            "--security-opt no-new-privileges --restart unless-stopped",
            "--security-opt no-new-privileges --restart always",
        )
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("ExtraParams", joined)
        self.assertIn("deploy/unraid/wayline.xml:27:", joined)
        self.assertIn("deploy/unraid/README.md:48:", joined)

    def test_ops_004_readme_missing_extra_params_row_fails(self) -> None:
        self._replace("deploy/unraid/README.md", "| Extra parameters |", "| Other parameters |")
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("Extra parameters", joined)
        self.assertIn("deploy/unraid/README.md:", joined)

    def test_ops_004_repository_mismatch_fails_and_other_tag_passes(self) -> None:
        # Different tag on the same repository is allowed.
        self._replace(
            "deploy/unraid/wayline.xml",
            "<Repository>ghcr.io/miguellzzz72-source/wayline:latest</Repository>",
            "<Repository>ghcr.io/miguellzzz72-source/wayline:edge</Repository>",
        )
        self.assertEqual(check_template.check_repo(self.root), [])

        # Wrong repository fails naming line 5.
        self._replace(
            "deploy/unraid/wayline.xml",
            "<Repository>ghcr.io/miguellzzz72-source/wayline:edge</Repository>",
            "<Repository>ghcr.io/someone-else/wayline:latest</Repository>",
        )
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("ghcr.io/miguellzzz72-source/wayline", joined)
        self.assertIn("deploy/unraid/wayline.xml:5:", joined)

    def test_ops_004_icon_missing_or_wrong_png_dimensions_fails(self) -> None:
        # Wrong dimensions (128x128).
        (self.root / "deploy/unraid/wayline.png").write_bytes(make_png(128, 128))
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("128x128", joined)
        self.assertIn("256x256", joined)
        self.assertIn("deploy/unraid/wayline.xml:21:", joined)

        # Not a PNG at all.
        (self.root / "deploy/unraid/wayline.png").write_bytes(b"not a png file at all")
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("PNG", joined)
        self.assertIn("deploy/unraid/wayline.xml:21:", joined)

        # Missing file.
        (self.root / "deploy/unraid/wayline.png").unlink()
        errors = check_template.check_repo(self.root)
        joined = "\n".join(errors)
        self.assertIn("deploy/unraid/wayline.png", joined)
        self.assertIn("deploy/unraid/wayline.xml:21:", joined)


if __name__ == "__main__":
    unittest.main()
