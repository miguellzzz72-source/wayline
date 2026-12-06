#!/usr/bin/env python3
"""REQ: OBS-040, OBS-045 (ADR-225) — summarize Service health soak CSVs.

Reads the CSVs written by `poller.py` and `sampler.py` and prints one table:
- RSS high-water against the unit's 256 MiB `MemoryMax`;
- `rollups.db` growth per week against 4 MiB/week;
- per-range p50, p95, and max of response time (ms) and response size (bytes);
- error counts and causes (poller and sampler);
- longest gap between samples (poller and sampler).

Each data line ends with `PASS`, `FAIL`, or `NEEDS-JUDGEMENT` with the numbers beside it.
Any rule that cannot be evaluated explains why and never passes silently.
Exits 1 if any rule is `FAIL`, 0 otherwise. Read-only.
"""
from __future__ import annotations

import argparse
import collections
import csv
import dataclasses
import datetime
import math
import pathlib
import sys
from typing import Sequence

MIB = 1024.0 * 1024.0
WEEK_SECONDS = 7.0 * 86400.0
RSS_LIMIT_BYTES = int(256 * MIB)
ROLLUPS_GROWTH_LIMIT_BYTES_PER_WEEK = int(4 * MIB)
DEFAULT_MIN_DAYS = 7.0
POLLER_GAP_LIMIT_S = 120.0
SAMPLER_GAP_LIMIT_S = 600.0
REQUIRED_RANGES = ("6h", "24h", "7d", "system/health")


@dataclasses.dataclass(frozen=True)
class SummaryRow:
    metric: str
    detail: str
    verdict: str  # PASS | FAIL | NEEDS-JUDGEMENT


def parse_utc(text: str) -> float:
    s = text.strip()
    if not s:
        raise ValueError("empty timestamp")
    if s.endswith("Z"):
        s = s[:-1] + "+00:00"
    dt = datetime.datetime.fromisoformat(s)
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=datetime.timezone.utc)
    return dt.timestamp()


def percentile(sorted_values: Sequence[float], pct: float) -> float:
    """Nearest-rank percentile on a non-empty sorted sequence."""
    n = len(sorted_values)
    idx = max(0, min(n - 1, math.ceil(pct / 100.0 * n) - 1))
    return sorted_values[idx]


def _opt_int(text: str | None) -> int | None:
    if text is None:
        return None
    s = text.strip()
    if not s:
        return None
    return int(s)


def _format_causes(causes: collections.Counter[str], max_items: int = 5) -> str:
    ordered = sorted(causes.items(), key=lambda kv: (-kv[1], kv[0]))
    shown = [f"{cause} ({count})" for cause, count in ordered[:max_items]]
    if len(ordered) > max_items:
        shown.append(f"+{len(ordered) - max_items} more")
    return ", ".join(shown)


def _span_and_max_gap(timestamps: Sequence[float]) -> tuple[float, float | None]:
    if len(timestamps) < 2:
        return 0.0, None
    ordered = sorted(timestamps)
    span = max(0.0, ordered[-1] - ordered[0])
    max_gap = max(ordered[i] - ordered[i - 1] for i in range(1, len(ordered)))
    return span, max_gap


def load_poller_csv(path: pathlib.Path) -> dict[str, object]:
    timestamps: list[float] = []
    by_range_ms: dict[str, list[float]] = collections.defaultdict(list)
    by_range_bytes: dict[str, list[int]] = collections.defaultdict(list)
    seen_ranges: list[str] = []
    causes: collections.Counter[str] = collections.Counter()
    total_rows = 0
    error_count = 0
    parse_errors = 0

    with path.open("r", encoding="utf-8", newline="") as fh:
        reader = csv.DictReader(fh)
        for line_no, row in enumerate(reader, start=2):
            if row is None or None in row or any(v is None for v in row.values()):
                parse_errors += 1
                error_count += 1
                causes[f"malformed CSV row (line {line_no})"] += 1
                continue
            total_rows += 1
            try:
                ts = parse_utc(row["utc_time"])
                status = int(row["http_status"])
                nbytes = int(row["response_bytes"])
                ms = float(row["total_ms"])
            except (KeyError, ValueError) as exc:
                parse_errors += 1
                error_count += 1
                causes[f"unparseable poller row: {exc}"] += 1
                continue

            timestamps.append(ts)
            rng = row["range"].strip()
            if rng and rng not in seen_ranges:
                seen_ranges.append(rng)
            err = row["error"].strip()
            if status != 200 or err:
                error_count += 1
                cause = err if err else f"HTTP {status}"
                causes[cause] += 1
            else:
                by_range_ms[rng].append(ms)
                by_range_bytes[rng].append(nbytes)

    return {
        "total_rows": total_rows,
        "parse_errors": parse_errors,
        "timestamps": timestamps,
        "by_range_ms": by_range_ms,
        "by_range_bytes": by_range_bytes,
        "seen_ranges": seen_ranges,
        "error_count": error_count,
        "causes": causes,
    }


def load_sampler_csv(path: pathlib.Path) -> dict[str, object]:
    timestamps: list[float] = []
    rss_values: list[int] = []
    hwm_values: list[int] = []
    pids: list[int] = []
    rollups_points: list[tuple[float, int]] = []
    rollups_notes: list[str] = []
    causes: collections.Counter[str] = collections.Counter()
    total_rows = 0
    error_count = 0
    parse_errors = 0

    with path.open("r", encoding="utf-8", newline="") as fh:
        reader = csv.DictReader(fh)
        for line_no, row in enumerate(reader, start=2):
            if row is None or None in row or any(v is None for v in row.values()):
                parse_errors += 1
                error_count += 1
                causes[f"malformed CSV row (line {line_no})"] += 1
                continue
            total_rows += 1
            try:
                ts = parse_utc(row["utc_time"])
                pid = _opt_int(row.get("pid"))
                rss = _opt_int(row.get("rss_bytes"))
                hwm = _opt_int(row.get("hwm_bytes"))
                db_b = _opt_int(row.get("rollups_db_bytes"))
                wal_b = _opt_int(row.get("rollups_wal_bytes"))
            except (KeyError, ValueError) as exc:
                parse_errors += 1
                error_count += 1
                causes[f"unparseable sampler row: {exc}"] += 1
                continue

            timestamps.append(ts)
            if pid is not None and (not pids or pids[-1] != pid):
                pids.append(pid)
            if rss is not None:
                rss_values.append(rss)
            if hwm is not None:
                hwm_values.append(hwm)
            if db_b is not None:
                rollups_points.append((ts, db_b + (wal_b or 0)))
            note = (row.get("rollups_note") or "").strip()
            if note and note not in rollups_notes:
                rollups_notes.append(note)
            err = (row.get("error") or "").strip()
            if err:
                error_count += 1
                causes[err] += 1

    return {
        "total_rows": total_rows,
        "parse_errors": parse_errors,
        "timestamps": timestamps,
        "rss_values": rss_values,
        "hwm_values": hwm_values,
        "pids": pids,
        "rollups_points": rollups_points,
        "rollups_notes": rollups_notes,
        "error_count": error_count,
        "causes": causes,
    }


def _evaluate_rss(sdata: dict[str, object], min_days: float) -> SummaryRow:
    rss_values: list[int] = sdata["rss_values"]  # type: ignore[assignment]
    hwm_values: list[int] = sdata["hwm_values"]  # type: ignore[assignment]
    pids: list[int] = sdata["pids"]  # type: ignore[assignment]
    span_s, _ = _span_and_max_gap(sdata["timestamps"])  # type: ignore[arg-type]
    span_days = span_s / 86400.0

    if not rss_values and not hwm_values:
        return SummaryRow("RSS high-water", "no memory samples recorded", "NEEDS-JUDGEMENT")

    max_rss = max(rss_values) if rss_values else None
    max_hwm = max(hwm_values) if hwm_values else None
    peak = max(v for v in (max_rss, max_hwm) if v is not None)
    peak_mib = peak / MIB
    limit_mib = RSS_LIMIT_BYTES / MIB
    restart_note = f", {len(pids) - 1} PID change(s)" if len(pids) > 1 else ""

    if peak > RSS_LIMIT_BYTES:
        kind = "VmHWM" if max_hwm is not None else "sampled VmRSS"
        return SummaryRow(
            "RSS high-water",
            f"{peak_mib:.1f} MiB / {limit_mib:.1f} MiB ({kind}, {span_days:.2f} d{restart_note})",
            "FAIL",
        )

    if max_hwm is None:
        return SummaryRow(
            "RSS high-water",
            f"{peak_mib:.1f} MiB / {limit_mib:.1f} MiB (sampled VmRSS only; VmHWM unavailable in metrics mode, {span_days:.2f} d)",
            "NEEDS-JUDGEMENT",
        )

    rss_part = f", VmRSS peak {max_rss / MIB:.1f} MiB" if max_rss is not None else ""
    if span_days < min_days:
        return SummaryRow(
            "RSS high-water",
            f"{peak_mib:.1f} MiB / {limit_mib:.1f} MiB (VmHWM{rss_part}; span {span_days:.2f} d < {min_days:.2f} d{restart_note})",
            "NEEDS-JUDGEMENT",
        )
    return SummaryRow(
        "RSS high-water",
        f"{peak_mib:.1f} MiB / {limit_mib:.1f} MiB (VmHWM{rss_part}, {span_days:.2f} d{restart_note})",
        "PASS",
    )


def _evaluate_rollups(sdata: dict[str, object], min_days: float) -> SummaryRow:
    points: list[tuple[float, int]] = sorted(sdata["rollups_points"], key=lambda p: p[0])  # type: ignore[arg-type]
    notes: list[str] = sdata["rollups_notes"]  # type: ignore[assignment]
    limit_mib = ROLLUPS_GROWTH_LIMIT_BYTES_PER_WEEK / MIB

    if len(points) < 2:
        if notes:
            reason = "; ".join(notes[:2])
        elif len(points) == 1:
            reason = "only 1 readable rollups.db sample; need at least 2"
        else:
            reason = "no readable rollups.db samples recorded"
        return SummaryRow("rollups.db growth / week", reason, "NEEDS-JUDGEMENT")

    first_ts, first_bytes = points[0]
    last_ts, last_bytes = points[-1]
    dt = last_ts - first_ts
    if dt <= 0:
        return SummaryRow(
            "rollups.db growth / week",
            "zero time span between rollups.db samples",
            "NEEDS-JUDGEMENT",
        )

    delta_bytes = last_bytes - first_bytes
    delta_mib = delta_bytes / MIB
    span_days = dt / 86400.0
    per_week_bytes = delta_bytes * (WEEK_SECONDS / dt)
    per_week_mib = per_week_bytes / MIB

    if delta_bytes > ROLLUPS_GROWTH_LIMIT_BYTES_PER_WEEK:
        return SummaryRow(
            "rollups.db growth / week",
            f"{per_week_mib:.2f} MiB/wk / {limit_mib:.2f} MiB/wk (already grew {delta_mib:+.2f} MiB in {span_days:.2f} d)",
            "FAIL",
        )

    if span_days < min_days:
        return SummaryRow(
            "rollups.db growth / week",
            f"{per_week_mib:.2f} MiB/wk projected ({delta_mib:+.2f} MiB over {span_days:.2f} d < {min_days:.2f} d)",
            "NEEDS-JUDGEMENT",
        )

    if per_week_bytes > ROLLUPS_GROWTH_LIMIT_BYTES_PER_WEEK:
        return SummaryRow(
            "rollups.db growth / week",
            f"{per_week_mib:.2f} MiB/wk / {limit_mib:.2f} MiB/wk ({delta_mib:+.2f} MiB over {span_days:.2f} d)",
            "FAIL",
        )

    return SummaryRow(
        "rollups.db growth / week",
        f"{per_week_mib:.2f} MiB/wk / {limit_mib:.2f} MiB/wk ({delta_mib:+.2f} MiB over {span_days:.2f} d)",
        "PASS",
    )


def _evaluate_ranges(pdata: dict[str, object]) -> list[SummaryRow]:
    by_ms: dict[str, list[float]] = pdata["by_range_ms"]  # type: ignore[assignment]
    by_bytes: dict[str, list[int]] = pdata["by_range_bytes"]  # type: ignore[assignment]
    seen: list[str] = pdata["seen_ranges"]  # type: ignore[assignment]

    ordered_ranges = list(REQUIRED_RANGES)
    for r in seen:
        if r not in ordered_ranges:
            ordered_ranges.append(r)

    rows: list[SummaryRow] = []
    for rng in ordered_ranges:
        label = "Sidebar system/health" if rng == "system/health" else f"Overview {rng}"
        ms_list = sorted(by_ms.get(rng, ()))
        b_list = sorted(by_bytes.get(rng, ()))
        if not ms_list:
            rows.append(SummaryRow(label, "no successful samples recorded", "NEEDS-JUDGEMENT"))
            continue
        ms_p50 = percentile(ms_list, 50)
        ms_p95 = percentile(ms_list, 95)
        ms_max = ms_list[-1]
        b_p50 = int(percentile(b_list, 50))
        b_p95 = int(percentile(b_list, 95))
        b_max = b_list[-1]
        detail = (
            f"n={len(ms_list)}; time p50={ms_p50:.1f} p95={ms_p95:.1f} max={ms_max:.1f} ms; "
            f"size p50={b_p50} p95={b_p95} max={b_max} B (no hard threshold in ADR-225)"
        )
        rows.append(SummaryRow(label, detail, "NEEDS-JUDGEMENT"))
    return rows


def _evaluate_errors(
    metric: str,
    noun: str,
    data: dict[str, object],
    min_days: float,
) -> SummaryRow:
    total: int = data["total_rows"]  # type: ignore[assignment]
    parse_errors: int = data["parse_errors"]  # type: ignore[assignment]
    errors: int = data["error_count"]  # type: ignore[assignment]
    causes: collections.Counter[str] = data["causes"]  # type: ignore[assignment]
    span_s, _ = _span_and_max_gap(data["timestamps"])  # type: ignore[arg-type]
    span_days = span_s / 86400.0

    if total == 0 and parse_errors == 0:
        return SummaryRow(metric, f"no {noun} recorded", "NEEDS-JUDGEMENT")
    if errors > 0:
        return SummaryRow(
            metric,
            f"{errors} / {total + parse_errors} {noun}: {_format_causes(causes)}",
            "FAIL",
        )
    if span_days < min_days:
        return SummaryRow(
            metric,
            f"0 / {total} {noun} (span {span_days:.2f} d < {min_days:.2f} d)",
            "NEEDS-JUDGEMENT",
        )
    return SummaryRow(metric, f"0 / {total} {noun} ({span_days:.2f} d)", "PASS")


def _evaluate_gap(
    metric: str,
    timestamps: Sequence[float],
    limit_s: float,
    min_days: float,
) -> SummaryRow:
    span_s, max_gap = _span_and_max_gap(timestamps)
    span_days = span_s / 86400.0
    if max_gap is None:
        return SummaryRow(metric, "fewer than 2 samples", "NEEDS-JUDGEMENT")
    if max_gap > limit_s:
        return SummaryRow(
            metric,
            f"{max_gap:.1f} s (> {limit_s:.1f} s; check for restarts or stalls, {span_days:.2f} d)",
            "NEEDS-JUDGEMENT",
        )
    if span_days < min_days:
        return SummaryRow(
            metric,
            f"{max_gap:.1f} s (<= {limit_s:.1f} s; span {span_days:.2f} d < {min_days:.2f} d)",
            "NEEDS-JUDGEMENT",
        )
    return SummaryRow(metric, f"{max_gap:.1f} s (<= {limit_s:.1f} s, {span_days:.2f} d)", "PASS")


def summarize(
    poller_csv: pathlib.Path,
    sampler_csv: pathlib.Path,
    *,
    min_days: float = DEFAULT_MIN_DAYS,
    poller_gap_limit_s: float = POLLER_GAP_LIMIT_S,
    sampler_gap_limit_s: float = SAMPLER_GAP_LIMIT_S,
) -> list[SummaryRow]:
    pdata = load_poller_csv(poller_csv)
    sdata = load_sampler_csv(sampler_csv)
    rows: list[SummaryRow] = [
        _evaluate_rss(sdata, min_days),
        _evaluate_rollups(sdata, min_days),
    ]
    rows.extend(_evaluate_ranges(pdata))
    rows.append(_evaluate_errors("Poller errors", "requests", pdata, min_days))
    rows.append(_evaluate_errors("Sampler errors", "samples", sdata, min_days))
    rows.append(
        _evaluate_gap(
            "Poller longest gap",
            pdata["timestamps"],  # type: ignore[arg-type]
            poller_gap_limit_s,
            min_days,
        )
    )
    rows.append(
        _evaluate_gap(
            "Sampler longest gap",
            sdata["timestamps"],  # type: ignore[arg-type]
            sampler_gap_limit_s,
            min_days,
        )
    )
    return rows


def format_table(rows: Sequence[SummaryRow]) -> str:
    h_metric = "Metric"
    h_detail = "Numbers / detail"
    h_verdict = "Verdict"
    w_m = max(len(h_metric), *(len(r.metric) for r in rows))
    w_d = max(len(h_detail), *(len(r.detail) for r in rows))
    w_v = max(len(h_verdict), *(len(r.verdict) for r in rows))
    lines = [
        f"{h_metric:<{w_m}}  {h_detail:<{w_d}}  {h_verdict}",
        f"{'-' * w_m}  {'-' * w_d}  {'-' * w_v}",
    ]
    for r in rows:
        lines.append(f"{r.metric:<{w_m}}  {r.detail:<{w_d}}  {r.verdict}")
    return "\n".join(lines) + "\n"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Summarize Service health soak CSVs into one PASS/FAIL/NEEDS-JUDGEMENT table.",
        allow_abbrev=False,
    )
    p.add_argument(
        "--poller",
        required=True,
        type=pathlib.Path,
        help="Path to the CSV written by poller.py.",
    )
    p.add_argument(
        "--sampler",
        required=True,
        type=pathlib.Path,
        help="Path to the CSV written by sampler.py.",
    )
    p.add_argument(
        "--min-days",
        type=float,
        default=DEFAULT_MIN_DAYS,
        help=f"Minimum soak span in days required for PASS verdicts (default: {DEFAULT_MIN_DAYS:g}).",
    )
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        rows = summarize(args.poller, args.sampler, min_days=args.min_days)
    except OSError as exc:
        sys.stderr.write(f"error: {exc}\n")
        return 2
    sys.stdout.write(format_table(rows))
    return 1 if any(r.verdict == "FAIL" for r in rows) else 0


if __name__ == "__main__":
    raise SystemExit(main())
