# SPDX-License-Identifier: MIT OR Apache-2.0
"""l1sig-checkpoint: the L1SigGate's first checkpoint (CHECKPOINT_MSG) for a deploy. Stdlib only; run with
`python3 -I`.

The gate starts at the channel post that carries the G2 genesis tip (LEZ block TIP_ID, hash TIP_HASH: the
`tip <id> <hash>` line deploy.sh's genesis phase writes). This finds that post's MsgId, read-only:

  1. GET /cryptarchia/info for the node's last irreversible block slot (LIB);
  2. `collect --slots` over windows of final slots, from the LIB back, until a window holds posts at or below
     TIP_ID: lez-bridge/l1sig/tools/l1sig-fetch.py (unchanged) through l1sig-fetch-041.py, which adds the
     encoders for the channel ops some LEZ v0.4.1 posts carry after their inscription.

It prints CHECKPOINT_MSG=0x<msg id> only for EXACTLY ONE post with that block id AND hash at a slot at or below
the LIB. It refuses (exit 1) a post above the LIB (not final yet: on the public testnet the LIB trails the tip
by about 8 hours), several posts for the block (a re-post after a reorg), a hash that differs, and a block with
no post in the windows read. Exit 2 when the node or a file cannot be read.

  l1sig-checkpoint.py --node URL | --fixture DIR  --channel HEX --era HEX --tip-id N --tip-hash HEX
                      [--window SLOTS] [--windows N] [--work DIR]

--newest-final (instead of --tip-id/--tip-hash) picks a G2 start block for deploy.sh's programs phase: the
newest LEZ block whose post is already final (exactly one post, at or below the LIB, its block hash recomputed).
It prints G2_START=<id>, G2_START_HASH=0x<hash> and that post's CHECKPOINT_MSG. A genesis there needs no wait:
the lookup above finds its post at once, so the vault can be deployed right after genesis. (Started at the tip,
the post becomes final only once the LIB passes it, about 8 hours later on the public testnet.) The first
update's run is not longer for it: either way it reaches a post after Initialize that must be final first.

--fixture DIR reads the same answers from files (info.json, channel.json, blocks-slot_from=A&slot_to=B.json),
as l1sig-fetch.py's fixture mode does; nothing is sent. At most one GET a second to a node.
"""
import argparse
import json
import os
import subprocess
import sys
import tempfile
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
FETCH = os.path.join(HERE, "l1sig-fetch-041.py")


def bare(h):
    h = h.strip().lower()
    return h[2:] if h.startswith("0x") else h


def lib_slot(a):
    if a.fixture:
        with open(os.path.join(a.fixture, "info.json")) as f:
            info = json.load(f)
    else:
        req = urllib.request.Request(a.node.rstrip("/") + "/cryptarchia/info", method="GET",
                                     headers={"Accept": "application/json"})
        with urllib.request.urlopen(req, timeout=30) as r:
            info = json.load(r)
    return int(info["cryptarchia_info"]["lib_slot"])


def collect(a, lo, hi, out):
    src = ["--fixture", a.fixture] if a.fixture else ["--node", a.node]
    cmd = [sys.executable, "-I", FETCH, "collect", *src, "--rate", "1", "--channel", bare(a.channel),
           "--era", bare(a.era), "--slots", f"{lo}:{hi}", "--out", out]
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        raise RuntimeError(f"l1sig-fetch collect {lo}:{hi}: " + (r.stderr or r.stdout).strip()[-400:])
    with open(out) as f:
        return json.load(f)["posts"]


def judge(posts, tip_id, tip_hash, lib):
    """One window's posts -> ("msg", post) | ("older", None) | ("refuse", reason)."""
    tip_hash = bare(tip_hash)
    posts = [p for p in posts if p.get("lez_block_id") is not None]
    if not posts:
        return "older", None
    ids = [int(p["lez_block_id"]) for p in posts]
    hits = [p for p in posts if int(p["lez_block_id"]) == tip_id]
    if hits:
        if len(hits) > 1:
            return "refuse", f"{len(hits)} posts carry LEZ block {tip_id} (a re-post after a reorg?): pick none by hand"
        p = hits[0]
        if int(p["l1_slot"]) > lib:
            return "refuse", f"the post carrying LEZ block {tip_id} (L1 slot {p['l1_slot']}) is above the LIB {lib}: not final yet"
        if bare(p.get("lez_block_hash") or "") != tip_hash or not p.get("lez_hash_ok"):
            return "refuse", f"the post carrying LEZ block {tip_id} has block hash {p.get('lez_block_hash')}, not the genesis tip's {tip_hash}"
        return "msg", p
    if max(ids) < tip_id:
        return "refuse", (f"LEZ block {tip_id} has no final post yet: the newest final post carries block {max(ids)} "
                          f"(L1 slot {max(int(p['l1_slot']) for p in posts)}, LIB {lib}); wait until the LIB passes it")
    if min(ids) > tip_id:
        return "older", None
    return "refuse", f"no post carries LEZ block {tip_id} although posts {min(ids)}..{max(ids)} were read (a gap in the channel)"


def newest(posts, lib):
    """One window's newest final post that can start a G2 genesis: exactly one post for its block, at or below
    the LIB, block hash recomputed. None if the window has none."""
    ok = [p for p in posts if p.get("lez_block_id") is not None and int(p["l1_slot"]) <= lib and p.get("lez_hash_ok")]
    count = {}
    for p in posts:
        if p.get("lez_block_id") is not None:
            count[int(p["lez_block_id"])] = count.get(int(p["lez_block_id"]), 0) + 1
    ok = [p for p in ok if count[int(p["lez_block_id"])] == 1]
    return max(ok, key=lambda p: int(p["lez_block_id"]), default=None)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    g = ap.add_mutually_exclusive_group(required=True)
    g.add_argument("--node")
    g.add_argument("--fixture")
    ap.add_argument("--channel", required=True)
    ap.add_argument("--era", required=True)
    ap.add_argument("--tip-id", type=int)
    ap.add_argument("--tip-hash")
    ap.add_argument("--newest-final", action="store_true",
                    help="print the newest LEZ block whose post is final (G2_START), not a tip's CHECKPOINT_MSG")
    ap.add_argument("--window", type=int, default=5000, help="slots per collect call (default 5000)")
    ap.add_argument("--windows", type=int, default=12, help="windows to read back from the LIB (default 12)")
    ap.add_argument("--work", help="where the collected posts are kept (default: a temporary directory)")
    a = ap.parse_args(argv)
    if a.node and not a.node.startswith(("http://", "https://")):
        ap.error("--node must be an http(s) URL")
    if a.newest_final == (a.tip_id is not None or a.tip_hash is not None):
        ap.error("give --tip-id and --tip-hash, or --newest-final")
    if not a.newest_final and (a.tip_id is None or a.tip_hash is None):
        ap.error("--tip-id and --tip-hash go together")
    tip_hash = bare(a.tip_hash) if a.tip_hash else None
    work = a.work or tempfile.mkdtemp(prefix="l1sig-checkpoint-")
    os.makedirs(work, exist_ok=True)
    try:
        lib = lib_slot(a)
        for i in range(a.windows):
            hi = lib - i * a.window
            lo = hi - a.window + 1
            posts = collect(a, lo, hi, os.path.join(work, f"posts-{lo}-{hi}.json"))
            if a.newest_final:
                x = newest(posts, lib)
                if x is None:
                    continue
                print(f"G2_START={x['lez_block_id']}")
                print(f"G2_START_HASH=0x{bare(x['lez_block_hash'])}")
                print(f"CHECKPOINT_MSG=0x{x['msg_id']}")
                print(f"  post: LEZ block {x['lez_block_id']}, L1 slot {x['l1_slot']} (LIB {lib}), "
                      f"L1 block {x['l1_block_id']}, signer index {x.get('signer_index')}")
                return 0
            verdict, x = judge(posts, a.tip_id, tip_hash, lib)
            if verdict == "msg":
                print(f"CHECKPOINT_MSG=0x{x['msg_id']}")
                print(f"  post: LEZ block {a.tip_id} hash 0x{tip_hash}, L1 slot {x['l1_slot']} (LIB {lib}), "
                      f"L1 block {x['l1_block_id']}, signer index {x.get('signer_index')}")
                return 0
            if verdict == "refuse":
                print(f"REFUSED: {x}", file=sys.stderr)
                return 1
    except (OSError, ValueError, KeyError, RuntimeError) as e:
        print(f"ERROR: {e}", file=sys.stderr)
        return 2
    what = "no final post" if a.newest_final else f"no post for LEZ block {a.tip_id}"
    print(f"REFUSED: {what} in {a.windows} windows of {a.window} slots below the LIB {lib}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
