# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline checks of the stdlib reference against the same fixtures the Rust tests read.
Run from the repository root: PYTHONDONTWRITEBYTECODE=1 python3 -I lez-bridge/l1sig/tools/test_l1sig_ref.py"""
import json
import os
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import l1sig_ref as R  # noqa: E402

DATA = os.path.join(HERE, "..", "testdata")


def load(name):
    with open(os.path.join(DATA, name)) as f:
        return json.load(f)


class RealPosts(unittest.TestCase):
    def setUp(self):
        self.d = load("testnet-0101-posts.json")

    def test_each_post(self):
        keys = [bytes.fromhex(k) for k in self.d["committee"]["keys"]]
        for p in self.d["posts"]:
            tx = bytes.fromhex(p["tx"])
            th, ins = R.parse_post(tx)
            self.assertEqual(th.hex(), p["tx_hash"])
            self.assertEqual(ins["msg_id"].hex(), p["msg_id"])
            self.assertEqual(keys.index(ins["signer"]), p["signer_index"])
            self.assertTrue(R.ed25519_verify(ins["signer"], th, bytes.fromhex(p["signature"])))
            bad = bytearray(th)
            bad[0] ^= 1
            self.assertFalse(R.ed25519_verify(ins["signer"], bytes(bad), bytes.fromhex(p["signature"])))
            bid, prev, h, ok = R.lez_block(ins["payload"])
            self.assertTrue(ok)
            self.assertEqual((bid, h.hex()), (p["lez_block_id"], p["lez_block_hash"]))

    def test_chain(self):
        run = self.d["posts"][1:]
        for a, b in zip(run, run[1:]):
            self.assertEqual(b["parent"], a["msg_id"])
            self.assertEqual(b["lez_prev_hash"], a["lez_block_hash"])
        self.assertEqual(len({p["signer"] for p in run}), 2, "two distinct keys in the real run")


class NodeVectors(unittest.TestCase):
    def setUp(self):
        self.v = load("node-op-vectors.json")

    def test_inscription(self):
        op = bytes.fromhex(self.v["rc3"]["INSCRIPTION_HEX"])
        tx = bytes([0x11] * 32) + b"\x01" + op
        _, ins = R.parse_post(tx, bytes([0x11] * 32))
        self.assertEqual(ins["payload"], b"fixture")
        self.assertEqual(ins["signer"], R.ed25519_public(bytes([0x22] * 32)))
        self.assertEqual(ins["msg_id"], R.b2b(bytes.fromhex(self.v["rc3"]["INSCRIPTION_PAYLOAD_HEX"])))

    def test_config(self):
        op = bytes.fromhex(self.v["rc3"]["CHANNEL_CONFIG_HEX"])
        _, c = R.parse_config(b"\x01" + op)
        self.assertEqual(c["keys"], [R.ed25519_public(bytes([s] * 32)) for s in (0x11, 0x12)])
        self.assertEqual((c["posting_timeframe"], c["posting_timeout"], c["configuration_threshold"],
                          c["transfer_threshold"]), (0x13, 0x14, 2, 0x16))
        # our encoder reproduces the node's bytes from the values
        enc = R.enc_config({"channel": "10" * 32, "parent": "00" * 32, "keys": [k.hex() for k in c["keys"]],
                            "posting_timeframe": 0x13, "posting_timeout": 0x14, "configuration_threshold": 2,
                            "transfer_threshold": 0x16})
        self.assertEqual(enc, op[1:])

    def test_sign_roundtrip(self):
        seed = bytes([7] * 32)
        msg = R.b2b(b"x")
        sig = R.ed25519_sign(seed, msg)
        self.assertTrue(R.ed25519_verify(R.ed25519_public(seed), msg, sig))
        self.assertFalse(R.ed25519_verify(R.ed25519_public(bytes([8] * 32)), msg, sig))


class Golden(unittest.TestCase):
    """The same values as lez-bridge/l1sig/tests/synthetic.rs golden_hashes and vault/test/L1SigGate.t.sol."""

    def test_hashes(self):
        keys = [bytes([b]) * 32 for b in (0x0A, 0x0B, 0x0C, 0x0D)]
        self.assertEqual(R.committee_hash(b"\x01" * 32, b"\x02" * 32, 3, keys).hex(),
                         "28013da64571dcbc76d334f46e127d1a5cce2db1fff5ee3c18eff1d397d84bd7")
        self.assertEqual(R.run_hash([(0, True, b"\xa0" * 32), (2, False, b"\xa2" * 32), (0xFFFF, True, b"\xa3" * 32)]).hex(),
                         "289f91c5776d1cef902ddf55508437c49ff4d717179e5c4c714166b3d76d0592")


if __name__ == "__main__":
    unittest.main()
