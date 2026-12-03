#!/usr/bin/env python3
"""REQ: OBS-040, OBS-045, OBS-015 (ADR-225) — tests for the Service health soak tooling
(`bench/soak/poller.py`, `bench/soak/sampler.py`, `bench/soak/summarize.py`).

Uses only the Python standard library: a local mock HTTP server for overview, sidebar health,
and `/metrics` endpoints, and a temporary fake `/proc` directory for `--local` sampling.

  python3 bench/test_soak.py -v
"""
from __future__ import annotations

import contextlib
import csv
import http.server
import io
import json
import os
import pathlib
import socketserver
import sys
import tempfile
import threading
import time
import unittest
import urllib.parse

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from soak import poller  # noqa: E402


class _ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class _MockServer:
    """Controllable local HTTP server for poller and sampler tests."""

    def __init__(self, handler):
        self._handler = handler
        self.requests: list[dict] = []
        self.in_flight = 0
        self.max_in_flight = 0
        self._lock = threading.Lock()
        outer = self

        class _H(http.server.BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802
                with outer._lock:
                    outer.in_flight += 1
                    if outer.in_flight > outer.max_in_flight:
                        outer.max_in_flight = outer.in_flight
                try:
                    parsed = urllib.parse.urlsplit(self.path)
                    query = urllib.parse.parse_qs(parsed.query)
                    rec = {
                        "method": "GET",
                        "path": parsed.path,
                        "query": query,
                        "raw_path": self.path,
                        "auth": self.headers.get("Authorization"),
                        "accept": self.headers.get("Accept"),
                        "cache_control": self.headers.get("Cache-Control"),
                    }
                    with outer._lock:
                        outer.requests.append(rec)
                    status, body, content_type = outer._handler(rec)
                    data = body.encode("utf-8") if isinstance(body, str) else body
                    self.send_response(status)
                    self.send_header("Content-Type", content_type)
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    try:
                        self.wfile.write(data)
                    except (BrokenPipeError, ConnectionResetError):
                        pass
                finally:
                    with outer._lock:
                        outer.in_flight -= 1

            def log_message(self, format, *args):  # noqa: A002
                pass

        self.httpd = _ThreadingHTTPServer(("127.0.0.1", 0), _H)
        self.port = self.httpd.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self._thread.start()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()
        self._thread.join(timeout=5)


def _fake_overview(range_name: str) -> str:
    return json.dumps({
        "generatedAt": "2026-12-02T00:00:00Z",
        "generatedUnixSeconds": 1796169600,
        "range": range_name,
        "detail": "full",
        "fromUnixSeconds": 1796148000,
        "toUnixSeconds": 1796169600,
        "stepSeconds": 300,
        "times": [1796148000, 1796148300],
        "status": {"level": "healthy", "headline": {"code": "all_healthy", "text": "healthy"}, "reasons": []},
        "signals": {},
        "series": {"answers": [10, 12]},
        "nodes": [],
        "upstreams": [],
        "events": [],
        "checks": [],
        "missingNodes": [],
    })


def _fake_health() -> str:
    return json.dumps({"level": "healthy", "reasons": []})


class PollerTests(unittest.TestCase):
    def test_obs_045_poller_reads_overview_and_sidebar_health_one_in_flight(self):
        secret = "tt_test_secret_token_do_not_leak"

        def handle(req):
            if req["auth"] != f"Bearer {secret}":
                return 401, json.dumps({"title": "Unauthorized"}), "application/problem+json"
            if req["path"] == "/api/v1/health/overview":
                r = req["query"].get("range", ["6h"])[0]
                return 200, _fake_overview(r), "application/json"
            if req["path"] == "/api/v1/system/health":
                return 200, _fake_health(), "application/json"
            return 404, "not found", "text/plain"

        srv = _MockServer(handle)
        self.addCleanup(srv.close)
        with tempfile.TemporaryDirectory() as td:
            tok = pathlib.Path(td) / "token"
            tok.write_text(f"{secret}\n", encoding="utf-8")
            out = pathlib.Path(td) / "poller.csv"

            # First tick triggers the 10-minute sweep (6h, 24h, 7d) + sidebar system/health.
            # Second tick (before 10 minutes) reads only default 6h + sidebar system/health.
            # Third tick (at/after sweep_interval) triggers the sweep again.
            clock_now = [0.0]

            def fake_clock():
                return clock_now[0]

            def fake_wait(sec):
                clock_now[0] += sec
                return False

            poller.run_poller(
                base_url=srv.base_url,
                token_file=tok,
                out_path=out,
                interval=30.0,
                sweep_interval=60.0,
                timeout=5.0,
                max_ticks=3,
                clock=fake_clock,
                wait_fn=fake_wait,
            )

            self.assertEqual(srv.max_in_flight, 1)
            raw_csv = out.read_text(encoding="utf-8")
            self.assertNotIn(secret, raw_csv)
            rows = list(csv.DictReader(io.StringIO(raw_csv)))
            # Tick 1 (t=0): 6h, 24h, 7d, system/health (4)
            # Tick 2 (t=30): 6h, system/health (2)
            # Tick 3 (t=60): 6h, 24h, 7d, system/health (4)
            self.assertEqual(
                [r["range"] for r in rows],
                ["6h", "24h", "7d", "system/health", "6h", "system/health", "6h", "24h", "7d", "system/health"],
            )
            for row in rows:
                self.assertEqual(row["http_status"], "200")
                self.assertGreater(int(row["response_bytes"]), 0)
                self.assertGreaterEqual(float(row["total_ms"]), 0.0)
                self.assertEqual(row["error"], "")
                self.assertTrue(row["utc_time"].endswith("Z"))
            for req in srv.requests:
                self.assertIsNone(req["cache_control"])
                self.assertEqual(req["accept"], "application/json")
            self.assertEqual(srv.requests[0]["raw_path"], "/api/v1/health/overview?range=6h")
            self.assertEqual(srv.requests[1]["raw_path"], "/api/v1/health/overview?range=24h")
            self.assertEqual(srv.requests[2]["raw_path"], "/api/v1/health/overview?range=7d")
            self.assertEqual(srv.requests[3]["raw_path"], "/api/v1/system/health")

    def test_obs_045_poller_logs_failures_backs_off_after_three_and_redacts_token(self):
        secret = "tt_very_secret_abc123"
        calls = {"overview": 0}

        def handle(req):
            if req["path"] == "/api/v1/health/overview":
                calls["overview"] += 1
                if calls["overview"] <= 3:
                    # Echo token in body to prove redaction.
                    return 503, f"backend busy for {secret}", "text/plain"
                return 200, _fake_overview("6h"), "application/json"
            return 200, _fake_health(), "application/json"

        srv = _MockServer(handle)
        self.addCleanup(srv.close)
        with tempfile.TemporaryDirectory() as td:
            tok = pathlib.Path(td) / "token"
            tok.write_text(secret, encoding="utf-8")
            out = pathlib.Path(td) / "poller.csv"

            waits: list[float] = []
            clock_now = [0.0]

            def fake_clock():
                return clock_now[0]

            def fake_wait(sec):
                waits.append(sec)
                clock_now[0] += sec
                return False

            stderr_buf = io.StringIO()
            poller.run_poller(
                base_url=srv.base_url,
                token_file=tok,
                out_path=out,
                interval=30.0,
                backoff_interval=60.0,
                sweep_interval=3600.0,
                timeout=5.0,
                max_ticks=5,
                clock=fake_clock,
                wait_fn=fake_wait,
                err_stream=stderr_buf,
                sweep_on_first=False,
            )

            raw_csv = out.read_text(encoding="utf-8")
            self.assertNotIn(secret, raw_csv)
            self.assertNotIn(secret, stderr_buf.getvalue())
            rows = list(csv.DictReader(io.StringIO(raw_csv)))
            ov_rows = [r for r in rows if r["range"] == "6h"]
            self.assertEqual([r["http_status"] for r in ov_rows], ["503", "503", "503", "200", "200"])
            self.assertIn("[REDACTED]", ov_rows[0]["error"])
            # Gaps: after 1st fail -> ~30s, 2nd fail -> ~30s, 3rd fail -> ~60s, 4th ok -> ~30s.
            self.assertEqual(len(waits), 4)
            self.assertAlmostEqual(waits[0], 30.0, delta=0.5)
            self.assertAlmostEqual(waits[1], 30.0, delta=0.5)
            self.assertAlmostEqual(waits[2], 60.0, delta=0.5)
            self.assertAlmostEqual(waits[3], 30.0, delta=0.5)

    def test_obs_045_poller_records_timeout_and_continues(self):
        secret = "tt_timeout_token"
        release = threading.Event()

        def handle(req):
            if req["path"] == "/api/v1/health/overview":
                release.wait(timeout=2.0)
            return 200, _fake_health(), "application/json"

        srv = _MockServer(handle)
        self.addCleanup(lambda: (release.set(), srv.close()))
        with tempfile.TemporaryDirectory() as td:
            tok = pathlib.Path(td) / "token"
            tok.write_text(secret, encoding="utf-8")
            out = pathlib.Path(td) / "poller.csv"

            poller.run_poller(
                base_url=srv.base_url,
                token_file=tok,
                out_path=out,
                interval=0.01,
                sweep_interval=3600.0,
                timeout=0.15,
                max_ticks=1,
                sweep_on_first=False,
                err_stream=io.StringIO(),
            )
            release.set()
            with out.open(encoding="utf-8") as fh:
                rows = list(csv.DictReader(fh))
            self.assertEqual(len(rows), 2)
            self.assertEqual(rows[0]["range"], "6h")
            self.assertEqual(rows[0]["http_status"], "0")
            self.assertTrue(rows[0]["error"])
            self.assertEqual(rows[1]["range"], "system/health")
            self.assertEqual(rows[1]["http_status"], "200")

    def test_obs_045_poller_appends_across_restarts_without_duplicate_header(self):
        secret = "tt_restart_token"

        def handle(req):
            if req["path"] == "/api/v1/health/overview":
                return 200, _fake_overview("6h"), "application/json"
            return 200, _fake_health(), "application/json"

        srv = _MockServer(handle)
        self.addCleanup(srv.close)
        with tempfile.TemporaryDirectory() as td:
            tok = pathlib.Path(td) / "token"
            tok.write_text(secret, encoding="utf-8")
            out = pathlib.Path(td) / "poller.csv"

            for _ in range(2):
                poller.run_poller(
                    base_url=srv.base_url,
                    token_file=tok,
                    out_path=out,
                    interval=0.01,
                    sweep_interval=3600.0,
                    timeout=5.0,
                    max_ticks=1,
                    sweep_on_first=False,
                )

            lines = out.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(lines), 5)  # 1 header + 4 rows
            self.assertEqual(lines[0], ",".join(poller.CSV_FIELDS))
            self.assertEqual(sum(1 for l in lines if l.startswith("utc_time,")), 1)

    def test_obs_045_poller_rejects_cli_token_flag_and_empty_token_file(self):
        with tempfile.TemporaryDirectory() as td:
            empty = pathlib.Path(td) / "empty"
            empty.write_text("   \n", encoding="utf-8")
            with self.assertRaises(ValueError):
                poller.read_token(empty)
            with contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit):
                    poller.parse_args(["--base-url", "http://127.0.0.1:8080", "--token", "nope", "--out", "x.csv"])


if __name__ == "__main__":
    unittest.main()
