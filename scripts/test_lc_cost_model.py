#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Tests of scripts/lc_cost_model.py (standard library only, offline).

  PYTHONDONTWRITEBYTECODE=1 python3 -I scripts/test_lc_cost_model.py     # from the repository root

Read-only: no test writes docs/LC-COSTS.md or any input; changed inputs are copies in memory.
"""
import copy
import pathlib
import io
import os
import re
import sys
import unittest
from contextlib import redirect_stderr, redirect_stdout

sys.dont_write_bytecode = True  # python3 -I ignores PYTHONDONTWRITEBYTECODE (-I implies -E)
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import lc_cost_model as m  # noqa: E402

PUB = (
    "2026-11-17T17:52:46Z loop start pid 1 interval 1800 floor 300000000\n"
    "2026-11-17T18:23:15Z sent u20261117T182248Z rc 0 tx aa block 21769 slot 11600288 -> 11600448 "
    "(Sepolia finalized 11600448, signature 11600513, 506/512, 9285203 cycles) balance 4818698096 -> 4744194288 (fee 74503808)\n"
)
HOF = (
    "2026-11-18T20:16:46Z period Begin tx bb block 27983 gas 3194827 fee 25778080 (period update for period 1417; 494/512 signers)\n"
    "2026-11-18T20:17:10Z period Finish tx cc block 27984 gas 9572075 fee 76799344\n"
    "2026-11-18T20:17:23Z finality tx dd block 27985 gas 9455895 fee 85336471 slot 11608064 -> 11608192 updates 46 next 0x80 "
    "(492/512 signers; current) balance 26349336537\n"
    "2026-11-18T19:46:33Z finality tx ee block 27862 gas 9480371 fee 76074816 slot 11607904 -> 11608064 updates 44 next unknown "
    "(494/512 signers; NEXT) balance 26537250432\n"
)


class Parsing(unittest.TestCase):
    def test_public_line(self):
        rows = m.parse_public(PUB)
        self.assertEqual(len(rows), 1)
        r = rows[0]
        self.assertEqual((r["block"], r["gas"], r["fee"], r["signers"]), (21769, 9285203, 74503808, 506))
        self.assertEqual(r["balance_before"] - r["balance_after"], r["fee"], "the fee is the balance drop")
        self.assertEqual(r["t_sent"] - r["t_start"], 27)

    def test_handoff_lines_and_the_finish_inherits_its_begin(self):
        rows = m.parse_handoff(HOF)
        self.assertEqual([r["kind"] for r in rows], ["period-begin", "period-finish", "finality", "rotation"])
        self.assertEqual(rows[1]["signers"], 494)
        self.assertEqual(rows[1]["period"], 1417)

    def test_every_logged_fee_is_the_balance_drop(self):
        _, pub, _ = m.load()
        for r in pub:
            self.assertEqual(r["balance_before"] - r["balance_after"], r["fee"])


class Statistics(unittest.TestCase):
    def test_nearest_rank_and_median(self):
        xs = list(range(1, 21))
        self.assertEqual(m.nearest_rank(xs, 0.95), 19)
        self.assertEqual(m.nearest_rank(xs, 1.0), 20)
        s = m.summary([5, 1, 3, 2, 4])
        self.assertEqual((s["n"], s["min"], s["median"], s["p95"], s["max"]), (5, 1, 3, 5, 5))
        self.assertEqual(m.summary([1, 2, 3, 4])["median"], 2.5)

    def test_fit_is_exact_on_a_line(self):
        a, b, res = m.fit([0, 1, 2, 3], [10, 13, 16, 19])
        self.assertAlmostEqual(a, 10)
        self.assertAlmostEqual(b, 3)
        self.assertAlmostEqual(res, 0)


class FeeModel(unittest.TestCase):
    def test_next_base_fee_matches_market_rs(self):
        # Above target: +max(1, base * dev / (target * 8)); below: -(base * dev / (target * 8)), floor 8.
        self.assertEqual(m.next_base_fee(8, 9_500_000, 5_000_000, 8, 8), 9)
        self.assertEqual(m.next_base_fee(9, 9_500_000, 5_000_000, 8, 8), 10)
        self.assertEqual(m.next_base_fee(9, 0, 5_000_000, 8, 8), 8)
        self.assertEqual(m.next_base_fee(8, 0, 5_000_000, 8, 8), 8)
        self.assertEqual(m.next_base_fee(8, 5_000_000, 5_000_000, 8, 8), 8)
        self.assertEqual(m.next_base_fee(80, 10_000_000, 5_000_000, 8, 8), 90)

    def test_the_model_reproduces_every_logged_fee(self):
        inp, pub, hof = m.load()
        pred = m.model_fees(pub + hof, inp)
        bad = [(r["block"], r["fee"], p) for r, p in pred if p != r["fee"]]
        self.assertEqual(bad, [], "every fee in both logs, from gas, bytes and the base-fee rule")
        self.assertGreater(len(pred), 100)

    def test_wire_bytes_grow_98_per_missing_signer_on_every_row(self):
        inp, pub, hof = m.load()
        ic = m.wire_intercepts(pub + hof, inp)
        for r in pub + hof:
            w = m.derived_wire(r)
            if w is None:
                continue
            want = ic[(r["log"], r["kind"])] + m.key_bytes(r, 98) * (512 - r["signers"])
            self.assertEqual(w, want, f"block {r['block']}")

    def test_one_base_fee_rise_and_it_follows_a_block_above_target(self):
        _, pub, hof = m.load()
        rows = pub + hof
        raised = [r for r in rows if r["fee"] % 8]
        self.assertEqual([r["block"] for r in raised], [27985])
        before = [r for r in rows if r["block"] == 27984]
        self.assertGreater(sum(r["gas"] for r in before), 5_000_000)


class Projections(unittest.TestCase):
    def test_per_day_scales_with_cadence_and_base_fee(self):
        inp, _, hof = m.load()
        n30, g30, f30 = m.per_day(inp, hof, 1800)
        n60, g60, f60 = m.per_day(inp, hof, 3600)
        self.assertAlmostEqual(n30, 48)
        self.assertAlmostEqual(n60, 24)
        self.assertGreater(g30, g60)
        _, _, f30x2 = m.per_day(inp, hof, 1800, base_scale=2)
        self.assertAlmostEqual(f30x2, 2 * f30)

    def test_one_transaction_limit_from_the_fit_matches_the_executor_sweep(self):
        inp, pub, hof = m.load()
        fits = m.gas_fits(inp, pub, hof)
        a, b = fits["lc-handoff"][0], fits["lc-handoff"][1]
        # The sweep (local executor, synthetic committee) puts the limit at about 442 signers.
        lowest = 512 - int((10_000_000 - a) // b)
        self.assertIn(lowest, range(438, 447))

    def test_gas_does_not_grow_with_the_number_of_updates(self):
        # P9: after the signer effect, the slope over the run is within +-100 gas per update.
        inp, pub, hof = m.load()
        for g in (pub, [r for r in hof if r["kind"] == "finality"]):
            a, b, _ = m.fit([512 - r["signers"] for r in g], [r["gas"] for r in g])
            res = [r["gas"] - (a + b * (512 - r["signers"])) for r in g]
            _, slope, _ = m.fit(list(range(len(g))), res)
            self.assertLess(abs(slope), 100)


class ReviewFindings(unittest.TestCase):
    def test_the_period_finish_and_the_rotation_need_more_signers_than_a_finality_update(self):
        inp, pub, hof = m.load()
        a, b = m.gas_fits(inp, pub, hof)["lc-handoff"][:2]
        finality_lowest = 512 - int((10_000_000 - a) // b)
        limits = {k: lim for k, _, lim, _ in m.per_kind_limits(inp, hof)}
        self.assertEqual(len(limits), 2)
        for k, lim in limits.items():
            self.assertGreater(lim, finality_lowest, k)

    def test_small_groups_get_raw_values_not_percentiles(self):
        inp, pub, hof = m.load()
        out = m.gen_public_stats(inp, pub, hof)
        for line in out.splitlines():
            if "period Finish" in line or "rotation" in line:
                self.assertIn("raw values", line)

    def test_the_private_estimate_has_a_fixed_cost_and_reads_its_inputs(self):
        inp, pub, hof = m.load()
        out = m.gen_private(inp, pub, hof)
        self.assertIn("fixed cost", out)
        # The two-point line passes through the recorded 676 s claim run, not through the origin.
        self.assertNotIn("7,283.0 s run", out)

    def test_log_statements_are_limited_to_anchor_blocks(self):
        inp, pub, hof = m.load()
        self.assertIn("RECEIPT-LOG", m.gen_amortised(inp, pub, hof))
        self.assertIn("STATE statement", m.gen_latency(inp, pub, hof))


ROOT = pathlib.Path(__file__).resolve().parent.parent
P6_RECORD = ROOT / "docs/lc-costs-data/p6-resources-20261224.txt"


def p6_figures(record_text):
    """The P6 figures as LC-COSTS.md writes them, from the record: the daemon's reading and the sends' rows."""
    cli, daemon = [], None
    for line in record_text.splitlines():
        f = line.split()
        if f and f[0] == "cli":
            cli.append({"elapsed": f[3], "cpu": f[4], "rss": int(f[5])})
        elif f and f[0] == "daemon":
            daemon = {"etime": f[2], "cpu": f[3], "rss": int(f[4])}
    sends = [c for c in cli if c["rss"] >= 10_000]  # the 3 MB row matched no applied update (see the record)

    def secs(clock):  # [[hh:]mm:]ss[.ff] as ps prints it
        v = 0.0
        for part in clock.split(":"):
            v = v * 60 + float(part)
        return v

    h, m, s = (int(x) for x in daemon["etime"].split(":"))
    return {
        "daemon_cpu": f"{secs(daemon['cpu']):.2f} s of CPU",
        "daemon_time": f"in {h} h {m + (1 if s >= 30 else 0)} min",
        "daemon_rss": f"{daemon['rss']:,} KB in memory",
        "send_time": f"{max(int(secs(c['elapsed'])) for c in sends)} s, {max(secs(c['cpu']) for c in sends):.2f} s of CPU",
        "send_peak": f"up to {max(c['rss'] for c in sends):,} KB",
        "send_rows": "two sends: " + " and ".join(f"{c['rss']:,} KB" for c in sends),
    }


def p6_section(doc):
    return doc.split("## P6: off-chain resources", 1)[1].split("\n## ", 1)[0]


class OffChainResources(unittest.TestCase):
    """RFP-021 P6: the follower's CPU, RAM and time in docs/LC-COSTS.md equal the run record."""

    def test_rfp021_p6_resources_equal_their_record(self):
        record = P6_RECORD.read_text()
        section = " ".join(p6_section((ROOT / "docs/LC-COSTS.md").read_text()).split())
        figures = p6_figures(record)
        self.assertEqual(len(figures), 6)
        for name, text in figures.items():
            self.assertIn(text, section, f"P6 {name}: {text!r} is not what LC-COSTS.md says")
        self.assertIn("docs/lc-costs-data/p6-resources-20261224.txt", section)
        # Each figure changed by one unit in the record no longer matches the document.
        for old, new in (("0:04.39", "0:04.40"), ("11:55:36", "11:56:36"), (" 7984", " 7985"),
                         ("00:13 0:00.41 79376", "00:14 0:00.41 79376"), ("0:00.41 79376", "0:00.42 79376"),
                         ("79376", "79377"), ("77808", "77809")):
            changed = record.replace(old, new, 1)
            self.assertNotEqual(changed, record, old)
            self.assertFalse(all(t in section for t in p6_figures(changed).values()), f"a change of {old} went unseen")


class Document(unittest.TestCase):
    def test_the_document_is_what_the_model_writes(self):
        inp, pub, hof = m.load()
        with open(m.DOC) as f:
            doc = f.read()
        self.assertEqual(m.render(doc, inp, pub, hof), doc, "run python3 -I scripts/lc_cost_model.py --write")

    def test_every_input_has_a_label_and_a_source(self):
        inp, _, _ = m.load()
        labels = {"public-chain", "local", "synthetic", "constant", "spec", "modelled", "testnet"}
        for label in labels:
            self.assertIn(f"{label} = ", inp["about"], f"label {label} is defined in inputs.json 'about'")
        for group in ("chain", "lez", "precompile", "storage", "private_model", "v041_executor", "v041_private"):
            for k, v in inp[group].items():
                self.assertIn(v["label"], labels, k)
                self.assertTrue(v["src"], k)
        for a in inp["actions"]:
            self.assertIn(a["label"], labels, a["action"])
            self.assertTrue(a["src"], a["action"])
            if "exec" in a:
                self.assertTrue(a["exec_src"], a["action"])
            for ref, _ in a.get("v041", []):
                self.assertIsInstance(m.v041_value(inp, ref), int, f"{a['action']}: {ref}")
        sw = inp["v041_sweep"]
        for v in (sw, sw["finish"], sw["begin_rule"]):
            self.assertIn(v["label"], labels)
            self.assertTrue(v["src"])
        for r in sw["rows"]:
            self.assertTrue(r["src"], r["signers"])
        for r in inp["executor_sweep"]["rows"]:
            self.assertEqual(set(r), {"signers", "one_tx", "begin", "finish"})


def block(doc, name):
    """The text between a generated block's markers."""
    mt = re.search(rf"<!-- BEGIN GENERATED {re.escape(name)} -->\n(.*?)<!-- END GENERATED {re.escape(name)} -->", doc, re.S)
    assert mt, name
    return mt.group(1)


class GeneratedBlocks(unittest.TestCase):
    """One test per generated block of docs/LC-COSTS.md: the block is exactly what the model writes from the raw
    logs and inputs.json (the RFP-021 P rows map onto these in docs/rfp/TESTS.md)."""

    @classmethod
    def setUpClass(cls):
        cls.inp, cls.pub, cls.hof = m.load()
        with open(m.DOC) as f:
            cls.doc = f.read()

    def current(self, name):
        self.assertEqual(block(self.doc, name), m.SECTIONS[name](self.inp, self.pub, self.hof) + "\n", f"{name}: run python3 -I scripts/lc_cost_model.py --write")

    def test_every_generated_block_has_its_own_test(self):
        names = {n[len("test_the_"):-len("_block_is_current")].replace("_", "-") for n in dir(self) if n.endswith("_block_is_current")}
        self.assertEqual(names, set(m.SECTIONS))

    def test_the_snapshot_block_is_current(self):
        self.current("snapshot")

    def test_the_actions_block_is_current(self):
        self.current("actions")

    def test_the_public_stats_block_is_current(self):
        self.current("public-stats")

    def test_the_fee_model_block_is_current(self):
        self.current("fee-model")

    def test_the_participation_block_is_current(self):
        self.current("participation")

    def test_the_cadence_block_is_current(self):
        self.current("cadence")

    def test_the_amortised_block_is_current(self):
        self.current("amortised")

    def test_the_latency_block_is_current(self):
        self.current("latency")

    def test_the_storage_block_is_current(self):
        self.current("storage")

    def test_the_p9_block_is_current(self):
        self.current("p9")

    def test_the_private_block_is_current(self):
        self.current("private")

    def test_the_precompile_block_is_current(self):
        self.current("precompile")

    def test_the_handoff_block_is_current(self):
        self.current("handoff")

    def test_the_reward_block_is_current(self):
        self.current("reward")


def bumped(inp, path, by=1):
    """A copy of inp with the number at path (keys and list indexes) changed by `by`."""
    out = copy.deepcopy(inp)
    node = out
    for k in path[:-1]:
        node = node[k]
    node[path[-1]] += by
    return out


class V041(unittest.TestCase):
    """The LEZ v0.4.1 columns (8f8c11d) and the measured proof size (2de1f76e) come from inputs.json."""

    @classmethod
    def setUpClass(cls):
        cls.inp, cls.pub, cls.hof = m.load()

    def changes(self, section, path):
        before = m.SECTIONS[section](self.inp, self.pub, self.hof)
        after = m.SECTIONS[section](bumped(self.inp, path), self.pub, self.hof)
        self.assertNotEqual(before, after, f"{'/'.join(map(str, path))} does not reach the {section} block")

    def test_every_v041_executor_count_reaches_the_actions_table(self):
        for k in self.inp["v041_executor"]:
            with self.subTest(k):
                self.changes("actions", ["v041_executor", k, "v"])
        # The 427 and 342 FinalityBegin / FinalityFinish cells are the sweep's own rows.
        for i, r in enumerate(self.inp["v041_sweep"]["rows"]):
            if r["signers"] in (427, 342):
                self.changes("actions", ["v041_sweep", "rows", i, "whole"])
        self.changes("actions", ["v041_sweep", "finish", "v"])

    def test_every_v041_sweep_row_reaches_the_participation_table(self):
        for i, r in enumerate(self.inp["v041_sweep"]["rows"]):
            with self.subTest(r["signers"]):
                self.changes("participation", ["v041_sweep", "rows", i, "whole"])
        self.changes("participation", ["v041_sweep", "finish", "v"])

    def test_the_v041_proof_size_reaches_the_private_block(self):
        for k in self.inp["v041_private"]:
            with self.subTest(k):
                self.changes("private", ["v041_private", k, "v"])

    def test_check_fails_when_an_input_changes(self):
        cases = [
            ["v041_executor", "finality_sepolia", "v"],
            ["v041_sweep", "rows", 7, "whole"],
            ["v041_sweep", "finish", "v"],
            ["v041_private", "proof_bytes", "v"],
            ["actions", 2, "gas", 0],
            ["actions", 11, "exec"],
            ["lez", "max_gas_exec", "v"],
        ]
        real = m.load
        out, err = io.StringIO(), io.StringIO()
        try:
            with redirect_stdout(out), redirect_stderr(err):
                self.assertEqual(m.main(["--check"]), 0)
                for path in cases:
                    with self.subTest("/".join(map(str, path))):
                        bad = bumped(self.inp, path)
                        m.load = lambda root=m.ROOT, bad=bad: (bad, self.pub, self.hof)
                        self.assertEqual(m.main(["--check"]), 1)
                        m.load = real
        finally:
            m.load = real
        self.assertIn("docs/LC-COSTS.md is stale", err.getvalue())

    def test_every_statement_and_claim_fits_one_transaction(self):
        # P1: each statement kind, both reference consumers and AssertAnchor fit one transaction under the cap,
        # at rc3 (gas on a chain, or the executor count) and on v0.4.1 (executor) where measured.
        cap = self.inp["lez"]["max_gas_exec"]["v"]
        rows = [a for a in self.inp["actions"] if a["action"].startswith(("Statement", "Reference consumer", "AssertAnchor"))]
        self.assertEqual(len(rows), 6)
        for a in rows:
            for v in [a["gas"], a.get("exec")] + [m.v041_value(self.inp, ref) for ref, _ in a.get("v041", [])]:
                if v is not None:
                    self.assertLess(v, cap, a["action"])
        gas = [a["gas"] for a in rows if not a["action"].startswith("AssertAnchor")]
        self.assertIn(f"{min(gas):,}–{max(gas):,} gas per statement", m.gen_amortised(self.inp, self.pub, self.hof))

    def test_the_hand_typed_v041_tables_agree_with_inputs(self):
        # The two v0.4.1 tables outside the generated blocks (8f8c11d) repeat inputs.json's executor counts: they
        # must equal them, and their delta, % of cap, margin and fee columns must be the arithmetic of their cells.
        with open(m.DOC) as f:
            doc = f.read()
        cap = self.inp["lez"]["max_gas_exec"]["v"]
        num = lambda s: int(re.match(r"\+?([\d,]+)", s).group(1).replace(",", ""))  # noqa: E731

        def rows(head):
            lines = doc[doc.index(head):].splitlines()[2:]
            return [[c.strip() for c in l.strip().strip("|").split("|")] for l in lines[: next(i for i, l in enumerate(lines) if not l.startswith("|"))]]

        pairs = []
        for a in self.inp["actions"]:
            if isinstance(a.get("gas"), list) or a["action"].startswith("Rotation"):
                gas = a["gas"] if isinstance(a["gas"], list) else [a["gas"]]
                pairs += [(g, m.v041_value(self.inp, ref)) for g, (ref, _) in zip(gas, a["v041"])]
        fixture = rows("| Scenario (same fixtures) |")
        self.assertEqual(sorted((num(r[1]), num(r[2])) for r in fixture), sorted(pairs))
        for r in fixture:
            rc3, v = num(r[1]), num(r[2])
            self.assertEqual(r[3], f"+{v - rc3:,} (+{(v - rc3) / rc3 * 100:.2f}%)", r[0])
            self.assertEqual(r[4], f"{v / cap * 100:.2f}%", r[0])
            self.assertEqual(num(r[5]), cap - v, r[0])
            self.assertEqual(r[6].startswith("No"), v * 100 < m.WITHIN_PCT * cap, r[0])
        lez = self.inp["lez"]
        execs = {e["v"] for e in self.inp["v041_executor"].values()}
        chain = rows("| Action (local v0.4.1 sequencer, base 8/8) |")
        self.assertEqual(len(chain), 5)
        for r in chain:
            ex, gas, wire, fee = num(r[1]), num(r[2]), num(r[5]), num(r[6])
            self.assertIn(ex, execs, r[0])
            self.assertEqual(r[3], f"{gas / cap * 100:.2f}%", r[0])
            self.assertEqual(num(r[4]), cap - gas, r[0])
            self.assertEqual(fee, lez["base_fee_exec_min"]["v"] * gas + lez["base_fee_stor_min"]["v"] * wire, r[0])

    def test_each_action_label_matches_its_v041_inputs(self):
        sweep_label = self.inp["v041_sweep"]["label"]
        for a in self.inp["actions"]:
            for ref, _ in a.get("v041", []):
                lab = sweep_label if ref.startswith("sweep/") else self.inp["v041_executor"][ref]["label"]
                self.assertEqual(lab, a["label"], f"{a['action']}: {ref}")

    def test_the_v041_cutoffs_follow_from_the_sweep(self):
        # P1/P3: one finality transaction fits down to 442/512 on v0.4.1, 441 is over the cap, and the two-step
        # split (FinalityBegin + FinalityFinish) fits every row down to the 342/512 floor.
        cap = self.inp["lez"]["max_gas_exec"]["v"]
        sw = m.sweep_v041(self.inp)
        fits = sorted(s for s, r in sw.items() if r["whole"] <= cap)
        self.assertEqual(fits[0], 442)
        self.assertEqual(max(s for s, r in sw.items() if r["whole"] > cap), 441)
        self.assertEqual(min(sw), 342)
        for s, r in sw.items():
            self.assertLess(r["begin"], cap, s)
            self.assertLess(r["finish"], cap, s)
        out = m.gen_participation(self.inp, self.pub, self.hof)
        w = sw[442]["whole"]
        self.assertIn(f"| 442 | — | sweep (v0.4.1) | — | {w:,} ({w / cap * 100:.2f}%) |", out)
        self.assertIn(f"margin {cap - w:,} — cutoff", out)
        self.assertRegex(out, r"\| 441 \|.*over 10M in 1 tx\) \|")

    def test_the_v041_sweep_rows_are_the_ones_sweep_rs_runs(self):
        with open(os.path.join(m.ROOT, "lez-bridge", "attest", "cycles", "src", "sweep.rs")) as f:
            src = f.read()
        run = src[src.index("pub fn run()"):src.index("pub struct Synthetic")]
        ns = [int(x) for x in re.search(r"for n in \[([^\]]+)\]", run).group(1).replace("usize", "").split(",")]
        self.assertEqual([r["signers"] for r in self.inp["v041_sweep"]["rows"]], ns)
        # sweep.rs composes Begin = actor - FINAL_EXP and Finish = FINAL_EXP + the rest: they add up to the whole.
        self.assertIn("actor - FINAL_EXP", run)
        self.assertIn("FINAL_EXP + rest", run)


class RawRecords(unittest.TestCase):
    """The numbers inputs.json takes from records in this tree agree with those records."""

    @classmethod
    def setUpClass(cls):
        cls.inp, _, _ = m.load()

    def read(self, *parts):
        with open(os.path.join(m.ROOT, *parts)) as f:
            return f.read()

    def test_the_v041_proof_size_matches_the_testnet_record(self):
        # P2 proof size: every proof on the public Logos testnet (LEZ v0.4.1), as the read-only scan recorded it.
        text = self.read("public-demo", "prove", "private-tx-size-20261224", "proofs.out")
        sizes = [int(x) for x in re.findall(r"^  proof \d+ bytes (\d+) ", text, re.M)]
        v4 = self.inp["v041_private"]
        self.assertEqual(len(sizes), v4["private_txs"]["v"])
        self.assertEqual(set(sizes), {v4["proof_bytes"]["v"]})

    def test_rc3_counts_match_their_raw_records(self):
        run = self.read("lez-bridge", "attest", "cycles", "results", "run-20261114-rc3.txt")
        pins_src = self.read("lez-bridge", "attest", "cycles", "tests", "public_cycles.rs")
        pins = {k: int(v.replace("_", "")) for k, v in re.findall(r'\("([^"]+)", ([\d_]+)\)', pins_src.split("const SPLIT")[0])}
        checked = 0
        for a in self.inp["actions"]:
            for value, src in [(a.get("gas"), a["src"]), (a.get("exec"), a.get("exec_src", ""))]:
                if "run-20261114-rc3.txt" in src.split(" (")[0]:
                    (n,) = [int(x) for x in re.findall(r"user=(\d+)", src)]
                    self.assertEqual(value, n, a["action"])
                    self.assertIn(f"user={n} ", run, a["action"])
                    checked += 1
                if src.startswith("lez-bridge/attest/cycles/tests/public_cycles.rs MEASURED"):
                    names = re.findall(r"'([^']+)'", src)
                    vals = value if isinstance(value, list) else [value]
                    self.assertEqual([pins[k] for k in names], vals, a["action"])
                    checked += len(vals)
        self.assertEqual(checked, 11, "4 run-record counts and 7 pinned counts")

    def test_v041_numbers_agree_with_design_md(self):
        # DESIGN.md §9.3 / §9.3d is the only other copy of the v0.4.1 executor counts in the tree (both written in
        # 8f8c11d; no run output is committed): the two copies must not drift apart.
        design = self.read("DESIGN.md")
        sec = design[design.index("### 9.3 Measured cycles"):design.index("### 9.4 ")]
        for k, v in self.inp["v041_executor"].items():
            self.assertIn(f"{v['v']:,}", sec, k)
        sw = m.sweep_v041(self.inp)
        for r in self.inp["v041_sweep"]["rows"]:
            if r["src"].startswith("DESIGN.md"):
                s = r["signers"]
                want = [sw[s]["begin"], sw[s]["finish"]] if "composed" in r["src"] else [sw[s]["whole"]]
                for x in want:
                    self.assertIn(f"{x:,}", sec, s)
        self.assertIn(f"{self.inp['v041_sweep']['finish']['v']:,}", sec)


if __name__ == "__main__":
    unittest.main()
