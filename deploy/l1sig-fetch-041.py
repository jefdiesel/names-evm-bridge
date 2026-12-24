# SPDX-License-Identifier: MIT OR Apache-2.0
"""l1sig-fetch-041: lez-bridge/l1sig/tools/l1sig-fetch.py, unchanged, plus encoders for the channel ops that the
public Logos testnet's LEZ sequencer (LEZ v0.4.1) sometimes puts AFTER its inscription. Stdlib only; run with
`python3 -I`, with the same arguments as l1sig-fetch.py:

  python3 -I deploy/l1sig-fetch-041.py collect --node URL --rate 1 --channel HEX --era HEX --slots A:B --out F

Why: some posts on channel 0404..04 are one transaction of three ops, [0x11 ChannelInscribe, 0x14
ChannelTransfer, 0x00 Transfer] (LEZ blocks 23819, 24746 and 24991: about one every 8 hours, 2026-12-20/21).
The guests read only the first op and hash the rest as they are (`l1sig_core::first_op`), so they accept these
posts. But l1sig-fetch.py rebuilds each transaction's bytes from the node's JSON, and its l1sig_ref has no
encoder for 0x14: `collect` stops with "opcode 20 has no encoder here", and with it the CHECKPOINT_MSG lookup
and every witness whose run crosses such a post.

The encoders (logos-blockchain 445493b, `core/src/mantle/ops/channel/`; both "plain field-order concat"):
  0x14 ChannelTransfer = channel_id[32] || Inputs || Outputs (Inputs and Outputs as in Transfer, 0x00).
       Checked on the three real posts above: the node's transaction hash and the inscription's signature.
  0x13 ChannelWithdraw = channel_id[32] || Inputs. From the source only: no post with one has been seen.
No wrong encoder can pass unnoticed: l1sig-fetch.py compares every transaction hash it builds with the node's
and refuses the transaction when they differ.

`collect --recent N` takes one page of the node's header list, and the node answers at most 512 ids a page (seen
2026-12-21): N above 512 silently gets the newest 512. To read every block above the LIB, page the list yourself
and pass the ids with --block-ids, as deploy/l1sig-watch.py --node does (`headers_to_lib`).

Why a wrapper and not a change in lez-bridge/: the reproducible guest build hashes every file under
lez-bridge/, so an edit there needs the Colab recordings made again. Move these two encoders into l1sig_ref.py
at the next re-record, and retire this file.
"""
import importlib.util
import os
import sys

sys.dont_write_bytecode = True  # nothing written under lez-bridge/ (the reproducible build's context)
HERE = os.path.dirname(os.path.abspath(__file__))
TOOLS = os.path.join(HERE, "..", "lez-bridge", "l1sig", "tools")
sys.path.insert(0, TOOLS)
import l1sig_ref as R  # noqa: E402

OP_CHANNEL_WITHDRAW, OP_CHANNEL_TRANSFER = 0x13, 0x14


def _inputs(p):
    return bytes([len(p["inputs"])]) + b"".join(bytes.fromhex(i) for i in p["inputs"])


def enc_channel_withdraw(p):
    return bytes.fromhex(p["channel_id"]) + _inputs(p)


def enc_channel_transfer(p):
    return bytes.fromhex(p["channel_id"]) + R.enc_transfer(p)


for code, enc in ((OP_CHANNEL_WITHDRAW, enc_channel_withdraw), (OP_CHANNEL_TRANSFER, enc_channel_transfer)):
    if code in R.ENCODERS:
        raise SystemExit(f"l1sig-fetch-041: l1sig_ref already encodes opcode {code:#04x}: retire this wrapper")
    R.ENCODERS[code] = enc


def load_fetch():
    spec = importlib.util.spec_from_file_location("l1sig_fetch", os.path.join(TOOLS, "l1sig-fetch.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


if __name__ == "__main__":
    load_fetch().main()
