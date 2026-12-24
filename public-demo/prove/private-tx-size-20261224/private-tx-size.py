#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Measure the proofs of private transactions in LEZ 0.4.1 blocks; reads only, stdlib only.

    private-tx-size.py RPC BLOCK [BLOCK ...]

For each block (getBlockRange [b, b], borsh `common::block::Block`, layout in
lez-bridge/outbound/core/src/wire.rs), finds every private transaction's proof: a 4-byte
little-endian length, then `borsh(risc0 InnerReceipt)` whose variant byte is 1 (Succinct), whose
seal (u32 word count, then the words) fits inside it, and whose hash function string is
"poseidon2". Prints one line per proof (block, proof bytes, seal bytes) and, per block, its size,
transaction count and bedrock status (0 pending, 1 safe, 2 finalized).
"""
import base64, json, struct, sys, time, urllib.request


def get(rpc, b):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "getBlockRange", "params": [b, b]}).encode()
    for t in range(5):
        try:
            req = urllib.request.Request(rpc, body, {"Content-Type": "application/json", "User-Agent": "rfp021-size"})
            return base64.b64decode(json.load(urllib.request.urlopen(req, timeout=60))["result"][0])
        except Exception as e:  # noqa: BLE001 (retry any transport error)
            last = e
            time.sleep(2 + 3 * t)
    raise SystemExit(f"block {b}: {last}")


def proofs(raw):
    out, o = [], 84
    while o < len(raw) - 4:
        x = struct.unpack_from("<I", raw, o)[0]
        if 100_000 < x < 400_000 and o + 4 + x <= len(raw) and raw[o + 4] == 1:
            p = raw[o + 4:o + 4 + x]
            words = struct.unpack_from("<I", p, 1)[0]
            seal_end = 5 + 4 * words
            if seal_end < x and p.find(b"\x09\x00\x00\x00poseidon2", seal_end) > 0:
                out.append((x, 4 * words))
                o += 4 + x
                continue
        o += 1
    return out


def main():
    rpc, blocks = sys.argv[1], [int(b) for b in sys.argv[2:]]
    for b in blocks:
        raw = get(rpc, b)
        n = struct.unpack_from("<I", raw, 80)[0]
        found = proofs(raw)
        print(f"block {b} bytes {len(raw)} txs {n} status {raw[-1]} private_proofs {len(found)}", flush=True)
        for x, seal in found:
            print(f"  proof {b} bytes {x} seal_bytes {seal}", flush=True)
        time.sleep(0.2)


if __name__ == "__main__":
    main()
