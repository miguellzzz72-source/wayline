#!/usr/bin/env python3
"""REQ: OBS-041 (T33.2) — tests of the parts of `bench.py multi` that need no server: how a run is
judged, how the stored sets are read back, and how the runs of a rotation are compared.

  python3 bench/test_multi.py -v
"""

import json
import os
import pathlib
import sqlite3
import stat
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import bench  # noqa: E402


def sets(**over):
    """What `read_client_sets` returns for a database whose server built its sets."""
    s = {"available": True, "rows": 2, "bytes_min": 773, "bytes_max": 773, "slots": 2, "damaged": 0,
         "estimate_min": 3950, "estimate_max": 4090, "estimate_last": 4090, "partial": 1, "capped": 0,
         "lossy": 0, "or_more": 0, "kids": 1, "hours": 1, "hours_with_count": 1, "hour_count_max": 4090,
         "days": 1, "days_with_count": 1, "day_count_max": 4090}
    s.update(over)
    return s


def run(level=0, label="B", cpu=300.0, rss=60_000, **over):
    """A `multi` result of a run that passed, with `over` changed in its server section."""
    r = {"label": label, "privacy_level": level, "params": {"round": 1}, "pass": True, "failures": [],
         "sender_failures": [], "sets_failures": [],
         "server": {"alive": True, "queries": 1_000_000.0, "events": 1_000_100.0, "dropped": 0.0,
                    "rollup_errors": 0.0, "cpu_pct": cpu, "rss_kib": rss, "peak_rss_kib": rss}}
    r["server"].update(over)
    return r


class Sets(unittest.TestCase):
    def test_obs_041_the_slots_that_must_have_a_set(self):
        # A run that sends from 10:02 to 10:13 on a 5-minute grid: slots 10:00 and 10:05 and 10:10
        # had queries. A slot is stored once it has ended, waited out the 10 s grace, and a flush (at
        # most a minute) has run.
        t0 = 6_000_000 * 300  # a slot boundary
        sent_from, sent_to = t0 + 120, t0 + 13 * 60
        e = bench.expected_slots
        self.assertEqual(e(sent_from, sent_to, t0 + 300 + 69), 0, "not yet flushed")
        self.assertEqual(e(sent_from, sent_to, t0 + 300 + 70), 1)
        self.assertEqual(e(sent_from, sent_to, t0 + 600 + 70), 2)
        self.assertEqual(e(sent_from, sent_to, t0 + 900 + 70), 3)
        self.assertEqual(e(sent_from, sent_to, t0 + 100_000), 3, "no more than the slots with queries")
        self.assertEqual(e(sent_from, sent_from + 5, t0 + 100_000), 1, "a short run in one slot")

    def test_obs_041_level_0_must_have_its_sets_and_the_right_clients(self):
        f = bench.sets_failures
        self.assertEqual(f(sets(), 0, 2, 4096, 4096), [])
        self.assertEqual(len(f(sets(rows=1), 0, 2, 4096, 4096)), 1, "fewer sets than slots that closed")
        self.assertEqual(len(f(sets(damaged=1), 0, 2, 4096, 4096)), 1)
        self.assertEqual(len(f(sets(estimate_max=3600), 0, 2, 4096, 4096)), 1, "more than 10 % off")
        self.assertEqual(len(f(sets(estimate_max=4600), 0, 2, 4096, 4096)), 1, "more than 10 % over")
        self.assertEqual(f(sets(estimate_max=3700), 0, 2, 4096, 4096), [], "within 10 %")
        self.assertEqual(f(sets(estimate_max=3980), 0, 2, 4096, 4096), [], "a draw a real run gave")
        self.assertEqual(f(sets(estimate_max=1), 0, 2, 4096, None), [], "not checked")
        self.assertEqual(f(sets(rows=0), 0, None, 4096, 4096), [], "nothing required, nothing stored")

    def test_obs_041_every_set_that_is_not_partial_must_be_near_the_clients(self):
        f = bench.sets_failures
        # The first slot is partial (the server started in it) and may say anything; the others ask all.
        good = [[1_800_000_000, 1_900, 1], [1_800_000_300, 4090, 0], [1_800_000_600, 4020, 0]]
        self.assertEqual(f(sets(per_set=good), 0, 2, 4096, 4096), [])
        bad = [[1_800_000_000, 3950, 1], [1_800_000_300, 4090, 0], [1_800_000_600, 2900, 0]]
        failures = f(sets(per_set=bad), 0, 2, 4096, 4096)
        self.assertEqual(len(failures), 1, failures)
        self.assertIn("the set of the slot at 1800000600 says 2900", failures[0])
        # A reader that does not list the sets leaves the largest one as the check.
        self.assertEqual(f(sets(), 0, 2, 4096, 4096), [])
        # Not checked where the clients are not named.
        self.assertEqual(f(sets(per_set=bad), 0, 2, 4096, None), [])

    def test_obs_041_a_set_of_thousands_of_clients_is_dense(self):
        f = bench.sets_failures
        self.assertEqual(len(f(sets(bytes_max=700), 0, 2, 4096, 4096)), 1)
        self.assertEqual(f(sets(bytes_max=773), 0, 2, 4096, 4096), [])
        # Fewer clients: the sparse form is the right one, and no size is demanded.
        self.assertEqual(f(sets(bytes_max=120, estimate_max=50), 0, 2, 50, 50), [])

    def test_obs_041_above_the_table_a_set_must_say_capped(self):
        f = bench.sets_failures
        self.assertEqual(len(f(sets(capped=0), 0, 2, 8192, 4096)), 1)
        self.assertEqual(f(sets(capped=2), 0, 2, 8192, 4096), [])
        self.assertEqual(f(sets(capped=0), 0, 2, 4096, 4096), [], "4,096 sources fill the table and refuse none")

    def test_obs_041_level_2_must_store_no_set_and_no_count(self):
        f = bench.sets_failures
        none = sets(rows=0, estimate_min=0, estimate_max=0, estimate_last=0, partial=0, hours_with_count=0,
                    days_with_count=0, hour_count_max=0, day_count_max=0)
        self.assertEqual(f(none, 2, None, 4096, 4096), [])
        self.assertEqual(len(f(sets(), 2, None, 4096, 4096)), 2, "sets and counts")
        self.assertEqual(len(f(sets(rows=0), 3, None, 4096, 4096)), 1, "a count of clients in an hour row")
        self.assertEqual(f({"available": False, "reason": "no table"}, 2, None, 4096, 4096), [])

    def test_obs_041_a_build_without_the_table_is_not_blamed_unless_sets_were_demanded(self):
        no_table = {"available": False, "reason": "the database has no client_set table"}
        self.assertEqual(bench.sets_failures(no_table, 0, None, 4096, 4096), [])
        self.assertEqual(len(bench.sets_failures(no_table, 0, 2, 4096, 4096)), 1)


class Judge(unittest.TestCase):
    def test_obs_041_a_run_passes_only_if_the_server_lost_nothing(self):
        self.assertEqual(bench.judge_multi(run()), [])
        self.assertEqual(len(bench.judge_multi(run(dropped=3.0))), 1)
        self.assertEqual(len(bench.judge_multi(run(events=999_999.0))), 1, "events must cover the queries")
        self.assertEqual(len(bench.judge_multi(run(rollup_errors=1.0))), 1)
        self.assertEqual(len(bench.judge_multi(run(alive=False))), 1)
        self.assertEqual(len(bench.judge_multi(run(queries=0.0, events=0.0))), 1)
        self.assertEqual(len(bench.judge_multi(run(rss=300 * 1024))), 1, "over the unit's 256 MiB")
        r = run()
        r["sender_failures"] = ["a worker fell behind"]
        r["sets_failures"] = ["no sets"]
        self.assertEqual(bench.judge_multi(r), ["a worker fell behind", "no sets"])


def binary_run(level, label, cpu, rss, round_=1):
    """A `run` of the binary the label stands for: A and its copy C are one file, B another and the one
    with the sets (a table, and two slots closed at level 0)."""
    r = run(level, label, cpu, rss)
    r["params"] = {"round": round_}
    r["bin_sha256"] = {"A": "a" * 64, "C": "a" * 64, "B": "b" * 64}[label]
    if label == "B":
        r["client_sets"] = sets(rows=0 if level >= 2 else 3, hours_with_count=0 if level >= 2 else 1)
    else:
        r["client_sets"] = {"available": False, "reason": "the database has no client_set table"}
    return r


class Report(unittest.TestCase):
    def rotation(self, rounds=3, **b):
        """Three rounds of A, C and B at levels 0 and 2, the files of A and C equal, B's own."""
        rs = []
        for round_ in range(1, rounds + 1):
            for level in (0, 2):
                rs += [binary_run(level, "A", 300.0, 60_000, round_), binary_run(level, "C", 301.0, 60_100, round_),
                       binary_run(level, "B", 300.5, 60_200, round_)]
        for r in rs:
            if r["label"] == "B":
                for k, v in b.items():
                    r["server"][k] = v
        return rs

    def test_obs_041_b_within_the_spread_of_a_and_c_passes(self):
        lines, failures = bench.report_multi(self.rotation())
        self.assertEqual(failures, [])
        self.assertTrue(any("CPU B" in line for line in lines))

    def test_obs_041_b_using_more_cpu_than_the_noise_allows_fails(self):
        # A and C differ by 1.0; A's 1 % is 3.0: B may be 4.0 over A and no more.
        _, failures = bench.report_multi(self.rotation(cpu_pct=304.1))
        self.assertEqual(len(failures), 2, "both levels")
        _, failures = bench.report_multi(self.rotation(cpu_pct=303.9))
        self.assertEqual(failures, [])

    def test_obs_041_b_final_rss_uses_ac_spread_plus_budget_and_peak_is_report_only(self):
        # A is 60,000 KiB and C is 60,100 KiB (spread 100 KiB <= 512 KiB budget).
        # At level 0 B may be spread + 512 = 612 KiB over A; at level 2 spread + 256 = 356 KiB.
        lines, failures = bench.report_multi(self.rotation(rss_kib=60_000 + 612))
        self.assertEqual([f for f in failures if "level 0" in f], [])
        self.assertFalse(any(line.startswith("NEEDS-JUDGEMENT") for line in lines), lines)
        self.assertTrue(any("peak RSS" in line and "REPORT" in line for line in lines), lines)
        _, failures = bench.report_multi(self.rotation(rss_kib=60_000 + 613))
        self.assertEqual(len([f for f in failures if "level 0" in f]), 1)
        self.assertEqual(len([f for f in failures if "level 2" in f]), 1)
        _, failures = bench.report_multi(self.rotation(rss_kib=60_000 + 356))
        self.assertEqual([f for f in failures if "level 2" in f], [])
        _, failures = bench.report_multi(self.rotation(rss_kib=60_000 + 357))
        self.assertEqual(len([f for f in failures if "level 2" in f]), 1)
        # Peak RSS is report-only and never fails a run whose final RSS is within budget.
        lines, failures = bench.report_multi(self.rotation(peak_rss_kib=120_000))
        self.assertEqual(failures, [])
        self.assertTrue(any("peak RSS" in line and "REPORT" in line for line in lines), lines)

    def test_obs_041_c_above_b_and_low_a_does_not_fail_and_needs_judgement(self):
        # Bimodal RSS noise: C is higher than B and A is low, so A-C spread exceeds the 512 KiB budget
        # while B sits below C. That must not FAIL, and must be reported as NEEDS-JUDGEMENT.
        rs = []
        for round_ in (1, 2):
            a = binary_run(0, "A", 152.0, 73_278, round_)
            b = binary_run(0, "B", 158.0, 82_964, round_)
            c = binary_run(0, "C", 161.0, 86_018, round_)
            a["server"]["peak_rss_kib"] = 89_778
            b["server"]["peak_rss_kib"] = 107_778
            c["server"]["peak_rss_kib"] = 126_358
            rs += [a, b, c]
        lines, failures = bench.report_multi(rs, rounds=2)
        self.assertEqual(failures, [], failures)
        nj = [line for line in lines if line.startswith("NEEDS-JUDGEMENT")]
        self.assertEqual(len(nj), 1, lines)
        self.assertIn("not resolvable at this noise: needs the quiet measurement", nj[0])
        # cmd_multi_report prints NEEDS-JUDGEMENT (not PASS or FAIL) and exits 0.
        with tempfile.TemporaryDirectory() as d:
            for i, r in enumerate(rs):
                p = pathlib.Path(d) / f"20261203T00000{i}Z-multi-{r['label']}-L{r['privacy_level']}.json"
                p.write_text(json.dumps(r))
            import contextlib
            import io
            buf = io.StringIO()
            args = type("A", (), {"dir": d, "rounds": 2, "min_sets": 2})()
            with contextlib.redirect_stderr(buf):
                rc = bench.cmd_multi_report(args)
            self.assertEqual(rc, 0)
            out_lines = buf.getvalue().strip().splitlines()
            self.assertEqual(out_lines[-1], "NEEDS-JUDGEMENT", out_lines)

    def test_obs_041_the_noise_is_the_range_of_the_runs_not_the_gap_of_two_medians(self):
        # The level 2 runs of the 0.10.0 window (final RSS, KiB): one run of A and one of B were in the
        # high mode, so the runs of A and C range over ~17.8 MiB while their medians sit 764 KiB apart
        # and B's median is 1,376 KiB over A's. That is noise, not a regression: no FAIL, and the line
        # says it can't be resolved at this noise.
        runs = {"A": [63_360, 47_476, 45_836], "B": [67_848, 44_708, 48_852], "C": [45_164, 48_048, 46_712]}
        rs = []
        for label, values in runs.items():
            for round_, rss in enumerate(values, 1):
                rs.append(binary_run(2, label, 82.0, rss, round_))
        lines, failures = bench.report_multi(rs)
        self.assertEqual(failures, [], failures)
        nj = [line for line in lines if line.startswith("NEEDS-JUDGEMENT")]
        self.assertEqual(len(nj), 1, lines)
        self.assertIn("range", nj[0])
        # A quiet baseline still catches a regression: the same medians with all runs within 100 KiB.
        quiet = {"A": [47_476, 47_500, 47_450], "B": [48_852] * 3, "C": [47_400, 47_480, 47_420]}
        rs = [binary_run(2, label, 82.0, rss, round_) for label, vs in quiet.items() for round_, rss in enumerate(vs, 1)]
        _, failures = bench.report_multi(rs)
        self.assertEqual(len(failures), 1, failures)

    def test_obs_041_b_clearly_above_both_a_and_c_fails_even_with_large_spread(self):
        # Spread between A (60,000) and C (62,000) is 2,000 KiB (> 512 KiB), but B (63,000) is
        # 3,000 KiB over A, exceeding spread + 512 = 2,512 KiB: must FAIL.
        rs = self.rotation()
        for r in rs:
            if r["label"] == "C":
                r["server"]["rss_kib"] = 62_000
            elif r["label"] == "B":
                r["server"]["rss_kib"] = 63_000
        _, failures = bench.report_multi(rs)
        self.assertEqual(len([f for f in failures if "level 0" in f]), 1, failures)
        self.assertEqual(len([f for f in failures if "level 2" in f]), 1, failures)

    def test_obs_041_missing_final_rss_fails(self):
        rs = self.rotation()
        rs[0]["server"]["rss_kib"] = None
        _, failures = bench.report_multi(rs)
        self.assertTrue(any("final RSS" in f for f in failures), failures)

    def test_obs_041_a_failed_run_and_a_missing_label_fail_the_report(self):
        rs = self.rotation()
        rs[0]["pass"] = False
        rs[0]["failures"] = ["wayline_telemetry_dropped_total rose by 3"]
        _, failures = bench.report_multi(rs)
        self.assertTrue(any("dropped" in f for f in failures))
        _, failures = bench.report_multi([r for r in self.rotation() if r["label"] != "C"])
        self.assertTrue(any("needs runs labelled A, B and C" in f for f in failures))

    def labelled(self, rs, label):
        return [r for r in rs if r["label"] == label]

    def test_obs_041_a_b_that_is_really_a_fails(self):
        # A wrong copy: the file of B is the file of A. Nothing in the numbers says so, the hash does.
        rs = self.rotation()
        for r in self.labelled(rs, "B"):
            r["bin_sha256"] = "a" * 64
        _, failures = bench.report_multi(rs)
        self.assertTrue(any("B is the same binary as A" in f for f in failures), failures)

    def test_obs_041_a_c_that_is_not_a_copy_of_a_fails(self):
        rs = self.rotation()
        for r in self.labelled(rs, "C"):
            r["bin_sha256"] = "c" * 64
        _, failures = bench.report_multi(rs)
        self.assertTrue(any("C is not a copy of A" in f for f in failures), failures)

    def test_obs_041_runs_of_one_label_with_two_binaries_fail(self):
        rs = self.rotation()
        self.labelled(rs, "A")[0]["bin_sha256"] = "9" * 64
        _, failures = bench.report_multi(rs)
        self.assertTrue(any("A runs used 2 different binaries" in f for f in failures), failures)

    def test_obs_041_a_run_without_its_hash_fails(self):
        rs = self.rotation()
        del self.labelled(rs, "B")[0]["bin_sha256"]
        _, failures = bench.report_multi(rs)
        self.assertTrue(any("has no bin_sha256" in f for f in failures), failures)

    def test_obs_041_b_must_have_the_table_and_two_sets_at_level_0(self):
        rs = self.rotation()
        b0 = [r for r in self.labelled(rs, "B") if r["privacy_level"] == 0]
        b0[0]["client_sets"] = {"available": False, "reason": "the database has no client_set table"}
        _, failures = bench.report_multi(rs)
        self.assertTrue(any("B has no client_set table" in f for f in failures), failures)
        rs = self.rotation()
        b0 = [r for r in self.labelled(rs, "B") if r["privacy_level"] == 0]
        b0[1]["client_sets"] = sets(rows=1)
        _, failures = bench.report_multi(rs)
        self.assertTrue(any("1 stored sets" in f and "2 are needed" in f for f in failures), failures)
        # A short run holds none: `min_sets` says how many to ask for.
        _, failures = bench.report_multi(rs, min_sets=1)
        self.assertEqual(failures, [])
        # At level 2 B has the table and no set: nothing is asked of its rows.
        b2 = [r for r in self.labelled(self.rotation(), "B") if r["privacy_level"] == 2]
        self.assertTrue(all(r["client_sets"]["available"] and r["client_sets"]["rows"] == 0 for r in b2))
        rs = self.rotation()
        for r in self.labelled(rs, "B"):
            if r["privacy_level"] == 2:
                r["client_sets"] = {"available": False, "reason": "no table"}
        _, failures = bench.report_multi(rs)
        self.assertTrue(any("level 2" in f and "no client_set table" in f for f in failures), failures)

    def test_obs_041_a_and_c_must_not_have_the_table(self):
        rs = self.rotation()
        self.labelled(rs, "C")[0]["client_sets"] = sets(rows=0)
        _, failures = bench.report_multi(rs)
        self.assertTrue(any("C has a client_set table" in f for f in failures), failures)
        rs = self.rotation()
        self.labelled(rs, "A")[0]["client_sets"] = sets(rows=0)
        _, failures = bench.report_multi(rs)
        self.assertTrue(any("A has a client_set table" in f for f in failures), failures)

    def test_obs_041_one_round_is_not_a_comparison(self):
        _, failures = bench.report_multi(self.rotation(rounds=1))
        self.assertEqual(len([f for f in failures if "1 runs, 3 are needed" in f]), 6, "each label at each level")
        _, failures = bench.report_multi(self.rotation(rounds=2))
        self.assertEqual(len([f for f in failures if "2 runs, 3 are needed" in f]), 6)
        # The knob says how many rounds the set of runs was meant to have (above the cap: two or three).
        _, failures = bench.report_multi(self.rotation(rounds=2), rounds=2)
        self.assertEqual(failures, [])
        _, failures = bench.report_multi(self.rotation(rounds=3), rounds=3)
        self.assertEqual(failures, [])


class Reading(unittest.TestCase):
    def make_db(self, d, table=True, rows=((1_800_000_000, b"x" * 10), (1_800_000_300, b"y" * 773))):
        db = pathlib.Path(d) / "rollups.db"
        con = sqlite3.connect(db)
        con.execute("PRAGMA journal_mode = WAL")
        con.execute("CREATE TABLE rollup_minute (start INTEGER PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID")
        if table:
            con.execute("CREATE TABLE client_set (start INTEGER PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID")
            con.executemany("INSERT INTO client_set VALUES (?, ?)", rows)
        con.commit()
        con.close()
        return db

    def fake_reader(self, d, line):
        script = pathlib.Path(d) / "reader.sh"
        script.write_text(f"#!/bin/sh\necho '{line}'\n")
        script.chmod(script.stat().st_mode | stat.S_IXUSR)
        return str(script)

    def test_obs_041_the_sets_of_a_database_are_read_from_a_copy(self):
        with tempfile.TemporaryDirectory() as d, tempfile.TemporaryDirectory() as tools:
            self.make_db(d)
            before = sorted((p.name, p.stat().st_size) for p in pathlib.Path(d).iterdir())
            line = json.dumps({"slots": 2, "damaged": 0, "estimate_min": 5, "estimate_max": 7})
            got = bench.read_client_sets(d, lambda: self.fake_reader(tools, line))
            self.assertEqual((got["available"], got["rows"], got["bytes_min"], got["bytes_max"]), (True, 2, 10, 773))
            self.assertEqual((got["estimate_min"], got["estimate_max"]), (5, 7), "what the reader says is added")
            self.assertEqual(before, sorted((p.name, p.stat().st_size) for p in pathlib.Path(d).iterdir()),
                             "the data directory is as it was")

    def test_obs_041_a_database_without_the_table_is_said_to_have_none(self):
        with tempfile.TemporaryDirectory() as d:
            self.make_db(d, table=False)
            got = bench.read_client_sets(d, lambda: self.fail("no reader is needed without the table"))
            self.assertFalse(got["available"])
            self.assertIn("client_set", got["reason"])
            self.assertFalse(bench.read_client_sets(os.path.join(d, "nowhere"), lambda: "x")["available"])

    def test_obs_041_an_empty_table_is_zero_rows_and_the_reader_still_says_about_the_counts(self):
        with tempfile.TemporaryDirectory() as d, tempfile.TemporaryDirectory() as tools:
            self.make_db(d, rows=())
            line = json.dumps({"slots": 0, "hours_with_count": 0, "days_with_count": 0})
            got = bench.read_client_sets(d, lambda: self.fake_reader(tools, line))
            self.assertEqual((got["rows"], got["bytes_min"], got["hours_with_count"]), (0, None, 0))


class Keeping(unittest.TestCase):
    def test_obs_041_the_kept_directory_has_no_query_log(self):
        with tempfile.TemporaryDirectory() as d:
            root = pathlib.Path(d)
            (root / "data" / "qlog" / "seg").mkdir(parents=True)
            (root / "data" / "qlog" / "seg" / "a.seg").write_bytes(b"x" * 5000)
            (root / "data" / "qlog" / "index").write_bytes(b"y" * 100)
            (root / "data" / "rollups.db").write_bytes(b"r" * 300)
            (root / "data" / "rollups.db-wal").write_bytes(b"w" * 50)
            (root / "wayline.toml").write_text("c" * 10)
            (root / "server.log").write_text("l" * 20)
            got = bench.keep_what_is_needed(root)
            self.assertEqual(got["query_log_removed_bytes"], 5100)
            self.assertEqual(got["kept_bytes"], 380)
            self.assertFalse((root / "data" / "qlog").exists())
            for kept in ("data/rollups.db", "data/rollups.db-wal", "wayline.toml", "server.log"):
                self.assertTrue((root / kept).is_file(), kept)
            # A run without a query log has nothing to remove.
            again = bench.keep_what_is_needed(root)
            self.assertEqual((again["query_log_removed_bytes"], again["kept_bytes"]), (0, 380))


class Config(unittest.TestCase):
    def test_obs_041_the_privacy_level_reaches_the_servers_config(self):
        plain = bench.server_config(2, "/d", "udp://127.0.0.1:5301")
        self.assertNotIn("qlog", plain, "the other modes' config is as it was")
        for level in (0, 2):
            text = bench.server_config(2, "/d", "udp://127.0.0.1:5301", privacy_level=level)
            self.assertIn(f"[telemetry.qlog]\nprivacy_level = {level}\n", text)
        self.assertEqual(bench.parse_cpus("0-3,6"), {0, 1, 2, 3, 6})

    def test_obs_041_the_event_ring_size_reaches_the_servers_config(self):
        text = bench.server_config(2, "/d", "udp://127.0.0.1:5301", privacy_level=0, ring_slots=1024)
        self.assertIn("[telemetry]\nring_slots = 1024\n", text)
        self.assertNotIn("ring_slots", bench.server_config(2, "/d", "udp://127.0.0.1:5301", privacy_level=0))


if __name__ == "__main__":
    unittest.main()
