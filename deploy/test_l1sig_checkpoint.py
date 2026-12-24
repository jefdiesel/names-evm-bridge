# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline tests of deploy/l1sig-checkpoint.py: `python3 -I deploy/test_l1sig_checkpoint.py`.

testdata/l1sig-checkpoint/ is real: the public Logos testnet's channel 0404..04 as a Logos Blockchain node served
it on 2026-12-20 (read-only), trimmed to the 11 L1 blocks that carry LEZ blocks 24294-24300 and 24360-24363.
expected.json holds those posts' MsgIds from the full collect of that day.

testdata/l1sig-fetch-041/ is real too (2026-12-21): the 10 L1 blocks that carry LEZ 24986-24996, where 24991's
transaction is [0x11 inscribe, 0x14 ChannelTransfer, 0x00 Transfer] (see l1sig-fetch-041.py)."""
import importlib.util
import io
import json
import os
import shutil
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))
FIX = os.path.join(HERE, "testdata", "l1sig-checkpoint")
FIX041 = os.path.join(HERE, "testdata", "l1sig-fetch-041")
CH = "04" * 32
ERA = "c0ec1cf209079fa3a82ef0c86c0525c75594e14e7910328b8f9f78fb32996bbf"
spec = importlib.util.spec_from_file_location("l1sig_checkpoint", os.path.join(HERE, "l1sig-checkpoint.py"))
M = importlib.util.module_from_spec(spec)
spec.loader.exec_module(M)
with open(os.path.join(FIX, "expected.json")) as _f:
    EXP = json.load(_f)


class Lookup(unittest.TestCase):
    def setUp(self):
        self.work = tempfile.mkdtemp()

    def tearDown(self):
        shutil.rmtree(self.work)

    def run_main(self, tip_id, tip_hash, *extra, fixture=FIX):
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = M.main(["--fixture", fixture, "--channel", CH, "--era", ERA, "--tip-id", str(tip_id),
                         "--tip-hash", tip_hash, "--work", self.work, *extra])
        return rc, out.getvalue(), err.getvalue()

    def test_a_window_with_a_channel_transfer_post(self):
        # LEZ 24991's post carries a ChannelTransfer after its inscription; plain l1sig-fetch.py stops on it
        tip_hash = "e2810c54acca30cdae8853f8dbc83b3007401c8410d4d68376aa767dad66ad42"
        rc, out, err = self.run_main(24991, tip_hash, "--window", "5000", fixture=FIX041)
        self.assertEqual(rc, 0, err)
        self.assertIn("CHECKPOINT_MSG=0x7bf699a296b124c2c580bb691ac9c52b2d732ce9a051fdf08f3b67e6da210909", out)

    def test_finds_the_post_carrying_the_tip(self):
        e = EXP["24300"]
        rc, out, err = self.run_main(24300, "0x" + e["hash"].upper())
        self.assertEqual(rc, 0, err)
        self.assertIn(f"CHECKPOINT_MSG=0x{e['msg_id']}\n", out)

    def test_the_checkpoint_is_the_posts_own_msg_id(self):
        # the next post's parent is this post's MsgId: the gate's run starts right after the checkpoint
        rc, out, _ = self.run_main(24299, EXP["24299"]["hash"])
        self.assertEqual(rc, 0)
        with open(os.path.join(self.work, os.listdir(self.work)[0])) as f:
            posts = json.load(f)["posts"]
        nxt = [p for p in posts if p["lez_block_id"] == 24300][0]
        self.assertIn(f"CHECKPOINT_MSG=0x{nxt['parent']}\n", out)

    def test_refuses_another_hash(self):
        rc, _, err = self.run_main(24300, EXP["24299"]["hash"])
        self.assertEqual(rc, 1)
        self.assertIn("not the genesis tip's", err)

    def test_refuses_a_block_newer_than_the_lib(self):
        rc, _, err = self.run_main(24400, "00" * 32)
        self.assertEqual(rc, 1)
        self.assertIn("no final post yet", err)
        self.assertIn("block 24363", err)

    def test_refuses_when_the_windows_run_out(self):
        rc, _, err = self.run_main(24250, "00" * 32, "--windows", "1")
        self.assertEqual(rc, 1)
        self.assertIn("in 1 windows", err)

    def run_newest(self, *extra, fixture=FIX):
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = M.main(["--fixture", fixture, "--channel", CH, "--era", ERA, "--newest-final", "--work", self.work, *extra])
        return rc, out.getvalue(), err.getvalue()

    def test_newest_final_is_the_newest_post_below_the_lib(self):
        rc, out, err = self.run_newest()
        self.assertEqual(rc, 0, err)
        self.assertIn("G2_START=24363\n", out)
        self.assertIn(f"G2_START_HASH=0x{EXP['24363']['hash']}", out)
        self.assertIn(f"CHECKPOINT_MSG=0x{EXP['24363']['msg_id']}", out)
        # and the tip lookup finds the same post for that block at once
        rc, out2, err = self.run_main(24363, EXP["24363"]["hash"])
        self.assertEqual(rc, 0, err)
        self.assertIn(f"CHECKPOINT_MSG=0x{EXP['24363']['msg_id']}", out2)

    def test_newest_final_through_a_channel_transfer_window(self):
        rc, out, err = self.run_newest(fixture=FIX041)
        self.assertEqual(rc, 0, err)
        self.assertIn("G2_START=24996\n", out)

    def test_newest_final_or_a_tip_not_both(self):
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            M.main(["--fixture", FIX, "--channel", CH, "--era", ERA, "--newest-final", "--tip-id", "5", "--tip-hash", "00"])
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            M.main(["--fixture", FIX, "--channel", CH, "--era", ERA, "--tip-id", "5"])

    def test_a_missing_window_is_an_error_not_a_refusal(self):
        rc, _, err = self.run_main(24250, "00" * 32, "--windows", "2")
        self.assertEqual(rc, 2)
        self.assertIn("ERROR", err)


class Judge(unittest.TestCase):
    def post(self, i, slot=100, h="aa" * 32, ok=True, msg="m"):
        return {"lez_block_id": i, "l1_slot": slot, "lez_block_hash": h, "lez_hash_ok": ok, "msg_id": msg}

    def test_above_the_lib(self):
        v, why = M.judge([self.post(5, slot=201)], 5, "aa" * 32, 200)
        self.assertEqual(v, "refuse")
        self.assertIn("not final yet", why)

    def test_a_repost_is_refused(self):
        v, why = M.judge([self.post(5, msg="a"), self.post(5, msg="b")], 5, "aa" * 32, 200)
        self.assertEqual(v, "refuse")
        self.assertIn("2 posts", why)

    def test_a_bad_lez_hash_is_refused(self):
        v, _ = M.judge([self.post(5, ok=False)], 5, "aa" * 32, 200)
        self.assertEqual(v, "refuse")

    def test_a_gap(self):
        v, why = M.judge([self.post(4), self.post(6)], 5, "aa" * 32, 200)
        self.assertEqual(v, "refuse")
        self.assertIn("gap", why)

    def test_older_and_empty_windows_go_back(self):
        self.assertEqual(M.judge([self.post(9)], 5, "aa" * 32, 200)[0], "older")
        self.assertEqual(M.judge([], 5, "aa" * 32, 200)[0], "older")

    def test_newest_skips_reposts_unfinal_and_bad_hashes(self):
        posts = [self.post(4, msg="a"), self.post(5, ok=False), self.post(6, msg="b"), self.post(6, msg="c"),
                 self.post(7, slot=201)]
        self.assertEqual(M.newest(posts, 200)["msg_id"], "a")
        self.assertIsNone(M.newest([self.post(7, slot=201)], 200))

    def test_found(self):
        v, p = M.judge([self.post(4), self.post(5, msg="x"), self.post(6)], 5, "AA" * 32, 200)
        self.assertEqual((v, p["msg_id"]), ("msg", "x"))


if __name__ == "__main__":
    unittest.main()
