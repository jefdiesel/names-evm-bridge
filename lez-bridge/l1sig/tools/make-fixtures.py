# SPDX-License-Identifier: MIT OR Apache-2.0
"""Writes lez-bridge/l1sig/testdata/testnet-0101-posts.json from the raw node answers recorded for the
sequencer-signatures study (2026-11-18): the seven posts of the public LEZ testnet's channel 0101...
(LEZ blocks 83003 and 83047-83052) as the public Logos testnet's node 0.3.4 served them. Public chain
data. Every value is recomputed here with l1sig_ref and checked against what the node reported
(transaction hash) and against the Ed25519 signature before it is written; the Rust tests then
recompute everything again from the canonical bytes.

Usage: python3 -I make-fixtures.py <obs-data dir> <out.json>
  <obs-data dir> holds insc-0101.json ({"block_header", "tx"} of LEZ 83003's post) and recent-40.jsonl
  (the 40 newest L1 blocks of 2026-11-18, one JSON block per line), as the study's commands saved them.
"""
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import l1sig_ref as R  # noqa: E402

CHANNEL = "01" * 32
# The channel's accredited keys in L1 order and its thresholds, as GET /channel/0101... returned them on
# 2026-11-18 (study section 4.1); the full key bytes are the four entries of the LEZ sequencer_stake config
# account (study section 4.2), which name the same four keys.
COMMITTEE = {
    "keys": [
        "a12da31c0df1e8cbd2416822b80864411d102355e049edc56609b076312259aa",
        "06abcb81d02a679c9756236e1c18d908c5d2e8df318ae71c3c56ad038c938e39",
        "0d27b7090beb0713bffbfa6961dcc17e071a410942e9d600a96c52e74aa592a8",
        "30cfd05a0fd5a056166f8d337b5e4018e40a6cf517140a8056db21f128959522",
    ],
    "configuration_threshold": 3,
    "transfer_threshold": 1,
    "posting_timeframe": 900,
    "posting_timeout": 150,
    "config_tip": None,
    "config_tip_note": "not recorded by the study; the endorsement check does not use it",
}


def post_row(header, tx, finalized):
    mt = tx["mantle_tx"]
    k = next(i for i, op in enumerate(mt["ops"]) if op["opcode"] == R.OP_INSCRIBE)
    if k != 0:
        raise SystemExit("inscription is not the first op")
    enc = R.encode_tx(mt)
    th, ins = R.parse_post(enc)
    if th.hex() != mt["hash"]:
        raise SystemExit(f"tx hash mismatch at L1 block {header['id']}")
    sig = bytes.fromhex(tx["ops_proofs"][0]["Ed25519Sig"])
    if not R.ed25519_verify(ins["signer"], th, sig):
        raise SystemExit("signature does not verify")
    bid, prev, h, ok = R.lez_block(ins["payload"])
    if not ok:
        raise SystemExit(f"LEZ block {bid}: hash does not recompute")
    return {
        "lez_block_id": bid,
        "lez_prev_hash": prev.hex(),
        "lez_block_hash": h.hex(),
        "lez_block_len": len(ins["payload"]),
        "l1_block_id": header["id"],
        "l1_slot": header["slot"],
        "l1_final_when_read": finalized,
        "tx": enc.hex(),
        "tx_hash": th.hex(),
        "signature": sig.hex(),
        "signer": ins["signer"].hex(),
        "signer_index": COMMITTEE["keys"].index(ins["signer"].hex()),
        "parent": ins["parent"].hex(),
        "msg_id": ins["msg_id"].hex(),
        "op_proofs": [next(iter(p)) for p in tx["ops_proofs"]],
    }


def main():
    src, out = sys.argv[1], sys.argv[2]
    rows = []
    one = json.load(open(os.path.join(src, "insc-0101.json")))
    rows.append(post_row(one["block_header"], one["tx"], True))
    for line in open(os.path.join(src, "recent-40.jsonl")):
        line = line.strip()
        if not line:
            continue
        b = json.loads(line)
        for t in b["transactions"]:
            ops = t["mantle_tx"]["ops"]
            if any(op["opcode"] == R.OP_INSCRIBE and op["payload"]["channel_id"] == CHANNEL for op in ops):
                rows.append(post_row(b["header"], t, False))
    rows.sort(key=lambda r: r["lez_block_id"])
    doc = {
        "what": "Seven channel-inscription posts of the public LEZ testnet (channel 0101..., LEZ v0.3.x) on the "
                "public Logos testnet (node 0.3.4, signed format without a fork digest), read 2026-11-18 "
                "read-only from a node's /cryptarchia/blocks. Public chain data.",
        "generator": "lez-bridge/l1sig/tools/make-fixtures.py",
        "format": "v0.3.4: tx = u8(op count) || (opcode || payload)...; tx_hash = Blake2b-256('MANTLE_TXHASH_V1' || tx)",
        "channel": CHANNEL,
        "committee": COMMITTEE,
        "posts": rows,
    }
    with open(out, "w") as f:
        json.dump(doc, f, indent=1)
        f.write("\n")
    print(f"{len(rows)} posts: LEZ " + ", ".join(str(r["lez_block_id"]) for r in rows))


if __name__ == "__main__":
    main()
