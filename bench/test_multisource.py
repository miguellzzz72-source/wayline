#!/usr/bin/env python3
"""REQ: OBS-041 (T33.2) — tests of the multi-source sender (multisource.py).

  python3 bench/test_multisource.py -v

Linux only (the sender forks and uses epoll). Each test that sends talks to a UDP server of its own
on loopback (it answers every datagram with itself), so nothing here needs the resolver.
"""

import os
import pathlib
import random
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from multiprocessing import active_children
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import multisource  # noqa: E402

SENDER = [sys.executable, str(HERE / "multisource.py")]


class Echo:
    """A UDP server that answers each datagram with the same bytes, except a share of them (chosen
    by a generator with a fixed seed, so no source is starved by the order they arrive in)."""

    def __init__(self, drop_share=0.0):
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.settimeout(0.2)
        self.port = self.sock.getsockname()[1]
        self.drop_share = drop_share
        self.rng = random.Random(7)
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    def _serve(self):
        while not self.stopping.is_set():
            try:
                data, addr = self.sock.recvfrom(4096)
            except socket.timeout:
                continue
            if self.rng.random() < self.drop_share:
                continue
            self.sock.sendto(data, addr)

    def close(self):
        self.stopping.set()
        self.thread.join(2)
        self.sock.close()


def sender(port, *args, timeout=120):
    """The command-line sender against a server on `port`: (exit status, stdout, stderr)."""
    p = subprocess.run([*SENDER, "--target", f"127.0.0.1:{port}", *args], capture_output=True, text=True,
                       timeout=timeout)
    return p.returncode, p.stdout, p.stderr


def result(**over):
    """A sender result of a run that went well, with `over` changed."""
    r = {"sources_requested": 8, "sources_sent": 8, "sources_answered": 8, "errors": 0, "rate": 1000.0,
         "sent_qps": 1000.0, "lag_max_ms": 2.0, "loss_pct": 0.0}
    r.update(over)
    return r


class Strict(unittest.TestCase):
    def setUp(self):
        self.echo = Echo()
        self.addCleanup(self.echo.close)

    def test_obs_041_strict_passes_a_run_that_is_a_measurement(self):
        rc, out, err = sender(self.echo.port, "--sources", "4", "--rate", "400", "--duration", "2",
                              "--workers", "2", "--strict")
        self.assertEqual(rc, 0, err)

    def test_obs_041_strict_fails_a_rate_that_was_not_reached(self):
        # Three million a second from one process is more than Python sends: the rate, the lag and
        # the loss say so, and `--strict` fails; the knobs relax each limit.
        args = ["--sources", "2", "--rate", "3000000", "--duration", "1", "--workers", "1", "--strict"]
        rc, out, err = sender(self.echo.port, *args)
        self.assertEqual(rc, 1, err)
        self.assertIn("under 99% of the", err)
        self.assertIn("behind its schedule", err)
        rc, out, err = sender(self.echo.port, *args, "--min-rate-pct", "0.001", "--max-lag-ms", "1e12",
                              "--max-loss-pct", "100")
        for said in ("under", "behind its schedule", "got no reply"):
            self.assertNotIn(said, err, "the limits were moved")

    def test_obs_041_strict_fails_on_loss(self):
        lossy = Echo(drop_share=0.5)
        self.addCleanup(lossy.close)
        args = ["--sources", "4", "--rate", "400", "--duration", "2", "--workers", "2", "--strict"]
        rc, out, err = sender(lossy.port, *args)
        self.assertEqual(rc, 1, err)
        self.assertIn("got no reply", err)
        rc, out, err = sender(lossy.port, *args, "--max-loss-pct", "60")
        self.assertEqual(rc, 0, err)

    def test_obs_041_without_strict_the_run_is_judged_only_by_whether_anything_answered(self):
        rc, out, err = sender(self.echo.port, "--sources", "2", "--rate", "3000000", "--duration", "1",
                              "--workers", "1")
        self.assertEqual(rc, 0, err)

    def test_obs_041_strict_failures_name_each_limit(self):
        f = multisource.strict_failures
        self.assertEqual(f(result()), [])
        self.assertEqual(len(f(result(sent_qps=989.0))), 1)  # 98.9 % of the rate
        self.assertEqual(f(result(sent_qps=990.0)), [])  # 99 %: on the limit
        self.assertEqual(len(f(result(lag_max_ms=50.1))), 1)
        self.assertEqual(f(result(lag_max_ms=50.0)), [])
        self.assertEqual(len(f(result(loss_pct=0.11))), 1)
        self.assertEqual(f(result(loss_pct=0.1)), [])
        self.assertEqual(len(f(result(errors=3))), 1)
        self.assertEqual(len(f(result(sources_answered=7))), 1)
        self.assertEqual(len(f(result(sources_sent=7, sources_answered=7))), 2)
        # The limits can be moved.
        self.assertEqual(f(result(sent_qps=500.0), min_rate_pct=50.0), [])
        self.assertEqual(f(result(lag_max_ms=900.0), max_lag_ms=1000.0), [])
        self.assertEqual(f(result(loss_pct=5.0), max_loss_pct=5.0), [])


class Workers(unittest.TestCase):
    def setUp(self):
        self.echo = Echo()
        self.addCleanup(self.echo.close)
        self.queries = [multisource.encode_query("a.example A")]

    def test_obs_041_a_dead_worker_is_noticed_within_seconds(self):
        # A 20 s run; one of its two workers is killed after 1.5 s. The run must fail then, naming
        # a worker, not after the 20 s (or the minute of patience on top of it).
        def kill_one():
            time.sleep(1.5)
            children = active_children()
            if children:
                os.kill(children[-1].pid, signal.SIGKILL)

        killer = threading.Thread(target=kill_one, daemon=True)
        killer.start()
        started = time.monotonic()
        with self.assertRaises(RuntimeError) as caught:
            multisource.run(("127.0.0.1", self.echo.port), self.queries, 4, 100.0, 20.0, workers=2)
        took = time.monotonic() - started
        killer.join()
        self.assertLess(took, 8.0, f"noticed after {took:.1f} s")
        self.assertIn("sender worker", str(caught.exception))
        # The other worker was stopped with it.
        time.sleep(0.2)
        self.assertEqual([c for c in active_children() if c.is_alive()], [])

    def test_obs_041_a_worker_that_cannot_run_says_why(self):
        with mock.patch.object(multisource, "source_ip", side_effect=OSError("no address for you")):
            started = time.monotonic()
            with self.assertRaises(RuntimeError) as caught:
                multisource.run(("127.0.0.1", self.echo.port), self.queries, 4, 100.0, 20.0, workers=2)
        self.assertLess(time.monotonic() - started, 8.0)
        self.assertIn("could not run", str(caught.exception))
        self.assertIn("no address for you", str(caught.exception))


class Corpora(unittest.TestCase):
    def test_obs_041_a_corpus_of_names_to_send_once_is_refused(self):
        with self.assertRaises(ValueError) as caught:
            multisource.load_queries("miss-heavy")
        self.assertIn("miss-heavy", str(caught.exception))
        p = subprocess.run([*SENDER, "--corpus", "miss-heavy", "--duration", "1"], capture_output=True,
                           text=True, timeout=60)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("miss-heavy", p.stderr)
        self.assertNotIn("Traceback", p.stderr)

    def test_obs_041_a_file_of_names_is_not_refused(self):
        with tempfile.TemporaryDirectory() as d:
            f = pathlib.Path(d) / "names.txt"
            f.write_text("a.example A\nb.example AAAA\n")
            self.assertEqual(len(multisource.load_queries("miss-heavy", f)), 2)


if __name__ == "__main__":
    unittest.main()
