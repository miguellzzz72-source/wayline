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
Standard library only; Linux (epoll).
"""

import argparse
import json
import multiprocessing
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


def load_queries(corpus_name=None, path=None, limit=200_000):
    """The query bodies of a corpus the harness generates, or of a file in its format."""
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
    conn.send({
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
    })
    conn.close()


def run(target, queries, sources, rate, duration, workers=4, wait=1.0):
    """Sends `queries` from `sources` addresses at `rate` qps for `duration` seconds; returns the
    summary dict (counts add up over the workers: their sources are disjoint)."""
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
    parts = []
    for p, parent in procs:
        # Duration, the wait for stragglers, and the time to bind a few thousand sockets.
        if parent.poll(duration + wait + 60):
            parts.append(parent.recv())
        p.join(5)
    if len(parts) != workers:
        raise RuntimeError(f"only {len(parts)} of {workers} workers reported")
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
                    help="exit 1 unless every source got a reply and nothing errored")
    args = ap.parse_args()
    host, _, port = args.target.rpartition(":")
    queries = load_queries(args.corpus, args.queries)
    result = run((host, int(port)), queries, args.sources, args.rate, args.duration, args.workers, args.wait)
    print(json.dumps(result))
    print(f"multisource: {result['sent']} queries from {result['sources_sent']} sources "
          f"({result['sent_qps']:.0f} qps, {result['workers']} workers, worst lag {result['lag_max_ms']} ms); "
          f"{result['received']} replies from {result['sources_answered']} sources, loss {result['loss_pct']}%, "
          f"{result['errors']} errors", file=sys.stderr)
    ok = result["received"] > 0 and (not args.strict or (
        result["sources_answered"] == args.sources and result["errors"] == 0))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
