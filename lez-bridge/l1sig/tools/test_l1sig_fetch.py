# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline tests of l1sig-fetch.py (fixture mode: no network). Run from the repository root:
PYTHONDONTWRITEBYTECODE=1 python3 -I lez-bridge/l1sig/tools/test_l1sig_fetch.py
With --write-vectors it also (re)writes the witness files the Rust test tests/witness_json.rs reads."""
import importlib.util
import json
import os
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
DATA = os.path.join(HERE, "..", "testdata")
ANSWERS = os.path.join(DATA, "node-answers")
sys.path.insert(0, HERE)
import l1sig_ref as R  # noqa: E402

_spec = importlib.util.spec_from_file_location("l1sig_fetch", os.path.join(HERE, "l1sig-fetch.py"))
F = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(F)

CHANNEL = "01" * 32
RECENT = sorted(f[len("block-"):-len(".json")] for f in os.listdir(ANSWERS) if f.startswith("block-"))


def collect(tmp, extra=()):
    out = os.path.join(tmp, "posts.json")
    F.main(["collect", "--fixture", ANSWERS, "--channel", CHANNEL, "--slots", "3440000:3457999",
            "--block-ids", ",".join(RECENT), "--out", out, *extra])
    with open(out) as f:
        return out, json.load(f)


class Collect(unittest.TestCase):
    def test_collect_reproduces_the_committed_posts(self):
        with tempfile.TemporaryDirectory() as tmp:
            _, doc = collect(tmp)
        with open(os.path.join(DATA, "testnet-0101-posts.json")) as f:
            want = json.load(f)
        self.assertEqual([p["lez_block_id"] for p in doc["posts"]], [83003, 83047, 83048, 83049, 83050, 83051, 83052])
        for got, exp in zip(doc["posts"], want["posts"]):
            for k in ("tx", "tx_hash", "signature", "signer", "parent", "msg_id", "lez_block_hash", "signer_index", "l1_slot"):
                self.assertEqual(got[k], exp[k], k)
        self.assertEqual(doc["committee"]["keys"], want["committee"]["keys"])
        self.assertEqual(doc["committee"]["configuration_threshold"], 3)
        self.assertEqual(doc["configs"], [])
        # only GETs of the documented node paths (fixture mode: none left the machine)
        self.assertTrue(all(g.startswith(("/cryptarchia/blocks", "/channel/")) for g in doc["gets"]))
        self.assertEqual(len(doc["gets"]), 1 + len(RECENT) + 1)

    def test_wrong_era_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(SystemExit) as e:
                collect(tmp, ["--era", "11" * 32])
            self.assertIn("transaction hash differs", str(e.exception))

    def test_scan_fixture(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "scan.jsonl")
            F.main(["scan", "--fixture", ANSWERS, "--channel", CHANNEL, "--from", "3440000", "--to", "3457999", "--step", "18000",
                    "--out", out])
            F.main(["scan", "--fixture", ANSWERS, "--channel", CHANNEL, "--from", "3440000", "--to", "3457999", "--step", "18000",
                    "--out", out])  # resumable: the range is already there
            rows = [json.loads(x) for x in open(out) if x.strip()]
        self.assertEqual(len(rows), 1)
        self.assertEqual([p["lez_block_id"] for p in rows[0]["posts"]], [83003])
        self.assertEqual(rows[0]["config_ops_any"], [])
        self.assertEqual(rows[0]["anomalies"], [])

    def test_source_rules(self):
        with self.assertRaises(SystemExit):
            F.Source(node="ftp://x", fixture=None)
        with self.assertRaises(SystemExit):
            F.Source(node="http://x", fixture="d")
        with self.assertRaises(SystemExit):
            F.Source()


class Witness(unittest.TestCase):
    def test_real_run_hypothetical_t2(self):
        with tempfile.TemporaryDirectory() as tmp:
            posts, _ = collect(tmp)
            out = os.path.join(tmp, "w.json")
            F.main(["witness", "--posts", posts, "--kind", "checkpoint", "--anchor", "83047", "--sign", "83047,83052",
                    "--hypothetical-threshold", "2", "--out", out])
            with open(out) as f:
                w = json.load(f)
        self.assertEqual(len(w["posts"]), 6)
        self.assertEqual([p["sig"] is not None for p in w["posts"]], [True, False, False, False, False, True])
        self.assertEqual(w["committee"]["threshold"], 2)
        self.assertIn("HYPOTHETICAL", w["note"])
        # the run links and both signatures verify (reference implementation)
        prev = None
        for p in w["posts"]:
            th, ins = R.parse_post(bytes.fromhex(p["tx"]))
            if prev is not None:
                self.assertEqual(ins["parent"], prev)
            if p["sig"]:
                self.assertTrue(R.ed25519_verify(ins["signer"], th, bytes.fromhex(p["sig"])))
            prev = ins["msg_id"]

    def test_real_threshold_is_the_channels(self):
        with tempfile.TemporaryDirectory() as tmp:
            posts, _ = collect(tmp)
            out = os.path.join(tmp, "w.json")
            F.main(["witness", "--posts", posts, "--kind", "update", "--anchor", "83049", "--sign", "83049,83050", "--out", out])
            with open(out) as f:
                w = json.load(f)
        self.assertEqual(w["committee"]["threshold"], 3)
        self.assertNotIn("note", w)

    def test_chain_gap_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            posts, _ = collect(tmp)
            with self.assertRaises(SystemExit) as e:
                F.main(["witness", "--posts", posts, "--kind", "checkpoint", "--anchor", "83003", "--sign", "83047",
                        "--out", os.path.join(tmp, "w.json")])
            self.assertIn("chain breaks", str(e.exception))


class RealRun(unittest.TestCase):
    def test_real_run3_prefix_witness(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "w.json")
            F.main(["witness", "--posts", os.path.join(DATA, "testnet-0101-run3.json"), "--kind", "checkpoint", "--anchor", "82910",
                    "--from", "82909", "--sign", "82910,82915,82916", "--out", out])
            with open(out) as f:
                w = json.load(f)
        self.assertEqual(len(w["posts"]), 8)
        self.assertEqual(w["committee"]["threshold"], 3)
        self.assertEqual(w["start"]["tip"]["block_id"], 82908)
        self.assertNotIn("note", w)


# The 0404 block answer is held back by the public export (scripts/export-public.sh: its guard refuses the file, a
# chance match inside a proof). These tests skip, saying so, in a copy without it, and run in full where it is.
BLOCKS_0404 = os.path.join(DATA, "node-answers-0404", "blocks-slot_from=6225943&slot_to=6230942.json")


@unittest.skipIf(not os.path.exists(BLOCKS_0404), "not in this copy (the public export holds back "
                 "lez-bridge/l1sig/testdata/node-answers-0404/blocks-slot_from=6225943&slot_to=6230942.json)")
class Collect0404(unittest.TestCase):
    CHANNEL_0404 = "04" * 32
    ANSWERS_0404 = os.path.join(DATA, "node-answers-0404")
    SLOT_FROM = 6225943
    SLOT_TO = 6230942

    def _era(self):
        with open(os.path.join(self.ANSWERS_0404, "chain-fork.json")) as f:
            return json.load(f)["fork_digest"]

    def test_collect_0404_reproduces_matching_posts_offline(self):
        era = self._era()
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "posts-0404.json")
            F.main([
                "collect",
                "--fixture", self.ANSWERS_0404,
                "--channel", self.CHANNEL_0404,
                "--slots", f"{self.SLOT_FROM}:{self.SLOT_TO}",
                "--era", era,
                "--out", out,
            ])
            with open(out) as f:
                doc = json.load(f)
        with open(os.path.join(DATA, "testnet-0404-posts.json")) as f:
            want_doc = json.load(f)
        want_posts = [p for p in want_doc["posts"] if self.SLOT_FROM <= p["l1_slot"] <= self.SLOT_TO]
        self.assertGreater(len(want_posts), 0)
        self.assertEqual(len(doc["posts"]), len(want_posts))
        self.assertEqual([p["lez_block_id"] for p in doc["posts"]], [p["lez_block_id"] for p in want_posts])
        for got, exp in zip(doc["posts"], want_posts):
            for k in (
                "lez_block_id", "lez_prev_hash", "lez_block_hash", "lez_hash_ok", "lez_block_len",
                "l1_block_id", "l1_slot", "tx", "tx_hash", "signature", "signer", "parent", "msg_id",
                "signer_index",
            ):
                self.assertEqual(got[k], exp[k], f"LEZ {exp['lez_block_id']} field {k}")
        self.assertEqual(doc["era"], era)
        self.assertEqual(doc["committee"]["keys"], want_doc["committee"]["keys"])
        self.assertEqual(doc["committee"]["configuration_threshold"], 4)
        self.assertEqual(doc["committee"]["config_tip"], want_doc["committee"]["config_tip"])
        self.assertEqual(doc["gets"], [
            f"/cryptarchia/blocks?slot_from={self.SLOT_FROM}&slot_to={self.SLOT_TO}",
            f"/channel/{self.CHANNEL_0404}",
        ])

    def test_collect_0404_wrong_era_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "posts-0404-bad.json")
            with self.assertRaises(SystemExit) as e:
                F.main([
                    "collect",
                    "--fixture", self.ANSWERS_0404,
                    "--channel", self.CHANNEL_0404,
                    "--slots", f"{self.SLOT_FROM}:{self.SLOT_TO}",
                    "--out", out,
                ])
            self.assertIn("transaction hash differs", str(e.exception))


class Synthetic(unittest.TestCase):
    def test_synth_size_and_aux(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "s.json")
            F.main(["synth-size", "--bytes", "2000", "--posts", "3", "--threshold", "3", "--era", "11" * 32, "--out", out])
            with open(out) as f:
                w = json.load(f)
            prev = None
            for p in w["posts"]:
                th, ins = R.parse_post(bytes.fromhex(p["tx"]), bytes([0x11] * 32))
                self.assertEqual(len(ins["payload"]), 2000)
                self.assertTrue(R.lez_block(ins["payload"])[3])
                self.assertTrue(R.ed25519_verify(ins["signer"], th, bytes.fromhex(p["sig"])))
                if prev is not None:
                    self.assertEqual(ins["parent"], prev)
                prev = ins["msg_id"]
            for what in ("equivocation", "rotation", "post"):
                F.main(["synth-aux", "--what", what, "--era", "11" * 32, "--out", out])

    def test_synth_wraps_cached_blocks(self):
        with tempfile.TemporaryDirectory() as tmp:
            prev = b"\x5a" * 32
            for i in range(3):
                b, prev = F._block(40 + i, prev, b"body")
                with open(os.path.join(tmp, f"block-{40 + i}.bin"), "wb") as f:
                    f.write(b)
            out = os.path.join(tmp, "w.json")
            F.main(["synth", "--blocks-dir", tmp, "--from", "40", "--to", "42", "--seeds", "1,2,2", "--sign-at", "0,2",
                    "--threshold", "2", "--out", out])
            with open(out) as f:
                w = json.load(f)
            self.assertEqual(len(w["committee"]["keys"]), 2)
            self.assertEqual(w["anchor"]["block_id"], 40)
            # with a prefix: the run starts at block 40 (after the checkpoint 39), the update ends at 41
            F.main(["synth", "--blocks-dir", tmp, "--from", "40", "--to", "42", "--anchor", "41", "--seeds", "1,2,3",
                    "--sign-at", "1,2", "--threshold", "2", "--out", out])
            with open(out) as f:
                w = json.load(f)
            self.assertEqual(w["anchor"]["block_id"], 41)
            self.assertEqual(w["start"]["tip"]["block_id"], 39)
            self.assertEqual([p["sig"] is not None for p in w["posts"]], [False, True, True])

    def test_synth_committee_and_chained_runs(self):
        """A rehearsal's committee file, and two runs that chain: the second starts at the post the first
        moved the gate's checkpoint to, with the same MsgIds for the blocks both cover."""
        with tempfile.TemporaryDirectory() as tmp:
            prev = b"\x5a" * 32
            for i in range(6):
                b, prev = F._block(40 + i, prev, b"body")
                with open(os.path.join(tmp, f"block-{40 + i}.bin"), "wb") as f:
                    f.write(b)
            ch = os.path.join(tmp, "channel.json")
            F.main(["synth-committee", "--seeds", "11,12,13,14", "--threshold", "3", "--out", ch])
            with open(ch) as f:
                c = json.load(f)
            self.assertEqual(c["accredited_keys"], [R.ed25519_public(bytes([s]) * 32).hex() for s in (11, 12, 13, 14)])
            self.assertEqual((c["configuration_threshold"], c["config_tip_hash"]), (3, "cf" * 32))
            self.assertIn("TEST ONLY", c["note"])
            with self.assertRaises(SystemExit):  # 2 of 4 is not a majority
                F.main(["synth-committee", "--seeds", "11,12,13,14", "--threshold", "2", "--out", ch])
            seeds = lambda a, b: ",".join(str(11 + (i % 4)) for i in range(a, b + 1))  # noqa: E731
            w1, p1 = os.path.join(tmp, "w1.json"), os.path.join(tmp, "p1.json")
            F.main(["synth", "--blocks-dir", tmp, "--from", "40", "--to", "44", "--anchor", "42", "--seeds", seeds(40, 44),
                    "--committee-seeds", "11,12,13,14", "--sign-at", "2,3,4", "--threshold", "3", "--era", "11" * 32,
                    "--parent", "0x" + "77" * 32, "--posts-out", p1, "--out", w1])
            with open(w1) as f:
                w = json.load(f)
            self.assertEqual(w["committee"]["keys"], c["accredited_keys"])  # the committee file's order
            self.assertEqual(w["start"]["parent"], "77" * 32)
            with open(p1) as f:
                posts1 = {p["lez_block_id"]: p for p in json.load(f)["posts"]}
            self.assertEqual(posts1[41]["parent"], posts1[40]["msg_id"])
            # the second run starts after the first one's anchor (42), at its post's MsgId
            w2, p2 = os.path.join(tmp, "w2.json"), os.path.join(tmp, "p2.json")
            F.main(["synth", "--blocks-dir", tmp, "--from", "43", "--to", "45", "--seeds", seeds(43, 45),
                    "--committee-seeds", "11,12,13,14", "--sign-at", "0,1,2", "--threshold", "3", "--era", "11" * 32,
                    "--parent", posts1[42]["msg_id"], "--posts-out", p2, "--out", w2])
            with open(w2) as f:
                w = json.load(f)
            self.assertEqual(w["start"]["parent"], posts1[42]["msg_id"])
            self.assertEqual(w["start"]["tip"]["block_id"], 42)
            with open(p2) as f:
                posts2 = {p["lez_block_id"]: p for p in json.load(f)["posts"]}
            self.assertEqual(posts2[43]["msg_id"], posts1[43]["msg_id"])
            self.assertEqual(posts2[44]["msg_id"], posts1[44]["msg_id"])


def write_vectors():
    """The witness files tests/witness_json.rs reads: Python writes, Rust checks."""
    with tempfile.TemporaryDirectory() as tmp:
        posts, _ = collect(tmp)
        F.main(["witness", "--posts", posts, "--kind", "checkpoint", "--anchor", "83047", "--sign", "83047,83052",
                "--hypothetical-threshold", "2", "--out", os.path.join(DATA, "witness-real-hyp-t2.json")])
        F.main(["witness", "--posts", posts, "--kind", "update", "--anchor", "83047", "--sign", "83047,83052",
                "--out", os.path.join(DATA, "witness-real-t3.json")])
    F.main(["synth-aux", "--what", "equivocation", "--era", "11" * 32, "--out", os.path.join(DATA, "witness-synth-equivocation.json")])
    F.main(["synth-aux", "--what", "rotation", "--era", "11" * 32, "--out", os.path.join(DATA, "witness-synth-rotation.json")])
    F.main(["synth-size", "--bytes", "1000", "--posts", "3", "--threshold", "3", "--era", "11" * 32,
            "--out", os.path.join(DATA, "witness-synth-size.json")])
    F.main(["synth-aux", "--what", "post", "--era", "11" * 32, "--out", os.path.join(DATA, "witness-synth-post.json")])
    run3 = os.path.join(DATA, "testnet-0101-run3.json")
    F.main(["witness", "--posts", run3, "--kind", "checkpoint", "--anchor", "82910", "--from", "82909", "--sign", "82910,82915,82916",
            "--out", os.path.join(DATA, "witness-real-run3-t3.json")])


if __name__ == "__main__":
    if "--write-vectors" in sys.argv:
        write_vectors()
    else:
        unittest.main()
