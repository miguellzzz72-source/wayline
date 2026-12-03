#!/usr/bin/env python3
"""REQ: OBS-040, OBS-045 (ADR-225) — Service health soak memory and rollups.db sampler.

Every 5 minutes, records the node's memory and `rollups.db` size to an append-only CSV.

Two mutually exclusive modes:
- `--metrics-url URL`: GETs the node's Prometheus `/metrics` endpoint and reads
  `wayline_resident_memory_bytes`. Wayline does not currently export a Prometheus
  metric for `VmHWM` or for `rollups.db` size (`wayline_data_bytes` covers only `qlog`
  and `snapshots`), so those columns stay blank with a plain note.
- `--local`: runs on the node as an ordinary user, reading `VmRSS` and `VmHWM` of the
  `wayline` process from `/proc/<pid>/status` and stat'ing `rollups.db` (and
  `rollups.db-wal` if present) when readable, saying plainly when it is not.

Read-only: makes GET requests or reads `/proc` and file metadata only. Never prints or
logs any bearer token. Never exits on its own.
"""
from __future__ import annotations

import argparse
import csv
import datetime
import http.client
import math
import os
import pathlib
import re
import signal
import ssl
import stat
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Callable, TextIO

CSV_FIELDS = (
    "utc_time",
    "mode",
    "pid",
    "rss_bytes",
    "hwm_bytes",
    "rollups_db_bytes",
    "rollups_wal_bytes",
    "rollups_note",
    "error",
)

DEFAULT_INTERVAL_S = 300.0
DEFAULT_TIMEOUT_S = 30.0
DEFAULT_PROCESS_NAME = "wayline"
DEFAULT_ROLLUPS_DB = pathlib.Path("/var/lib/wayline/rollups.db")
MAX_ERROR_CHARS = 240

_METRIC_LINE_RE = re.compile(
    r"^([a-zA-Z_:][a-zA-Z0-9_:]*)(?:\{([^}]*)\})?\s+([+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?|[+-]?Inf|NaN)(?:\s+\S+)?$"
)
_LABEL_RE = re.compile(r'([a-zA-Z_][a-zA-Z0-9_]*)="((?:\\.|[^"\\])*)"')
_STATUS_KB_RE = re.compile(r"^(VmRSS|VmHWM):\s+(\d+)\s+kB\b", re.MULTILINE)


class _SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Strip Authorization if a redirect changes scheme or host."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        new_req = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new_req is None:
            return None
        old_p = urllib.parse.urlsplit(req.full_url)
        new_p = urllib.parse.urlsplit(new_req.full_url)
        if (old_p.scheme, old_p.netloc) != (new_p.scheme, new_p.netloc):
            new_req.remove_header("Authorization")
            new_req.remove_header("authorization")
        return new_req


def utc_now_iso() -> str:
    now = datetime.datetime.now(datetime.timezone.utc)
    return now.strftime("%Y-%m-%dT%H:%M:%S.") + f"{now.microsecond // 1000:03d}Z"


def read_token(path: pathlib.Path) -> str:
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise ValueError(f"cannot read token file {path}: {exc.strerror or exc}") from None
    token = raw.strip()
    if not token:
        raise ValueError(f"token file {path} is empty")
    if "\n" in token or "\r" in token:
        raise ValueError(f"token file {path} contains multiple lines")
    return token


def warn_token_permissions(path: pathlib.Path, err_out: TextIO) -> None:
    """Warn once on stderr if `path` is accessible by group or others; never fatal."""
    try:
        mode = stat.S_IMODE(path.stat().st_mode)
    except OSError:
        return
    if mode & (stat.S_IRWXG | stat.S_IRWXO):
        safe_path = " ".join(str(path).splitlines())
        err_out.write(
            f"warning: token file {safe_path} has mode {mode:04o} "
            f"(accessible by group or others); run: chmod 600 {safe_path}\n"
        )
        err_out.flush()


def sanitize_error(text: str, token: str = "") -> str:
    cleaned = " ".join(text.replace("\r", " ").replace("\n", " ").split())
    if token and token in cleaned:
        cleaned = cleaned.replace(token, "[REDACTED]")
    if len(cleaned) > MAX_ERROR_CHARS:
        cleaned = cleaned[: MAX_ERROR_CHARS - 3] + "..."
    return cleaned


def make_ssl_context(insecure: bool) -> ssl.SSLContext:
    if insecure:
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
        return ctx
    return ssl.create_default_context()


def build_opener(insecure: bool) -> urllib.request.OpenerDirector:
    ctx = make_ssl_context(insecure)
    return urllib.request.build_opener(
        _SafeRedirectHandler(),
        urllib.request.HTTPSHandler(context=ctx),
    )


def parse_prometheus_metrics(text: str) -> tuple[int | None, int | None]:
    """Extract (rss_bytes, rollups_db_bytes) from Prometheus text exposition."""
    rss_bytes: int | None = None
    rollups_bytes: int | None = None
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        m = _METRIC_LINE_RE.match(line)
        if not m:
            continue
        name, label_str, val_str = m.group(1), m.group(2) or "", m.group(3)
        try:
            val = float(val_str)
        except ValueError:
            continue
        if not math.isfinite(val) or val < 0:
            continue
        if name == "wayline_resident_memory_bytes" and not label_str.strip():
            rss_bytes = int(round(val))
        elif name == "wayline_data_bytes":
            labels = dict(_LABEL_RE.findall(label_str))
            if labels.get("kind") == "rollups":
                rollups_bytes = int(round(val))
    return rss_bytes, rollups_bytes


def sample_metrics(
    opener: urllib.request.OpenerDirector,
    metrics_url: str,
    timeout: float,
    token: str = "",
) -> dict[str, object]:
    """Take one sample by GETting a node's `/metrics` endpoint."""
    headers = {"Accept": "text/plain"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(metrics_url, headers=headers, method="GET")
    ts = utc_now_iso()
    rss: int | None = None
    rollups: int | None = None
    rollups_note = ""
    error = ""
    try:
        with opener.open(req, timeout=timeout) as resp:
            body = resp.read().decode("utf-8", errors="replace")
            if resp.status != 200:
                error = sanitize_error(f"HTTP {resp.status}", token)
            else:
                rss, rollups = parse_prometheus_metrics(body)
                if rss is None:
                    error = "wayline_resident_memory_bytes not found in /metrics"
                if rollups is None:
                    rollups_note = (
                        "no Prometheus metric for rollups.db size "
                        "(wayline_data_bytes only exposes qlog and snapshots)"
                    )
    except urllib.error.HTTPError as exc:
        try:
            body = exc.read().decode("utf-8", errors="replace").strip()
        except Exception:  # noqa: BLE001
            body = ""
        detail = body or str(exc.reason)
        error = sanitize_error(f"HTTP {exc.code}: {detail}", token)
    except urllib.error.URLError as exc:
        error = sanitize_error(f"network error: {exc.reason}", token)
    except (TimeoutError, OSError, http.client.HTTPException, ssl.SSLError) as exc:
        error = sanitize_error(f"{type(exc).__name__}: {exc}", token)

    return {
        "utc_time": ts,
        "mode": "metrics",
        "pid": "",
        "rss_bytes": "" if rss is None else rss,
        "hwm_bytes": "",
        "rollups_db_bytes": "" if rollups is None else rollups,
        "rollups_wal_bytes": "",
        "rollups_note": rollups_note,
        "error": error,
    }


def find_process_pid(proc_dir: pathlib.Path, process_name: str) -> int | None:
    """Find the PID of `process_name` under `proc_dir` (read-only)."""
    self_pid = os.getpid()
    matches: list[tuple[int, bool]] = []
    try:
        entries = list(proc_dir.iterdir())
    except OSError:
        return None
    for entry in entries:
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid == self_pid:
            continue
        comm = ""
        try:
            comm = (entry / "comm").read_text(encoding="utf-8", errors="replace").strip()
        except OSError:
            pass
        argv: list[str] = []
        try:
            raw_cmd = (entry / "cmdline").read_bytes()
            if raw_cmd:
                argv = [p.decode("utf-8", errors="replace") for p in raw_cmd.split(b"\x00") if p]
        except OSError:
            pass
        is_match = comm == process_name or (bool(argv) and os.path.basename(argv[0]) == process_name)
        if is_match:
            has_run = "run" in argv[1:]
            matches.append((pid, has_run))
    if not matches:
        return None
    # Prefer a process invoked as `wayline run`, otherwise the lowest PID.
    matches.sort(key=lambda item: (not item[1], item[0]))
    return matches[0][0]


def read_proc_memory(proc_dir: pathlib.Path, pid: int) -> tuple[int | None, int | None, str]:
    """Read (VmRSS_bytes, VmHWM_bytes, error) from `<proc_dir>/<pid>/status`."""
    status_path = proc_dir / str(pid) / "status"
    try:
        text = status_path.read_text(encoding="utf-8", errors="replace")
    except PermissionError:
        return None, None, f"cannot read {status_path}: permission denied"
    except FileNotFoundError:
        return None, None, f"process {pid} disappeared before status read"
    except OSError as exc:
        return None, None, sanitize_error(f"cannot read {status_path}: {exc.strerror or exc}")
    found = {k: int(v) * 1024 for k, v in _STATUS_KB_RE.findall(text)}
    rss = found.get("VmRSS")
    hwm = found.get("VmHWM")
    if rss is None and hwm is None:
        return None, None, f"VmRSS and VmHWM missing in {status_path}"
    return rss, hwm, ""


def read_rollups_size(rollups_db: pathlib.Path) -> tuple[int | None, int | None, str]:
    """Stat `rollups.db` (and optional `-wal`) without modifying anything."""
    try:
        db_size = rollups_db.stat().st_size
    except PermissionError:
        return None, None, f"rollups.db not readable (permission denied): {rollups_db}"
    except FileNotFoundError:
        return None, None, f"rollups.db not found: {rollups_db}"
    except OSError as exc:
        return None, None, sanitize_error(f"rollups.db not readable ({exc.strerror or exc}): {rollups_db}")

    wal_path = pathlib.Path(f"{rollups_db}-wal")
    try:
        wal_size = wal_path.stat().st_size
    except FileNotFoundError:
        wal_size = 0
    except OSError as exc:
        return db_size, None, sanitize_error(f"rollups.db-wal not readable ({exc.strerror or exc}): {wal_path}")

    return db_size, wal_size, ""


def sample_local(
    proc_dir: pathlib.Path,
    rollups_db: pathlib.Path,
    *,
    pid: int | None = None,
    process_name: str = DEFAULT_PROCESS_NAME,
) -> dict[str, object]:
    """Take one local sample from `/proc` and `rollups.db` metadata."""
    ts = utc_now_iso()
    target_pid = pid if pid is not None else find_process_pid(proc_dir, process_name)
    rss: int | None = None
    hwm: int | None = None
    error = ""
    if target_pid is None:
        error = f"process '{process_name}' not found in {proc_dir}"
    else:
        rss, hwm, error = read_proc_memory(proc_dir, target_pid)

    db_bytes, wal_bytes, rollups_note = read_rollups_size(rollups_db)
    return {
        "utc_time": ts,
        "mode": "local",
        "pid": "" if target_pid is None else target_pid,
        "rss_bytes": "" if rss is None else rss,
        "hwm_bytes": "" if hwm is None else hwm,
        "rollups_db_bytes": "" if db_bytes is None else db_bytes,
        "rollups_wal_bytes": "" if wal_bytes is None else wal_bytes,
        "rollups_note": rollups_note,
        "error": error,
    }


def _open_csv_append(path: pathlib.Path) -> tuple[TextIO, csv.DictWriter]:
    path.parent.mkdir(parents=True, exist_ok=True)
    need_header = not path.exists() or path.stat().st_size == 0
    need_newline = False
    if not need_header:
        with path.open("rb") as rf:
            rf.seek(-1, os.SEEK_END)
            need_newline = rf.read(1) != b"\n"
    fh = path.open("a", encoding="utf-8", newline="")
    if need_newline:
        fh.write("\n")
    writer = csv.DictWriter(fh, fieldnames=CSV_FIELDS, lineterminator="\n")
    if need_header:
        writer.writeheader()
        fh.flush()
    return fh, writer


def run_sampler(
    out_path: pathlib.Path,
    *,
    metrics_url: str | None = None,
    local: bool = False,
    token_file: pathlib.Path | None = None,
    insecure: bool = False,
    proc_dir: pathlib.Path = pathlib.Path("/proc"),
    pid: int | None = None,
    process_name: str = DEFAULT_PROCESS_NAME,
    rollups_db: pathlib.Path = DEFAULT_ROLLUPS_DB,
    interval: float = DEFAULT_INTERVAL_S,
    timeout: float = DEFAULT_TIMEOUT_S,
    max_samples: int | None = None,
    clock: Callable[[], float] = time.monotonic,
    wait_fn: Callable[[float], bool] | None = None,
    stop_event: threading.Event | None = None,
    err_stream: TextIO | None = None,
) -> None:
    """Run the 5-minute soak sampler until `stop_event` is set or `max_samples` are taken."""
    if bool(metrics_url) == bool(local):
        raise ValueError("choose exactly one of --metrics-url or --local")
    token = read_token(token_file) if token_file is not None else ""
    opener = build_opener(insecure) if metrics_url else None
    err_out = err_stream if err_stream is not None else sys.stderr
    if token_file is not None:
        warn_token_permissions(token_file, err_out)
    stop = stop_event if stop_event is not None else threading.Event()
    wait = wait_fn if wait_fn is not None else stop.wait

    fh, writer = _open_csv_append(out_path)
    try:
        samples = 0
        last_rollups_note = ""
        while not stop.is_set():
            tick_start = clock()
            if metrics_url and opener is not None:
                row = sample_metrics(opener, metrics_url, timeout, token=token)
            else:
                row = sample_local(proc_dir, rollups_db, pid=pid, process_name=process_name)
            writer.writerow(row)
            fh.flush()

            note = str(row["rollups_note"])
            if note and note != last_rollups_note:
                err_out.write(f"{row['utc_time']} sampler note: {note}\n")
                err_out.flush()
                last_rollups_note = note
            if row["error"]:
                err_out.write(f"{row['utc_time']} sampler error: {row['error']}\n")
                err_out.flush()

            samples += 1
            if max_samples is not None and samples >= max_samples:
                break

            delay = max(0.0, tick_start + interval - clock())
            if wait(delay):
                break
    finally:
        fh.close()


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Sample Wayline memory and rollups.db size every 5 minutes to CSV.",
        allow_abbrev=False,
    )
    mode = p.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--metrics-url",
        help="Node Prometheus metrics URL, e.g. http://192.0.2.10:9153/metrics",
    )
    mode.add_argument(
        "--local",
        action="store_true",
        help="Run locally on the node: read /proc/<pid>/status and stat rollups.db.",
    )
    p.add_argument(
        "--out",
        required=True,
        type=pathlib.Path,
        help="CSV output path (appended to across restarts).",
    )
    p.add_argument(
        "--token-file",
        type=pathlib.Path,
        help="Optional bearer token file when scraping /metrics on the authenticated API port.",
    )
    p.add_argument(
        "--insecure",
        action="store_true",
        help="Skip TLS certificate verification when using --metrics-url over HTTPS.",
    )
    p.add_argument(
        "--rollups-db",
        type=pathlib.Path,
        default=DEFAULT_ROLLUPS_DB,
        help=f"Path to rollups.db in --local mode (default: {DEFAULT_ROLLUPS_DB}).",
    )
    p.add_argument(
        "--proc-dir",
        type=pathlib.Path,
        default=pathlib.Path("/proc"),
        help="Proc filesystem root in --local mode (default: /proc).",
    )
    p.add_argument(
        "--pid",
        type=int,
        default=None,
        help="Explicit wayline PID in --local mode (default: auto-discover by process name).",
    )
    p.add_argument(
        "--process-name",
        default=DEFAULT_PROCESS_NAME,
        help=f"Process name to find in --local mode (default: {DEFAULT_PROCESS_NAME}).",
    )
    p.add_argument(
        "--interval",
        type=float,
        default=DEFAULT_INTERVAL_S,
        help=f"Seconds between sample starts (default: {DEFAULT_INTERVAL_S:g}).",
    )
    p.add_argument(
        "--timeout",
        type=float,
        default=DEFAULT_TIMEOUT_S,
        help=f"HTTP timeout in seconds for --metrics-url (default: {DEFAULT_TIMEOUT_S:g}).",
    )
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    stop = threading.Event()

    def _handle_signal(_signum, _frame):
        stop.set()

    signal.signal(signal.SIGINT, _handle_signal)
    signal.signal(signal.SIGTERM, _handle_signal)

    try:
        run_sampler(
            out_path=args.out,
            metrics_url=args.metrics_url,
            local=args.local,
            token_file=args.token_file,
            insecure=args.insecure,
            proc_dir=args.proc_dir,
            pid=args.pid,
            process_name=args.process_name,
            rollups_db=args.rollups_db,
            interval=args.interval,
            timeout=args.timeout,
            stop_event=stop,
        )
    except ValueError as exc:
        sys.stderr.write(f"error: {exc}\n")
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
