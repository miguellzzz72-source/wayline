#!/usr/bin/env python3
"""REQ: OPS-004 — drift check for the Unraid Docker template (deploy/unraid/wayline.xml).

Checks that deploy/unraid/wayline.xml stays aligned with deploy/unraid/README.md,
deploy/unraid/wayline.png, the Docker Compose bundle, docs/running.md, and the
Rust sources under crates/. Python 3.10+, standard library only.

Usage: python3 deploy/unraid/check_template.py [--root PATH]
"""
from __future__ import annotations

import argparse
import os
import posixpath
import re
import shlex
import struct
import sys
from dataclasses import dataclass, field
from pathlib import Path
from xml.parsers import expat

XML_REL = "deploy/unraid/wayline.xml"
README_REL = "deploy/unraid/README.md"
COMPOSE_TOML_REL = "deploy/compose/wayline.toml"
COMPOSE_YAML_REL = "deploy/compose/compose.yaml"
RUNNING_MD_REL = "docs/running.md"
SCHEMA_RS_REL = "crates/wayline-config/src/schema.rs"
SECRET_PATH_RS_REL = "crates/wayline/src/secret_path.rs"

EXPECTED_REPO = "ghcr.io/miguellzzz72-source/wayline"
RAW_MAIN_PREFIX = "https://raw.githubusercontent.com/miguellzzz72-source/wayline/main/"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
ICON_SIZE = (256, 256)

# Direct <Container> child elements that deploy/unraid/README.md and Unraid rely on.
REQUIRED_CONTAINER_ELEMENTS = (
    "Name",
    "Repository",
    "Network",
    "Privileged",
    "ReadMe",
    "Overview",
    "WebUI",
    "TemplateURL",
    "Icon",
    "ExtraParams",
)


@dataclass
class XmlElement:
    tag: str
    attrib: dict[str, str]
    line: int
    text_parts: list[str] = field(default_factory=list)
    children: list[XmlElement] = field(default_factory=list)

    @property
    def text(self) -> str:
        return "".join(self.text_parts)

    def find_child(self, tag: str) -> XmlElement | None:
        for child in self.children:
            if child.tag == tag:
                return child
        return None

    def find_children(self, tag: str) -> list[XmlElement]:
        return [child for child in self.children if child.tag == tag]


def parse_xml_with_lines(path: Path, rel: str) -> tuple[XmlElement | None, list[str]]:
    """Parse XML while recording the 1-based start line of every element."""
    if not path.is_file():
        return None, [f"{rel}:1: file is missing"]
    raw = path.read_bytes()
    stack: list[XmlElement] = []
    root: XmlElement | None = None
    parser = expat.ParserCreate()

    def start_element(name: str, attrs: dict[str, str]) -> None:
        nonlocal root
        elem = XmlElement(tag=name, attrib=dict(attrs), line=parser.CurrentLineNumber)
        if stack:
            stack[-1].children.append(elem)
        else:
            root = elem
        stack.append(elem)

    def end_element(_name: str) -> None:
        if stack:
            stack.pop()

    def char_data(data: str) -> None:
        if stack:
            stack[-1].text_parts.append(data)

    parser.StartElementHandler = start_element
    parser.EndElementHandler = end_element
    parser.CharacterDataHandler = char_data

    try:
        parser.Parse(raw, True)
    except expat.ExpatError as exc:
        return None, [f"{rel}:{exc.lineno}: XML parse error: {exc}"]

    if root is None:
        return None, [f"{rel}:1: XML document has no root element"]
    return root, []


def _read_text(root: Path, rel: str, errors: list[str]) -> str | None:
    path = root / rel
    if not path.is_file():
        errors.append(f"{rel}:1: required file is missing")
        return None
    return path.read_text(encoding="utf-8").replace("\r\n", "\n")


def _extract_running_md_ports(text: str) -> set[tuple[int, str]]:
    """Parse published container ports from the `## Container image` section of docs/running.md."""
    ports: set[tuple[int, str]] = set()
    in_section = False
    for line in text.splitlines():
        if line.startswith("## "):
            if line.strip() == "## Container image":
                in_section = True
                continue
            if in_section:
                break
        if not in_section:
            continue
        for match in re.finditer(r"(?:^|\s)-p\s+(\S+)", line):
            spec = match.group(1).strip().strip("\"'")
            proto = "tcp"
            if "/" in spec:
                spec, proto = spec.rsplit("/", 1)
                proto = proto.lower()
            # Format: [host_ip:]host_port:container_port or container_port
            container_part = spec.rsplit(":", 1)[-1]
            if container_part.isdigit():
                ports.add((int(container_part), proto))
    return ports


def _strip_toml_comment(line: str) -> str:
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if ch == "\\" and in_double:
            escaped = True
            continue
        if ch == '"' and not in_single:
            in_double = not in_double
        elif ch == "'" and not in_double:
            in_single = not in_single
        elif ch == "#" and not in_single and not in_double:
            return line[:idx]
    return line


def _port_from_addr(addr: str) -> int | None:
    addr = addr.strip()
    if ":" not in addr:
        return None
    port_str = addr.rsplit(":", 1)[-1]
    return int(port_str) if port_str.isdigit() else None


def _apply_compose_toml_overrides(
    default_ports: set[tuple[int, str]],
    toml_text: str,
) -> set[tuple[int, str]]:
    """Apply active [[listen]], [api], and [telemetry.metrics] overrides from wayline.toml."""
    ports = set(default_ports)
    section: str | None = None
    listen_entries: list[dict[str, str]] = []
    api_table: dict[str, str] = {}
    metrics_table: dict[str, str] = {}

    for raw_line in toml_text.splitlines():
        line = _strip_toml_comment(raw_line).strip()
        if not line:
            continue
        if line.startswith("[[") and line.endswith("]]"):
            section = line[2:-2].strip()
            if section == "listen":
                listen_entries.append({})
            continue
        if line.startswith("[") and line.endswith("]"):
            section = line[1:-1].strip()
            continue
        if "=" not in line or section is None:
            continue
        key, raw_val = [part.strip() for part in line.split("=", 1)]
        val = raw_val.strip().strip('"').strip("'")
        if section == "listen" and listen_entries:
            listen_entries[-1][key] = val
        elif section == "api":
            api_table[key] = val
        elif section == "telemetry.metrics":
            metrics_table[key] = val

    if listen_entries:
        # Explicit [[listen]] replaces the default UDP/TCP 53 listeners.
        ports.discard((53, "udp"))
        ports.discard((53, "tcp"))
        for entry in listen_entries:
            proto_raw = entry.get("proto", "").lower()
            port = _port_from_addr(entry.get("addr", ""))
            if port is None:
                continue
            if proto_raw in ("udp", "doq", "doh3"):
                ports.add((port, "udp"))
            elif proto_raw in ("tcp", "dot", "doh"):
                ports.add((port, "tcp"))

    if api_table.get("enabled", "").lower() == "false":
        ports.discard((8053, "tcp"))
    elif "listen" in api_table:
        ports.discard((8053, "tcp"))
        api_port = _port_from_addr(api_table["listen"])
        if api_port is not None:
            ports.add((api_port, "tcp"))

    if metrics_table.get("enabled", "").lower() == "false":
        ports.discard((9153, "tcp"))
    elif "listen" in metrics_table:
        ports.discard((9153, "tcp"))
        metrics_port = _port_from_addr(metrics_table["listen"])
        if metrics_port is not None:
            ports.add((metrics_port, "tcp"))

    return ports


def _parse_compose_yaml(
    yaml_text: str,
) -> tuple[list[tuple[int, int]], list[tuple[str, int]], tuple[str, int] | None]:
    """Extract healthcheck ports, mounted container directories, and image repository from compose.yaml."""
    health_ports: list[tuple[int, int]] = []
    mount_dirs: list[tuple[str, int]] = []
    image_repo: tuple[str, int] | None = None

    in_volumes = False
    volumes_indent = -1

    for lineno, raw_line in enumerate(yaml_text.splitlines(), 1):
        stripped = raw_line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(raw_line) - len(raw_line.lstrip(" "))

        if in_volumes and indent <= volumes_indent and not stripped.startswith("-"):
            in_volumes = False

        if re.match(r"^volumes\s*:", stripped):
            in_volumes = True
            volumes_indent = indent
            continue

        if in_volumes and stripped.startswith("-"):
            item = stripped[1:].strip().strip('"').strip("'")
            parts = item.split(":")
            if len(parts) >= 2:
                target = parts[1].strip()
                if target.startswith("/"):
                    norm = posixpath.normpath(target)
                    base = posixpath.basename(norm)
                    if "." in base:
                        norm = posixpath.dirname(norm)
                    mount_dirs.append((norm, lineno))

        img_match = re.match(r"^image\s*:\s*(\S+)", stripped)
        if img_match:
            raw_img = img_match.group(1).strip('"').strip("'")
            image_repo = (_strip_image_tag(raw_img), lineno)

        for url_match in re.finditer(r"https?://[^/\s\"']+:(\d+)(?:/|\b)", stripped):
            health_ports.append((int(url_match.group(1)), lineno))

    return health_ports, mount_dirs, image_repo


def _strip_image_tag(image_ref: str) -> str:
    ref = image_ref.strip()
    if "@" in ref:
        ref = ref.split("@", 1)[0]
    last_slash = ref.rfind("/")
    first_colon = ref.find(":", last_slash + 1)
    if first_colon != -1:
        ref = ref[:first_colon]
    return ref


def _extract_default_data_dir(schema_text: str) -> tuple[str, int] | None:
    for lineno, line in enumerate(schema_text.splitlines(), 1):
        match = re.search(r'data_dir:\s*SafeString::from\("([^"]+)"\)', line)
        if match:
            return posixpath.normpath(match.group(1)), lineno
    return None


def _extract_secret_roots(secret_path_text: str) -> set[str]:
    roots: set[str] = set()
    match = re.search(r"const\s+FIXED_ROOTS\s*:\s*&\[&str\]\s*=\s*&\[([^\]]+)\]", secret_path_text, re.DOTALL)
    if match:
        for literal in re.findall(r'"([^"]+)"', match.group(1)):
            roots.add(posixpath.normpath(literal))
    return roots


def _scan_rust_string_literals(crates_dir: Path) -> set[str]:
    """Collect uppercase environment-variable-like string literals from crates/**/*.rs."""
    found: set[str] = set()
    if not crates_dir.is_dir():
        return found
    pattern = re.compile(r'"([A-Z][A-Z0-9_]*)"')
    for dirpath, dirnames, filenames in os.walk(crates_dir):
        dirnames[:] = [d for d in dirnames if d != "target"]
        for fname in filenames:
            if not fname.endswith(".rs"):
                continue
            fpath = Path(dirpath) / fname
            try:
                text = fpath.read_text(encoding="utf-8", errors="replace")
            except OSError:
                continue
            found.update(pattern.findall(text))
    return found


def _extract_readme_extra_params(readme_text: str) -> tuple[str, int] | None:
    for lineno, line in enumerate(readme_text.splitlines(), 1):
        match = re.match(r"^\|\s*Extra parameters\s*\|\s*(.+?)\s*\|\s*$", line)
        if match:
            cell = match.group(1)
            code = re.search(r"`([^`]+)`", cell)
            if code:
                return code.group(1), lineno
            return "", lineno
    return None


def _check_icon(root: Path, icon_elem: XmlElement, errors: list[str]) -> None:
    url = icon_elem.text.strip()
    if not url.startswith(RAW_MAIN_PREFIX):
        errors.append(
            f"{XML_REL}:{icon_elem.line}: <Icon> URL must point under {RAW_MAIN_PREFIX}, got {url!r}"
        )
        return

    rel_icon = url[len(RAW_MAIN_PREFIX) :]
    norm_rel = posixpath.normpath(rel_icon)
    if not rel_icon or norm_rel.startswith("..") or norm_rel.startswith("/"):
        errors.append(f"{XML_REL}:{icon_elem.line}: invalid icon repository path {rel_icon!r}")
        return

    icon_path = root / norm_rel
    if not icon_path.is_file():
        errors.append(f"{XML_REL}:{icon_elem.line}: icon file {norm_rel} does not exist")
        return

    header = icon_path.read_bytes()[:24]
    if len(header) < 24 or header[:8] != PNG_SIGNATURE:
        errors.append(f"{XML_REL}:{icon_elem.line}: icon {norm_rel} is not a valid PNG file")
        return

    ihdr_len = struct.unpack(">I", header[8:12])[0]
    chunk_type = header[12:16]
    if ihdr_len != 13 or chunk_type != b"IHDR":
        errors.append(
            f"{XML_REL}:{icon_elem.line}: icon {norm_rel} PNG header lacks a valid IHDR chunk"
        )
        return

    width, height = struct.unpack(">II", header[16:24])
    if (width, height) != ICON_SIZE:
        errors.append(
            f"{XML_REL}:{icon_elem.line}: icon {norm_rel} must be "
            f"{ICON_SIZE[0]}x{ICON_SIZE[1]} PNG, got {width}x{height}"
        )


def check_repo(root: Path) -> list[str]:
    """Run all Unraid template drift checks against `root`. Returns a list of errors."""
    errors: list[str] = []

    xml_root, parse_errors = parse_xml_with_lines(root / XML_REL, XML_REL)
    if parse_errors or xml_root is None:
        return parse_errors

    if xml_root.tag != "Container":
        return [f"{XML_REL}:{xml_root.line}: root element must be <Container>, got <{xml_root.tag}>"]

    # 1. Required <Container> elements the README relies on.
    elements: dict[str, XmlElement] = {}
    for tag in REQUIRED_CONTAINER_ELEMENTS:
        child = xml_root.find_child(tag)
        if child is None:
            errors.append(f"{XML_REL}:{xml_root.line}: missing required <Container> element <{tag}>")
        elif not child.text.strip():
            errors.append(f"{XML_REL}:{child.line}: empty required <Container> element <{tag}>")
        else:
            elements[tag] = child

    priv = elements.get("Privileged")
    if priv is not None and priv.text.strip().lower() != "false":
        errors.append(f"{XML_REL}:{priv.line}: <Privileged> must be false, got {priv.text.strip()!r}")

    # Partition <Config> entries by Type.
    configs = xml_root.find_children("Config")
    port_configs = [c for c in configs if c.attrib.get("Type") == "Port"]
    path_configs = [c for c in configs if c.attrib.get("Type") == "Path"]
    var_configs = [c for c in configs if c.attrib.get("Type") == "Variable"]

    if not port_configs:
        errors.append(f"{XML_REL}:{xml_root.line}: template has no <Config Type=\"Port\"> entries")
    if not path_configs:
        errors.append(f"{XML_REL}:{xml_root.line}: template has no <Config Type=\"Path\"> entries")
    if not var_configs:
        errors.append(f"{XML_REL}:{xml_root.line}: template has no <Config Type=\"Variable\"> entries")

    # Read supporting files once.
    readme_text = _read_text(root, README_REL, errors)
    compose_toml_text = _read_text(root, COMPOSE_TOML_REL, errors)
    compose_yaml_text = _read_text(root, COMPOSE_YAML_REL, errors)
    running_md_text = _read_text(root, RUNNING_MD_REL, errors)
    schema_rs_text = _read_text(root, SCHEMA_RS_REL, errors)

    compose_health_ports: list[tuple[int, int]] = []
    compose_mount_dirs: list[tuple[str, int]] = []
    compose_image_repo: tuple[str, int] | None = None
    if compose_yaml_text is not None:
        compose_health_ports, compose_mount_dirs, compose_image_repo = _parse_compose_yaml(compose_yaml_text)

    # 2. Ports: template Port entries vs default listening ports.
    template_ports: set[tuple[int, str]] = set()
    if running_md_text is not None and compose_toml_text is not None:
        doc_ports = _extract_running_md_ports(running_md_text)
        if not doc_ports:
            errors.append(f"{RUNNING_MD_REL}:1: could not find default published ports in '## Container image'")
        default_ports = _apply_compose_toml_overrides(doc_ports, compose_toml_text)
        expected_desc = ", ".join(f"{p}/{proto}" for p, proto in sorted(default_ports))

        for cfg in port_configs:
            target = cfg.attrib.get("Target", "").strip()
            mode = cfg.attrib.get("Mode", "").strip().lower()
            name = cfg.attrib.get("Name", "")
            if not target.isdigit() or not (1 <= int(target) <= 65535):
                errors.append(f"{XML_REL}:{cfg.line}: invalid Port Target {target!r} ({name})")
                continue
            if mode not in ("tcp", "udp"):
                errors.append(f"{XML_REL}:{cfg.line}: invalid Port Mode {mode!r} for port {target} ({name})")
                continue
            pair = (int(target), mode)
            template_ports.add(pair)
            if pair not in default_ports:
                errors.append(
                    f"{XML_REL}:{cfg.line}: Port {pair[0]}/{pair[1]} ({name}) is not a port the "
                    f"default configuration listens on (expected: {expected_desc})"
                )

        for hc_port, hc_line in compose_health_ports:
            if (hc_port, "tcp") not in template_ports:
                errors.append(
                    f"{COMPOSE_YAML_REL}:{hc_line}: Compose healthcheck port {hc_port}/tcp is not "
                    f"declared in {XML_REL}"
                )

    webui = elements.get("WebUI")
    if webui is not None and template_ports:
        for port_match in re.finditer(r"\[PORT:(\d+)\]", webui.text):
            wport = int(port_match.group(1))
            if (wport, "tcp") not in template_ports:
                errors.append(
                    f"{XML_REL}:{webui.line}: <WebUI> references port {wport}/tcp which is not in "
                    f"the template's Port entries"
                )

    # 3. Path mount targets vs Compose bundle, default data_dir in wayline-config, and secret roots.
    allowed_paths: set[str] = {cdir for cdir, _ in compose_mount_dirs}
    data_dir_info = _extract_default_data_dir(schema_rs_text) if schema_rs_text is not None else None
    if schema_rs_text is not None:
        if data_dir_info is None:
            errors.append(f"{SCHEMA_RS_REL}:1: could not find default NodeConfig::data_dir")
        else:
            allowed_paths.add(data_dir_info[0])

    secret_path_file = root / SECRET_PATH_RS_REL
    if secret_path_file.is_file():
        allowed_paths.update(_extract_secret_roots(secret_path_file.read_text(encoding="utf-8")))

    template_paths: set[str] = set()
    for cfg in path_configs:
        raw_target = cfg.attrib.get("Target", "").strip()
        name = cfg.attrib.get("Name", "")
        if not raw_target.startswith("/"):
            errors.append(f"{XML_REL}:{cfg.line}: Path Target must be absolute, got {raw_target!r} ({name})")
            continue
        target = posixpath.normpath(raw_target)
        template_paths.add(target)
        if allowed_paths and target not in allowed_paths:
            allowed_desc = ", ".join(sorted(allowed_paths))
            errors.append(
                f"{XML_REL}:{cfg.line}: Path target {target!r} ({name}) is not used by the Compose "
                f"bundle, crates/wayline-config default data_dir, or secret mount roots "
                f"(known: {allowed_desc})"
            )

    if data_dir_info is not None:
        default_data_dir, data_dir_line = data_dir_info
        if default_data_dir not in template_paths:
            errors.append(
                f"{SCHEMA_RS_REL}:{data_dir_line}: default data_dir {default_data_dir!r} is not "
                f"mounted by {XML_REL}"
            )

    for cdir, cline in compose_mount_dirs:
        if cdir not in template_paths:
            errors.append(
                f"{COMPOSE_YAML_REL}:{cline}: Compose mount target {cdir!r} is not mounted by {XML_REL}"
            )

    # 4. Environment variables vs Rust sources under crates/.
    rust_literals = _scan_rust_string_literals(root / "crates")
    for cfg in var_configs:
        var_name = cfg.attrib.get("Target", "").strip()
        name = cfg.attrib.get("Name", "")
        if not var_name:
            errors.append(f"{XML_REL}:{cfg.line}: empty Variable Target ({name})")
            continue
        if var_name not in rust_literals:
            errors.append(
                f"{XML_REL}:{cfg.line}: environment variable {var_name!r} does not appear in "
                f"Rust sources under crates/"
            )

    # 5a. ExtraParams vs README's "Extra parameters" row.
    extra_elem = elements.get("ExtraParams")
    if extra_elem is not None and readme_text is not None:
        readme_extra = _extract_readme_extra_params(readme_text)
        if readme_extra is None:
            errors.append(f"{README_REL}:1: missing 'Extra parameters' table row")
        else:
            readme_flags_str, readme_line = readme_extra
            if not readme_flags_str.strip():
                errors.append(f"{README_REL}:{readme_line}: 'Extra parameters' row has no backtick-quoted flags")
            else:
                xml_tokens = shlex.split(extra_elem.text.strip())
                readme_tokens = shlex.split(readme_flags_str.strip())
                if xml_tokens != readme_tokens:
                    errors.append(
                        f"{XML_REL}:{extra_elem.line}: ExtraParams flags differ from "
                        f"{README_REL}:{readme_line}: xml={xml_tokens!r} readme={readme_tokens!r}"
                    )

    # 5b. Repository must be ghcr.io/miguellzzz72-source/wayline (with optional tag/digest).
    repo_elem = elements.get("Repository")
    if repo_elem is not None:
        repo_text = repo_elem.text.strip()
        last_slash = repo_text.rfind("/")
        if repo_text.endswith(":") or (":" in repo_text[last_slash + 1 :] and not repo_text.rsplit(":", 1)[1]):
            errors.append(f"{XML_REL}:{repo_elem.line}: Repository has an empty tag: {repo_text!r}")
        else:
            repo_base = _strip_image_tag(repo_text)
            if repo_base != EXPECTED_REPO:
                errors.append(
                    f"{XML_REL}:{repo_elem.line}: Repository must be {EXPECTED_REPO}, got {repo_text!r}"
                )
            if compose_image_repo is not None and compose_image_repo[0] != repo_base:
                errors.append(
                    f"{XML_REL}:{repo_elem.line}: Repository {repo_base!r} differs from "
                    f"{COMPOSE_YAML_REL}:{compose_image_repo[1]} ({compose_image_repo[0]!r})"
                )

    # 5c. Icon must be a 256x256 PNG at the path named in <Icon>.
    icon_elem = elements.get("Icon")
    if icon_elem is not None:
        _check_icon(root, icon_elem, errors)

    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Check the Unraid Docker template for drift.")
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parents[2],
        help="Repository root directory (default: repository containing this script).",
    )
    args = parser.parse_args(argv)
    errors = check_repo(args.root)
    if errors:
        for err in errors:
            print(err, file=sys.stderr)
        return 1
    print("unraid template OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
