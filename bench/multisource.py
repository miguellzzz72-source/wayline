#!/usr/bin/env python3
"""Multi-source UDP query sender (OBS-041, T33.2; bench/README.md).

dnsperf sends every query from one source address, so a resolver's per-client tables hold one
client and a distinct-clients slot close sees "1". This sends the same query corpus from many
source addresses at once: each source is its own socket, bound to its own address in 127/8 (Linux
accepts any address of 127.0.0.0/8 on the loopback interface, so no setup is needed and no root),
and queries go round-robin over the sources at a fixed total rate.

  python3 bench/multisource.py --target 127.0.0.1:5300 --sources 4096 --rate 100000 --duration 660

The corpus is the harness's own format (`name TYPE` per line, see corpus.py): `--corpus` names one
the harness generates (`cache-hot`, `miss-heavy`, ...), or `--queries FILE` reads a file. Replies are
counted per source, so "sources answered" is how many distinct sources the server saw and replied to.
It prints one JSON line (stdout) and a summary (stderr). The work is split over `--workers`
processes (each owns a share of the sources and of the rate): size them to the cores the load
generator may use, and check `lag_max_ms`, which says how far behind its schedule a worker fell.
A worker that dies (out of file descriptors, an address it cannot bind) stops the run within a
second or two with a message that names it.

`--strict` makes the exit status say whether the run was a good measurement: every source got a
reply, nothing errored, the rate reached `--min-rate-pct` of what was asked, no worker fell behind
its schedule by more than `--max-lag-ms`, and no more than `--max-loss-pct` of the queries went
unanswered. The corpora whose names are meant to be sent once (`miss-heavy`) are refused: the sender
repeats names.
Standard library only; Linux (epoll).
"""

import argparse
import json
import multiprocessing
from multiprocessing import connection
import os
import pathlib
import resource
import select
import socket
import struct
import sys
import time

HERE = pathlib.Path(__file__).resolve().parent

# The types the corpora use (corpus.py: A, AAAA, HTTPS) and a few more a hand-written file may.
QTYPES = {"A": 1, "NS": 2, "CNAME": 5, "SOA": 6, "PTR": 12, "MX": 15, "TXT": 16, "AAAA": 28,
          "SRV": 33, "SVCB": 64, "HTTPS": 65, "ANY": 255}
# Flags 0x0100 (recursion desired), one question, nothing else: what dnsperf sends.
HEADER_TAIL = struct.pack("!HHHHH", 0x0100, 1, 0, 0, 0)
# Largest distinct source count: 254 x 254 x 254 addresses (no .0 and no .255 in any octet).
MAX_SOURCES = 254 * 254 * 254
# Corpora whose names must each be sent once to mean what they say: this sender repeats the first
# QUERY_LINES lines (every worker walks them from its own offset), so their names would be cache hits.
UNIQUE_NAME_CORPORA = {"miss-heavy"}
# The most corpus lines the sender loads.
QUERY_LINES = 200_000
# What `--strict` demands (see strict_failures): a run that misses any of them is not a measurement.
STRICT_MIN_RATE_PCT = 99.0
STRICT_MAX_LAG_MS = 50.0
STRICT_MAX_LOSS_PCT = 0.1


def source_ip(i):
    """The address of source `i`: 127.1.1.1, 127.1.1.2, ... (never an octet 0 or 255)."""
    if not 0 <= i < MAX_SOURCES:
        raise ValueError(f"source {i} is out of range")
    return f"127.{1 + i // (254 * 254)}.{1 + (i // 254) % 254}.{1 + i % 254}"


def encode_query(line):
    """One corpus line as a DNS query without its ID (the first two bytes are added per send)."""
    parts = line.split()
    if len(parts) < 2 or parts[1].upper() not in QTYPES:
        raise ValueError(f"not a corpus line: {line!r}")
    name = b"".join(bytes([len(label)]) + label.encode("ascii")
                    for label in parts[0].rstrip(".").split(".") if label) + b"\0"
    return HEADER_TAIL + name + struct.pack("!HH", QTYPES[parts[1].upper()], 1)


def load_queries(corpus_name=None, path=None, limit=QUERY_LINES):
    """The query bodies of a corpus the harness generates, or of a file in its format. Raises
    ValueError for a corpus of names that are meant to be sent once (the sender repeats them)."""
    if path is None and corpus_name in UNIQUE_NAME_CORPORA:
        raise ValueError(
            f"the {corpus_name} corpus is not valid with this sender: its names are meant to be sent "
            f"once, and the sender repeats the first {limit:,} lines (each worker from its own "
            f"offset), so most of them would be cache hits; use cache-hot, or --queries FILE")
    if path is None:
        import corpus  # the harness's generator; the same seed gives the same file
        path, _ = corpus.generate(corpus_name, HERE / "corpora", HERE / "lists")
    out = []
    with open(path, encoding="ascii", errors="replace") as f:
        for line in f:
            line = line.strip()
            if line and not line.startswith(("#", ";")):
                out.append(encode_query(line))
                if len(out) >= limit:
                    break
    if not out:
        raise RuntimeError(f"no queries in {path}")
    return out


def _drain(ep, by_fd, socks, received, timeout):
    """Reads every reply that is waiting; returns how many sockets reported an error."""
    errors = 0
    for fd, _ in ep.poll(timeout):
        k = by_fd[fd]
        s = socks[k]
        while True:
            try:
                s.recv(4096)
            except BlockingIOError:
                break
            except OSError:  # an ICMP port-unreachable of an earlier send (nothing listening)
                errors += 1
                break
            received[k] += 1
    return errors


def _worker(wid, ids, queries, target, rate, duration, wait, conn):
    """One sender process: reports its counts through `conn`, or, if it cannot run at all (out of
    file descriptors, an address it cannot bind), says why and exits, so that the parent stops the
    run at once instead of waiting for a report that will not come."""
    try:
        report = _work(wid, ids, queries, target, rate, duration, wait)
    except Exception as e:  # noqa: BLE001 - whatever it was, the parent names it
        conn.send({"worker": wid, "error": f"{type(e).__name__}: {e}"})
        conn.close()
        sys.exit(1)
    conn.send(report)
    conn.close()


def _work(wid, ids, queries, target, rate, duration, wait):
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    try:
        resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    except (ValueError, OSError):
        pass
    socks = []
    for i in ids:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.bind((source_ip(i), 0))
        s.connect(target)
        s.setblocking(False)
        socks.append(s)
    ep = select.epoll()
    by_fd = {}
    for k, s in enumerate(socks):
        ep.register(s.fileno(), select.EPOLLIN)
        by_fd[s.fileno()] = k
    sent = [0] * len(socks)
    received = [0] * len(socks)
    errors = 0
    n_queries, n_socks = len(queries), len(socks)
    qi = (wid * 7919) % n_queries
    si = 0
    txid = wid * 4099
    n_sent = 0
    lag_max = 0.0
    start = time.monotonic()
    end = start + duration
    while True:
        now = time.monotonic()
        if now >= end:
            break
        due = int((now - start) * rate) - n_sent
        if due > 0:
            lag_max = max(lag_max, due / rate)
            # A bounded burst per pass: a worker that fell behind catches up in steps and keeps
            # reading replies in between.
            for _ in range(min(due, 2048)):
                txid = (txid + 1) & 0xFFFF
                try:
                    socks[si].send(struct.pack("!H", txid) + queries[qi])
                    sent[si] += 1
                except OSError:
                    errors += 1
                si += 1
                if si == n_socks:
                    si = 0
                qi += 1
                if qi == n_queries:
                    qi = 0
                n_sent += 1
        errors += _drain(ep, by_fd, socks, received, 0)
        if due < 64:
            time.sleep(0.0005)
    send_s = time.monotonic() - start
    stop = time.monotonic() + wait
    while time.monotonic() < stop:
        errors += _drain(ep, by_fd, socks, received, 0.05)
    return {
        "worker": wid,
        "sources": n_socks,
        "sent": sum(sent),
        "received": sum(received),
        "sources_sent": sum(1 for n in sent if n),
        "sources_answered": sum(1 for n in received if n),
        "per_source_sent_min": min(sent) if sent else 0,
        "per_source_sent_max": max(sent) if sent else 0,
        "errors": errors,
        "lag_max_ms": round(lag_max * 1000, 1),
        "send_s": round(send_s, 3),
    }


def _stop_all(procs):
    """Ends every worker that is still running."""
    for p, parent in procs:
        if p.is_alive():
            p.terminate()
    for p, parent in procs:
        p.join(5)
        parent.close()


def _collect(procs, patience):
    """Every worker's report. A worker that dies, or says it cannot run, stops the others and raises
    at once (the pipes are polled once a second), instead of the run waiting out its duration."""
    by_conn = {parent: (w, p) for w, (p, parent) in enumerate(procs)}
    pending = set(by_conn)
    parts = []
    deadline = time.monotonic() + patience
    while pending:
        if time.monotonic() > deadline:
            _stop_all(procs)
            raise RuntimeError(f"{len(pending)} of {len(procs)} workers did not report within {patience:.0f} s")
        for conn in connection.wait(list(pending), timeout=1.0):
            w, p = by_conn[conn]
            try:
                part = conn.recv()
            except EOFError:
                p.join(2)
                _stop_all(procs)
                raise RuntimeError(f"sender worker {w} died without a report (exit status {p.exitcode})") from None
            if "error" in part:
                _stop_all(procs)
                raise RuntimeError(f"sender worker {w} could not run: {part['error']}")
            parts.append(part)
            pending.discard(conn)
    for p, parent in procs:
        p.join(5)
        parent.close()
    return parts


def run(target, queries, sources, rate, duration, workers=4, wait=1.0):
    """Sends `queries` from `sources` addresses at `rate` qps for `duration` seconds; returns the
    summary dict (counts add up over the workers: their sources are disjoint). Raises RuntimeError
    when a worker dies or cannot run."""
    if not 1 <= sources <= MAX_SOURCES:
        raise ValueError(f"--sources must be 1..{MAX_SOURCES}")
    workers = max(1, min(workers, sources))
    ctx = multiprocessing.get_context("fork")
    procs = []
    for w in range(workers):
        ids = range(w, sources, workers)
        parent, child = ctx.Pipe(duplex=False)
        p = ctx.Process(target=_worker, args=(w, ids, queries, target, rate / workers, duration, wait, child))
        p.start()
        child.close()
        procs.append((p, parent))
    # Duration, the wait for stragglers, and the time to bind a few thousand sockets.
    parts = _collect(procs, duration + wait + 60)
    total = {k: sum(p[k] for p in parts) for k in ("sources", "sent", "received", "sources_sent",
                                                  "sources_answered", "errors")}
    sending = max(p["send_s"] for p in parts)  # the time spent sending, not waiting for stragglers
    return {
        "target": f"{target[0]}:{target[1]}",
        "sources_requested": sources,
        "workers": workers,
        "rate": rate,
        "duration": duration,
        **total,
        "sent_qps": round(total["sent"] / sending, 1) if sending else 0.0,
        "loss_pct": round(100.0 * (total["sent"] - total["received"]) / total["sent"], 3) if total["sent"] else 100.0,
        "per_source_sent_min": min(p["per_source_sent_min"] for p in parts),
        "per_source_sent_max": max(p["per_source_sent_max"] for p in parts),
        "lag_max_ms": max(p["lag_max_ms"] for p in parts),
    }


def strict_failures(result, min_rate_pct=STRICT_MIN_RATE_PCT, max_lag_ms=STRICT_MAX_LAG_MS,
                    max_loss_pct=STRICT_MAX_LOSS_PCT):
    """What kept a run from being a measurement, as sentences (none: it was one): a source that sent
    nothing or got no reply, an error, a rate short of what was asked, a worker that fell behind its
    schedule, queries that went unanswered."""
    out = []
    asked = result["sources_requested"]
    if result["sources_sent"] != asked:
        out.append(f"only {result['sources_sent']} of {asked} sources sent a query")
    if result["sources_answered"] != asked:
        out.append(f"only {result['sources_answered']} of {asked} sources got a reply")
    if result["errors"]:
        out.append(f"{result['errors']} send or receive errors")
    if result["rate"] and result["sent_qps"] < result["rate"] * min_rate_pct / 100.0:
        out.append(f"sent {result['sent_qps']:.0f} qps, under {min_rate_pct:g}% of the "
                   f"{result['rate']:g} asked for")
    if result["lag_max_ms"] > max_lag_ms:
        out.append(f"a worker fell {result['lag_max_ms']} ms behind its schedule (limit {max_lag_ms:g} ms)")
    if result["loss_pct"] > max_loss_pct:
        out.append(f"{result['loss_pct']}% of the queries got no reply (limit {max_loss_pct:g}%)")
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0],
                                 formatter_class=argparse.RawDescriptionHelpFormatter, epilog=__doc__)
    ap.add_argument("--target", default="127.0.0.1:5300", help="HOST:PORT of the DNS server (UDP)")
    ap.add_argument("--sources", type=int, default=4096, help="distinct source addresses (127.x.y.z)")
    ap.add_argument("--rate", type=float, default=1000.0, help="total queries a second over all sources")
    ap.add_argument("--duration", type=float, default=10.0, help="seconds of sending")
    ap.add_argument("--workers", type=int, default=4, help="processes sharing the sources and the rate")
    ap.add_argument("--corpus", default="cache-hot", help="a corpus the harness generates (corpus.py)")
    ap.add_argument("--queries", help="a file of `name TYPE` lines instead of --corpus")
    ap.add_argument("--wait", type=float, default=1.0, help="seconds to wait for replies after the last send")
    ap.add_argument("--strict", action="store_true",
                    help="exit 1 unless the run was a measurement: every source sent and got a reply, no "
                         "errors, and the three limits below held")
    ap.add_argument("--min-rate-pct", type=float, default=STRICT_MIN_RATE_PCT,
                    help="--strict: the least share of --rate the sender must reach (default %(default)s)")
    ap.add_argument("--max-lag-ms", type=float, default=STRICT_MAX_LAG_MS,
                    help="--strict: the most a worker may fall behind its schedule (default %(default)s)")
    ap.add_argument("--max-loss-pct", type=float, default=STRICT_MAX_LOSS_PCT,
                    help="--strict: the most queries that may go unanswered, in percent (default %(default)s)")
    args = ap.parse_args()
    host, _, port = args.target.rpartition(":")
    try:
        queries = load_queries(args.corpus, args.queries)
        result = run((host, int(port)), queries, args.sources, args.rate, args.duration, args.workers, args.wait)
    except (ValueError, RuntimeError) as e:
        sys.exit(f"multisource: {e}")
    print(json.dumps(result))
    print(f"multisource: {result['sent']} queries from {result['sources_sent']} sources "
          f"({result['sent_qps']:.0f} qps, {result['workers']} workers, worst lag {result['lag_max_ms']} ms); "
          f"{result['received']} replies from {result['sources_answered']} sources, loss {result['loss_pct']}%, "
          f"{result['errors']} errors", file=sys.stderr)
    failures = strict_failures(result, args.min_rate_pct, args.max_lag_ms, args.max_loss_pct) if args.strict else []
    for f in failures:
        print(f"multisource: FAIL {f}", file=sys.stderr)
    return 0 if result["received"] > 0 and not failures else 1


if __name__ == "__main__":
    sys.exit(main())
