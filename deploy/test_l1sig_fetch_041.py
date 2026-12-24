# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline tests of deploy/l1sig-fetch-041.py: `python3 -I deploy/test_l1sig_fetch_041.py`.

testdata/l1sig-fetch-041/ is real: the public Logos testnet's channel 0404..04 as a Logos Blockchain node served
it on 2026-12-21 (read-only), trimmed to the 10 L1 blocks that carry LEZ blocks 24986-24996. LEZ 24991's post is
one transaction [0x11 ChannelInscribe, 0x14 ChannelTransfer, 0x00 Transfer]; the others are [0x11, 0x00]."""
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
FIX = os.path.join(HERE, "testdata", "l1sig-fetch-041")
BLOCKS = os.path.join(FIX, "blocks-slot_from=6273068&slot_to=6278067.json")
TOOLS = os.path.join(HERE, "..", "lez-bridge", "l1sig", "tools")
WRAP = os.path.join(HERE, "l1sig-fetch-041.py")
CH = "04" * 32
ERA = "c0ec1cf209079fa3a82ef0c86c0525c75594e14e7910328b8f9f78fb32996bbf"
ARGS = ["collect", "--fixture", FIX, "--channel", CH, "--era", ERA, "--slots", "6273068:6278067"]


def collect(tool, out):
    return subprocess.run([sys.executable, "-I", "-B", tool, *ARGS, "--out", out], capture_output=True, text=True)


class Wrapper(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.out = os.path.join(cls.tmp.name, "posts.json")
        cls.r = collect(WRAP, cls.out)
        with open(BLOCKS) as f:
            cls.node = {t["mantle_tx"]["hash"]: t for b in json.load(f) for t in b["transactions"]}

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def test_plain_l1sig_fetch_stops_on_the_channel_transfer(self):
        # when this fails, l1sig_ref.py has learnt 0x14: retire the wrapper (it refuses to run then anyway)
        r = collect(os.path.join(TOOLS, "l1sig-fetch.py"), os.path.join(self.tmp.name, "plain.json"))
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("opcode 20 has no encoder here", r.stderr)

    def test_the_wrapper_collects_every_post(self):
        self.assertEqual(self.r.returncode, 0, self.r.stderr)
        with open(self.out) as f:
            posts = json.load(f)["posts"]
        self.assertEqual([p["lez_block_id"] for p in posts], list(range(24986, 24997)))
        self.assertTrue(all(p["lez_hash_ok"] for p in posts))

    def test_the_channel_transfer_post_hashes_as_the_node_says(self):
        with open(self.out) as f:
            p = next(p for p in json.load(f)["posts"] if p["lez_block_id"] == 24991)
        tx = bytes.fromhex(p["tx"])
        self.assertEqual(tx[:32].hex(), ERA)
        self.assertEqual(tx[32:34], bytes([3, 0x11]))  # three ops, the inscription first
        node = self.node[p["tx_hash"]]  # the node's own hash of this transaction
        self.assertEqual([op["opcode"] for op in node["mantle_tx"]["ops"]], [0x11, 0x14, 0x00])
        self.assertEqual(p["msg_id"], "7bf699a296b124c2c580bb691ac9c52b2d732ce9a051fdf08f3b67e6da210909")

    def test_channel_withdraw_layout(self):
        sys.dont_write_bytecode = True
        import importlib.util
        spec = importlib.util.spec_from_file_location("l1sig_fetch_041", WRAP)
        m = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(m)
        ids = ["11" * 32, "22" * 32]
        self.assertEqual(m.enc_channel_withdraw({"channel_id": CH, "inputs": ids}),
                         bytes.fromhex(CH) + bytes([2]) + bytes.fromhex(ids[0] + ids[1]))

    def test_nothing_is_written_under_lez_bridge(self):
        self.assertFalse(os.path.exists(os.path.join(TOOLS, "__pycache__")))


if __name__ == "__main__":
    unittest.main()
