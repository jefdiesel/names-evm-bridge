# SPDX-License-Identifier: MIT OR Apache-2.0
"""For a sample of blocks whose first transaction is private, print the whole transaction's size and the
part before its proof; reads only.  txsize.py RPC BLOCK [BLOCK ...] (run from this folder)"""
import sys, struct, importlib.util
spec = importlib.util.spec_from_file_location("p", "private-tx-size.py"); p = importlib.util.module_from_spec(spec); spec.loader.exec_module(p)
rpc = sys.argv[1]
for b in [int(x) for x in sys.argv[2:]]:
    raw = p.get(rpc, b)
    if raw[84] != 1:
        continue
    o = 85
    while o < len(raw) - 4:
        x = struct.unpack_from("<I", raw, o)[0]
        if x == 223047 and raw[o + 4] == 1:
            print(f"block {b} private tx bytes {o + 4 + x - 84} message+witness bytes {o - 85}")
            break
        o += 1
