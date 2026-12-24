# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline tests of deploy/l1sig-update-prep.py: `python3 -I -B deploy/test_l1sig_update_prep.py`.

The posts are SYNTHETIC (a chain of dicts in collect's format; no transaction bytes are checked here: the
witness step copies them, and `l1sig-witness check` is the real check). On real posts the same pick was run on
the mbp against the 26 h collect of 2026-12-21 (see the commit that added this file)."""
import importlib.util
import io
import json
import os
import shutil
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("l1sig_update_prep", os.path.join(HERE, "l1sig-update-prep.py"))
M = importlib.util.module_from_spec(spec)
spec.loader.exec_module(M)

K = ["%02x" % i * 32 for i in (1, 2, 3, 4, 5)]  # committee keys; K[4] never posts (as 431e4ff1)
OUTSIDER = "ee" * 32


def chain(first, signers, slot0=1000, parent="77" * 32):
    """Posts for LEZ blocks first.. in order, one per signer in `signers`, L1 slots slot0, slot0+1, ..."""
    out = []
    for i, s in enumerate(signers):
        mid = "%064x" % (0xA0000 + first + i)
        out.append({"lez_block_id": first + i, "lez_block_hash": "%064x" % (0xB0000 + first + i),
                    "lez_prev_hash": "%064x" % (0xB0000 + first + i - 1), "lez_hash_ok": True,
                    "l1_slot": slot0 + i, "l1_block_id": "%064x" % (0xC0000 + i), "l1_final_when_read": True,
                    "tx": "ab" * 8, "tx_hash": "cd" * 32, "signature": "%0128x" % (first + i),
                    "signer": s, "parent": parent, "msg_id": mid})
        parent = mid
    return out


def doc(posts, threshold=4):
    return {"what": "test", "channel": "04" * 32, "era": "c0" * 32,
            "committee": {"keys": K, "configuration_threshold": threshold, "config_tip": "64" * 32},
            "posts": posts, "configs": [], "anomalies": [], "unreachable": [],
            "gets": ["/cryptarchia/blocks?slot_from=900&slot_to=2000", "/channel/" + "04" * 32]}


# blocks 100..: A A A B A C A A D A B C D ...
SEQ = [K[0], K[0], K[0], K[1], K[0], K[2], K[0], K[0], K[3], K[0], K[1], K[2], K[3], K[0], K[0]]


class Pick(unittest.TestCase):
    def ids(self, sig):
        return [p["lez_block_id"] for p in sig]

    def test_cover_takes_the_first_post_at_or_after_it_and_the_next_new_keys(self):
        a, sig, run = M.pick(chain(100, SEQ), K, 4, 10**9, 100, cover=102)
        self.assertEqual(a["lez_block_id"], 102)
        self.assertEqual(self.ids(sig), [103, 104, 105, 108])  # B, A, C, D: never the anchor itself
        self.assertEqual([p["lez_block_id"] for p in run], list(range(100, 109)))

    def test_without_cover_the_newest_anchor_that_has_the_threshold_after_it(self):
        a, sig, _ = M.pick(chain(100, SEQ), K, 4, 10**9, 100)
        self.assertEqual(a["lez_block_id"], 109)  # 110..113 are B C D A; after 110 only C D A
        self.assertEqual(self.ids(sig), [110, 111, 112, 113])

    def test_refuses_when_too_few_keys_follow(self):
        with self.assertRaisesRegex(M.Refuse, r"3 of the threshold 4 committee keys"):
            M.pick(chain(100, SEQ), K, 4, 10**9, 100, cover=110)

    def test_posts_above_the_lib_count_for_nothing(self):
        posts = chain(100, SEQ)  # slots 1000..1014; LIB 1011 cuts after block 111
        a, sig, run = M.pick(posts, K, 4, 1011, 100)
        self.assertEqual((a["lez_block_id"], self.ids(sig)), (107, [108, 109, 110, 111]))
        with self.assertRaisesRegex(M.Refuse, r"wait for the LIB"):
            M.pick(posts, K, 4, 1011, 100, cover=108)

    def test_a_post_not_read_from_a_final_window_ends_the_run(self):
        posts = chain(100, SEQ)
        posts[9]["l1_final_when_read"] = False  # block 109, e.g. from --recent
        a, sig, run = M.pick(posts, K, 4, 10**9, 100)
        self.assertEqual(run[-1]["lez_block_id"], 108)
        self.assertEqual(a["lez_block_id"], 102)

    def test_a_non_committee_signer_is_not_counted(self):
        seq = [K[0], OUTSIDER, K[1], OUTSIDER, K[2], K[3]]
        _, sig, _ = M.pick(chain(100, seq), K, 3, 10**9, 100, cover=100)
        self.assertEqual(self.ids(sig), [102, 104, 105])

    def test_the_checkpoint_msg_must_be_the_first_posts_parent(self):
        posts = chain(100, SEQ, parent="77" * 32)
        M.pick(posts, K, 4, 10**9, 100, checkpoint_msg="0x" + "77" * 32)
        with self.assertRaisesRegex(M.Refuse, r"not the gate's checkpointMsg"):
            M.pick(posts, K, 4, 10**9, 100, checkpoint_msg="66" * 32)

    def test_a_fork_or_repost_is_refused(self):
        posts = chain(100, SEQ)
        twin = dict(posts[3], msg_id="%064x" % 0xDEAD, signer=K[2])
        with self.assertRaisesRegex(M.Refuse, r"2 posts follow"):
            M.pick(posts + [twin], K, 4, 10**9, 100)
        with self.assertRaisesRegex(M.Refuse, r"2 posts carry LEZ block 100"):
            M.pick(posts + [dict(posts[0], msg_id="%064x" % 0xBEEF)], K, 4, 10**9, 100)

    def test_a_gap_or_a_bad_hash_ends_the_run(self):
        posts = chain(100, SEQ)
        posts[5]["lez_block_id"] = 107
        with self.assertRaisesRegex(M.Refuse, r"the run ends before a gap: the chain goes from LEZ block 104 to 107"):
            M.pick(posts, K, 4, 10**9, 100)
        posts = chain(100, SEQ)
        posts[2]["lez_hash_ok"] = False
        with self.assertRaisesRegex(M.Refuse, r"the run ends before LEZ block 102: its block hash"):
            M.pick(posts, K, 4, 10**9, 100)
        posts = chain(100, SEQ)
        posts[13]["lez_hash_ok"] = False  # after the signers of anchor 102: the update stops before it
        anchor, sig, run = M.pick(posts, K, 4, 10**9, 100, cover=102)
        self.assertEqual((anchor["lez_block_id"], self.ids(sig)), (102, [103, 104, 105, 108]))

    def test_a_post_without_a_lez_block_in_the_chain_is_refused(self):
        posts = chain(100, SEQ)
        posts[4] = dict(posts[4], lez_block_id=None)
        with self.assertRaisesRegex(M.Refuse, r"a post without a LEZ block .* follows the post of LEZ block 103"):
            M.pick(posts, K, 4, 10**9, 100)
        posts = chain(100, SEQ)  # beside a LEZ post at one parent: a fork
        with self.assertRaisesRegex(M.Refuse, r"2 posts follow the post of LEZ block 102"):
            M.pick(posts + [dict(posts[3], msg_id="%064x" % 0xFACE, lez_block_id=None)], K, 4, 10**9, 100)

    def test_the_final_slots_must_hold_the_start_through_the_lib(self):
        posts = chain(100, SEQ)
        self.assertEqual(M.pick(posts, K, 4, 2000, 100, 102, final_ranges=[(1000, 2000)])[0]["lez_block_id"], 102)
        with self.assertRaisesRegex(M.Refuse, r"the final slots read \(1000\.\.1500, 1600\.\.2000\) do not hold 1000"):
            M.pick(posts, K, 4, 2000, 100, 102, final_ranges=[(1000, 1500), (1600, 2000)])
        with self.assertRaisesRegex(M.Refuse, r"do not hold 1000 .* through the LIB 2000"):
            M.pick(posts, K, 4, 2000, 100, 102, final_ranges=[(1000, 1999)])

    def test_a_config_op_at_or_after_the_start_is_refused(self):
        posts = chain(100, SEQ)
        self.assertEqual(M.pick(posts, K, 4, 2000, 100, 102, configs=[{"l1_slot": 999}])[0]["lez_block_id"], 102)
        with self.assertRaisesRegex(M.Refuse, r"a ChannelConfig op of the channel at L1 slot 1007"):
            M.pick(posts, K, 4, 2000, 100, 102, configs=[{"l1_slot": 1007}])

    def test_no_first_post_or_first_post_not_final(self):
        with self.assertRaisesRegex(M.Refuse, r"no post carries LEZ block 99"):
            M.pick(chain(100, SEQ), K, 4, 10**9, 99)
        with self.assertRaisesRegex(M.Refuse, r"above the LIB 999"):
            M.pick(chain(100, SEQ), K, 4, 999, 100)


class Main(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.mkdtemp(prefix="l1sig-update-prep-test-")

    def tearDown(self):
        shutil.rmtree(self.d)

    def write(self, name, d):
        p = os.path.join(self.d, name)
        with open(p, "w") as f:
            json.dump(d, f)
        return p

    def run_main(self, *args):
        o, e = io.StringIO(), io.StringIO()
        with redirect_stdout(o), redirect_stderr(e):
            rc = M.main(list(args))
        return rc, o.getvalue(), e.getvalue()

    def test_writes_the_witness_and_the_pick_from_two_merged_files(self):
        posts = chain(100, SEQ)
        p1, p2 = self.write("a.json", doc(posts[:7])), self.write("b.json", doc(posts[5:]))
        out = os.path.join(self.d, "out")
        rc, o, e = self.run_main("--posts", p1, "--posts", p2, "--lib", "2000", "--from", "100",
                                 "--cover", "102", "--out", out)
        self.assertEqual(rc, 0, e)
        self.assertIn("ANCHOR=102\nSIGN=103,104,105,108\n", o)
        self.assertIn("--to 102 --witness", o)
        with open(os.path.join(out, "w.json")) as f:
            w = json.load(f)
        self.assertEqual(w["kind"], "update")
        self.assertEqual(w["anchor"]["block_id"], 102)
        self.assertEqual(len(w["posts"]), 9)
        self.assertEqual([i for i, p in enumerate(w["posts"]) if p["sig"]], [3, 4, 5, 8])
        self.assertEqual(w["committee"]["threshold"], 4)
        with open(os.path.join(out, "pick.json")) as f:
            self.assertEqual(json.load(f)["signers"], [103, 104, 105, 108])

    def test_refusal_exits_1_and_writes_no_witness(self):
        out = os.path.join(self.d, "out")
        rc, _, e = self.run_main("--posts", self.write("a.json", doc(chain(100, SEQ))), "--lib", "2000",
                                 "--from", "100", "--cover", "110", "--out", out)
        self.assertEqual(rc, 1)
        self.assertIn("REFUSED", e)
        self.assertFalse(os.path.exists(os.path.join(out, "w.json")))

    def test_a_committee_change_between_files_is_refused(self):
        d2 = doc(chain(100, SEQ)[5:])
        d2["committee"]["configuration_threshold"] = 3
        rc, _, e = self.run_main("--posts", self.write("a.json", doc(chain(100, SEQ)[:7])),
                                 "--posts", self.write("b.json", d2), "--lib", "2000", "--from", "100",
                                 "--out", os.path.join(self.d, "out"))
        self.assertEqual(rc, 2)
        self.assertIn("configuration_threshold differs", e)

    def test_a_final_copy_wins_whatever_the_order(self):
        posts = chain(100, SEQ)
        early = doc([dict(p, l1_final_when_read=False) for p in posts[6:]])
        early["gets"] = ["/cryptarchia/blocks/" + "aa" * 32]
        out = os.path.join(self.d, "out")
        rc, o, e = self.run_main("--posts", self.write("recent.json", early), "--posts", self.write("final.json", doc(posts)),
                                 "--lib", "2000", "--from", "100", "--cover", "102", "--out", out)
        self.assertEqual(rc, 0, e)
        self.assertIn("SIGN=103,104,105,108", o)
        changed = doc([dict(posts[7], tx="ff" * 8)])
        rc, _, e = self.run_main("--posts", self.write("final2.json", doc(posts)), "--posts", self.write("x.json", changed),
                                 "--lib", "2000", "--from", "100", "--out", out)
        self.assertEqual(rc, 2)
        self.assertIn("read twice with different transactions", e)

    def test_collect_anomalies_are_refused(self):
        d = doc(chain(100, SEQ))
        d["anomalies"] = [{"what": "a signature did not verify"}]
        rc, _, e = self.run_main("--posts", self.write("a.json", d), "--lib", "2000", "--from", "100",
                                 "--out", os.path.join(self.d, "out"))
        self.assertEqual(rc, 2)
        self.assertIn("collect recorded 1 anomalies and 0 blocks it could not read", e)

    def test_earlier_outputs_are_removed_and_no_stale_witness_is_named(self):
        out = os.path.join(self.d, "out")
        os.makedirs(out)
        for n in M.OUTPUTS:
            with open(os.path.join(out, n), "w") as f:
                f.write("old")
        rc, o, e = self.run_main("--posts", self.write("a.json", doc(chain(100, SEQ))), "--lib", "2000",
                                 "--from", "100", "--cover", "110", "--out", out)
        self.assertEqual(rc, 1)
        self.assertEqual(sorted(os.listdir(out)), [])
        rc, o, e = self.run_main("--posts", self.write("a.json", doc(chain(100, SEQ))), "--lib", "2000",
                                 "--from", "100", "--cover", "102", "--out", out)
        self.assertEqual(rc, 0, e)
        self.assertNotIn("w.bin", os.listdir(out))
        self.assertIn("--witness <w.bin: run again with --witness-bin>", o)

    def test_posts_read_to_below_the_lib_given_cut_the_run_there(self):
        d = doc(chain(100, SEQ))
        d["gets"] = ["/cryptarchia/blocks?slot_from=900&slot_to=1500"]
        rc, o, e = self.run_main("--posts", self.write("a.json", d), "--lib", "2000", "--from", "100", "--cover", "102",
                                 "--out", os.path.join(self.d, "out"))
        self.assertEqual(rc, 0, e)
        self.assertIn("all at or below the LIB 1500 (the final slots read stop there; the LIB given was 2000)", o)
        rc, _, e = self.run_main("--posts", self.write("c.json", d), "--lib", "2000", "--from", "100", "--cover", "110",
                                 "--out", os.path.join(self.d, "out"))
        self.assertEqual(rc, 1)
        self.assertIn("(the final slots read stop at 1500, before the LIB 2000: read slots 1501..2000 too)", e)
        d["gets"] = ["/cryptarchia/blocks?slot_from=1003&slot_to=2000"]
        rc, _, e = self.run_main("--posts", self.write("b.json", d), "--lib", "2000", "--from", "100",
                                 "--out", os.path.join(self.d, "out"))
        self.assertEqual(rc, 1)
        self.assertIn("the start post's L1 slot 1000 is not inside the final slots read (1003..2000)", e)

    def test_node_windows_are_cut_and_filled_to_the_lib_it_reads(self):
        self.assertEqual(M.windows_to(["900:1200"], 25_000), [(900, 1200), (1201, 11200), (11201, 21200), (21201, 25000)])
        self.assertEqual(M.windows_to(["900:99999"], 1500), [(900, 1500)])
        self.assertEqual(M.windows_to(["1600:1700", "900:1000"], 1500), [(900, 1000), (1001, 1500)])
        posts, real, got = chain(100, SEQ), M.run_tool, []

        def fake(cmd):
            if "collect" not in cmd:
                return real(cmd)
            lo, hi = (int(x) for x in cmd[cmd.index("--slots") + 1].split(":"))
            got.append((lo, hi))
            d = doc([q for q in posts if lo <= q["l1_slot"] <= hi])
            d["gets"] = [f"/cryptarchia/blocks?slot_from={lo}&slot_to={hi}"]
            with open(cmd[cmd.index("--out") + 1], "w") as f:
                json.dump(d, f)
            return ""
        saved = M.lib_slot, M.run_tool
        M.lib_slot, M.run_tool = (lambda node: 1500), fake
        try:
            for w, want in (("900:1005", [(900, 1005), (1006, 1500)]), ("900:99999", [(900, 1500)])):
                got.clear()
                rc, o, e = self.run_main("--node", "http://node", "--slots", w, "--channel", "04" * 32, "--era", "c0" * 32,
                                         "--from", "100", "--cover", "102", "--out", os.path.join(self.d, "n"))
                self.assertEqual((rc, got), (0, want), e)
                self.assertIn("SIGN=103,104,105,108", o)
                self.assertIn("all at or below the LIB 1500\n", o)
        finally:
            M.lib_slot, M.run_tool = saved

    def test_usage(self):
        with redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                M.main(["--posts", "x", "--from", "1", "--out", self.d])  # no --lib


if __name__ == "__main__":
    unittest.main()
