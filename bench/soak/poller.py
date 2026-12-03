#!/usr/bin/env python3
"""REQ: OBS-040, OBS-045, OBS-015 (ADR-225) — Service health soak poller.

Polls a Wayline node the way an open Service health page does:
- `GET /api/v1/health/overview?range=6h` every 30 s from the start of the previous read
  (60 s after three consecutive failures, matching `ui/src/lib/health/schedule.ts`),
  strictly one request in flight at a time, with a 30 s request timeout;
- `GET /api/v1/system/health` on the same 30 s cadence (matching `ui/src/lib/health.svelte.ts`);
- every 10 minutes, one read of each of `6h`, `24h`, and `7d` (without duplicating `6h`
  inside the server's 10 s memo window).

Reads only: makes GET requests, reads the bearer token from `--token-file`, and appends one
CSV row per request to `--out`. Never prints or logs the token. Never exits on its own.
"""
from __future__ import annotations

import argparse
import csv
import datetime
import http.client
import json
import os
import pathlib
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

CSV_FIELDS = ("utc_time", "range", "http_status", "response_bytes", "total_ms", "error")

DEFAULT_RANGE = "6h"
SWEEP_RANGES = ("6h", "24h", "7d")
DEFAULT_INTERVAL_S = 30.0
DEFAULT_BACKOFF_S = 60.0
BACKOFF_AFTER = 3
DEFAULT_SWEEP_INTERVAL_S = 600.0
DEFAULT_TIMEOUT_S = 30.0
SIDEBAR_LABEL = "system/health"
MAX_ERROR_CHARS = 240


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
    """Read a bearer token from `path`. Never returns the token in exceptions."""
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


def sanitize_error(text: str, token: str) -> str:
    """Make an error string single-line, bounded, and free of the token."""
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


def _extract_problem_text(body: bytes) -> str:
    if not body:
        return ""
    text = body.decode("utf-8", errors="replace").strip()
    try:
        parsed = json.loads(text)
    except ValueError:
        return text
    if isinstance(parsed, dict):
        parts = [str(parsed[k]) for k in ("title", "detail", "code") if parsed.get(k)]
        if parts:
            return ": ".join(parts)
    return text


def fetch_get(
    opener: urllib.request.OpenerDirector,
    url: str,
    token: str,
    timeout: float,
    label: str,
    clock: Callable[[], float] = time.monotonic,
) -> dict[str, object]:
    """Perform one read-only GET request and return a CSV row dict."""
    req = urllib.request.Request(
        url,
        headers={
            "Accept": "application/json",
            "Authorization": f"Bearer {token}",
        },
        method="GET",
    )
    started_iso = utc_now_iso()
    t0 = clock()
    status = 0
    size = 0
    error = ""
    try:
        with opener.open(req, timeout=timeout) as resp:
            status = int(resp.status)
            body = resp.read()
            size = len(body)
        if status == 200:
            try:
                json.loads(body.decode("utf-8"))
            except (UnicodeDecodeError, ValueError) as exc:
                error = sanitize_error(f"invalid JSON: {exc}", token)
        else:
            error = sanitize_error(f"HTTP {status}", token)
    except urllib.error.HTTPError as exc:
        status = int(exc.code)
        try:
            body = exc.read()
        except Exception:  # noqa: BLE001
            body = b""
        size = len(body)
        detail = _extract_problem_text(body) or str(exc.reason)
        error = sanitize_error(f"HTTP {status}: {detail}", token)
    except urllib.error.URLError as exc:
        error = sanitize_error(f"network error: {exc.reason}", token)
    except (TimeoutError, OSError, http.client.HTTPException, ssl.SSLError) as exc:
        error = sanitize_error(f"{type(exc).__name__}: {exc}", token)
    elapsed_ms = max(0.0, (clock() - t0) * 1000.0)
    return {
        "utc_time": started_iso,
        "range": label,
        "http_status": status,
        "response_bytes": size,
        "total_ms": f"{elapsed_ms:.2f}",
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


def run_poller(
    base_url: str,
    token_file: pathlib.Path,
    out_path: pathlib.Path,
    *,
    insecure: bool = False,
    interval: float = DEFAULT_INTERVAL_S,
    backoff_interval: float = DEFAULT_BACKOFF_S,
    sweep_interval: float = DEFAULT_SWEEP_INTERVAL_S,
    timeout: float = DEFAULT_TIMEOUT_S,
    default_range: str = DEFAULT_RANGE,
    sweep_on_first: bool = True,
    max_ticks: int | None = None,
    clock: Callable[[], float] = time.monotonic,
    wait_fn: Callable[[float], bool] | None = None,
    stop_event: threading.Event | None = None,
    err_stream: TextIO | None = None,
) -> None:
    """Run the soak polling loop until `stop_event` is set or `max_ticks` ticks complete."""
    token = read_token(token_file)
    base = base_url.rstrip("/")
    opener = build_opener(insecure)
    err_out = err_stream if err_stream is not None else sys.stderr
    warn_token_permissions(token_file, err_out)
    stop = stop_event if stop_event is not None else threading.Event()
    wait = wait_fn if wait_fn is not None else stop.wait

    fh, writer = _open_csv_append(out_path)
    try:
        consecutive_failures = 0
        last_sweep: float | None = None
        ticks = 0

        while not stop.is_set():
            tick_start = clock()
            do_sweep = (
                (last_sweep is None and sweep_on_first)
                or (last_sweep is not None and tick_start - last_sweep >= sweep_interval)
            )
            if do_sweep:
                ranges = [default_range] + [r for r in SWEEP_RANGES if r != default_range]
                last_sweep = tick_start
            else:
                if last_sweep is None:
                    last_sweep = tick_start
                ranges = [default_range]

            for r in ranges:
                if stop.is_set():
                    break
                url = f"{base}/api/v1/health/overview?{urllib.parse.urlencode({'range': r})}"
                row = fetch_get(opener, url, token, timeout, r, clock=clock)
                writer.writerow(row)
                fh.flush()
                ok = row["http_status"] == 200 and not row["error"]
                if r == default_range:
                    consecutive_failures = 0 if ok else consecutive_failures + 1
                if not ok:
                    err_out.write(
                        f"{row['utc_time']} poller error range={r} status={row['http_status']} {row['error']}\n"
                    )
                    err_out.flush()

            if not stop.is_set():
                health_url = f"{base}/api/v1/system/health"
                hrow = fetch_get(opener, health_url, token, timeout, SIDEBAR_LABEL, clock=clock)
                writer.writerow(hrow)
                fh.flush()
                if hrow["http_status"] != 200 or hrow["error"]:
                    err_out.write(
                        f"{hrow['utc_time']} poller error range={SIDEBAR_LABEL} "
                        f"status={hrow['http_status']} {hrow['error']}\n"
                    )
                    err_out.flush()

            ticks += 1
            if max_ticks is not None and ticks >= max_ticks:
                break

            gap = backoff_interval if consecutive_failures >= BACKOFF_AFTER else interval
            delay = max(0.0, tick_start + gap - clock())
            if wait(delay):
                break
    finally:
        fh.close()


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Poll a Wayline node like an open Service health page and log to CSV.",
        allow_abbrev=False,
    )
    p.add_argument(
        "--base-url",
        required=True,
        help="Node API base URL, e.g. https://192.0.2.10:8443",
    )
    p.add_argument(
        "--token-file",
        required=True,
        type=pathlib.Path,
        help="File containing the bearer token (one line; never passed on the command line).",
    )
    p.add_argument(
        "--out",
        required=True,
        type=pathlib.Path,
        help="CSV output path (appended to across restarts).",
    )
    p.add_argument(
        "--insecure",
        action="store_true",
        help="Skip TLS certificate verification (for self-signed certificates).",
    )
    p.add_argument(
        "--interval",
        type=float,
        default=DEFAULT_INTERVAL_S,
        help=f"Seconds between poll starts (default: {DEFAULT_INTERVAL_S:g}).",
    )
    p.add_argument(
        "--sweep-interval",
        type=float,
        default=DEFAULT_SWEEP_INTERVAL_S,
        help=f"Seconds between 6h/24h/7d sweeps (default: {DEFAULT_SWEEP_INTERVAL_S:g}).",
    )
    p.add_argument(
        "--timeout",
        type=float,
        default=DEFAULT_TIMEOUT_S,
        help=f"Per-request timeout in seconds (default: {DEFAULT_TIMEOUT_S:g}).",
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
        run_poller(
            base_url=args.base_url,
            token_file=args.token_file,
            out_path=args.out,
            insecure=args.insecure,
            interval=args.interval,
            sweep_interval=args.sweep_interval,
            timeout=args.timeout,
            stop_event=stop,
        )
    except ValueError as exc:
        sys.stderr.write(f"error: {exc}\n")
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
