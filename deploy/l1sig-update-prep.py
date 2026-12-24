# SPDX-License-Identifier: MIT OR Apache-2.0
"""l1sig-update-prep: RUNBOOK §7's withdrawal steps 2-3 for ROUTE=l1sig, in one read-only command. Stdlib only;
run with `python3 -I -B`. It proves, signs and sends nothing.

  l1sig-update-prep.py --posts F [--posts F ...] --lib SLOT  --from FIRST [--checkpoint-msg HEX] [--cover N]
                       --out DIR [--witness-bin PATH]
  l1sig-update-prep.py --node URL --slots A:B [--slots A:B ...] --channel HEX --era HEX  --from FIRST ... (as above)

Input: the channel's posts, as `l1sig-fetch-041.py collect` writes them (step 2; several files are merged), or
collected here (--node with --slots, at most one GET a second; the LIB then comes from the node). FIRST is the
gate's `checkpointTipId() + 1`; --checkpoint-msg is the gate's `checkpointMsg()`, which the first post's parent
must equal.

The pick (the hand-picked runs of docs/SEQSIG-ACCREDITED.md §12 and RUNBOOK §7 follow it):
  - the run is the MsgId chain from the post carrying LEZ block FIRST, one post per block, consecutive block ids,
    every block hash recomputed; a fork or a re-post (two posts on one parent) is refused, not chosen between;
  - FINAL ONLY: the chain is cut at the first post above the LIB or not read from a final slot window (collect's
    `l1_final_when_read`: posts from `--recent` or `--block-ids` are not known final); the signers too;
  - the anchor: with --cover N, the first post at or after LEZ block N; without it, the newest post that still has
    the threshold after it (the longest run that can be submitted now);
  - the signers: after the anchor, the first post of each committee key not seen yet, until the channel's
    configuration threshold. Never the anchor itself.
It refuses (exit 1) when fewer than the threshold of distinct committee keys have a final post after the anchor:
wait for the LIB, never lower the threshold. With --node, the windows are cut at the LIB it reads and more are
added up to it (10,000 slots each). With --posts, the run stops where the final slots read stop being contiguous
from the start post (or at --lib, if lower). It refuses when the start post's slot was not read in a final window,
when a ChannelConfig op of the channel sits at or after
the start post (the committee read is not the run's), and when the chain reaches a post without a LEZ block. A gap
or a block hash that does not recompute ends the run there (the update stops before it). Input files with
collect `anomalies` or `unreachable` blocks are refused (exit 2). Earlier outputs in DIR are removed first.

Then: l1sig-fetch-041.py `witness --kind update` (DIR/w.json), and with --witness-bin, `l1sig-witness check` and
`borsh` (DIR/w.bin). DIR/pick.json records the pick. Step 4's commands (executor only) are printed, not run.
Exit 0 picked, 1 refused, 2 usage or an input that cannot be read.
"""
import argparse
import json
import os
import re
import subprocess
import sys
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
FETCH = os.path.join(HERE, "l1sig-fetch-041.py")
OUTPUTS = ("w.json", "w.bin", "pick.json", "posts.json")
SLOT_GET = re.compile(r"/cryptarchia/blocks\?slot_from=(\d+)&slot_to=(\d+)")


class Refuse(Exception):
    pass


def bare(h):
    h = (h or "").strip().lower()
    return h[2:] if h.startswith("0x") else h


def merge(ranges):
    out = []
    for a, b in sorted(ranges):
        if out and a <= out[-1][1] + 1:
            out[-1] = (out[-1][0], max(out[-1][1], b))
        else:
            out.append((a, b))
    return out


def windows_to(slots, lib, size=10_000):
    """--slots windows cut at `lib` (a window above it dropped), each at most `size` slots, and more up to `lib`."""
    out = []
    for w in slots:
        lo, hi = (int(x) for x in w.split(":"))
        for a in range(lo, min(hi, lib) + 1, size):
            out.append((a, min(hi, lib, a + size - 1)))
    hi = max((b for _, b in out), default=None)
    while hi is not None and lib > hi:
        out.append((hi + 1, min(lib, hi + size)))
        hi = out[-1][1]
    return out


def read_to(posts, first, lib, final_ranges):
    """The highest slot the read is contiguous to from the start post, capped at `lib`: the pick's LIB. Raises
    Refuse when the start post's slot is not inside a final range read."""
    s0 = next((int(p["l1_slot"]) for p in posts if p.get("lez_block_id") is not None and int(p["lez_block_id"]) == first), None)
    if s0 is None:
        return lib  # pick names it
    span = next(((a, b) for a, b in final_ranges if a <= s0 <= b), None)
    if span is None:
        got = ", ".join(f"{a}..{b}" for a, b in final_ranges) or "none"
        raise Refuse(f"the start post's L1 slot {s0} is not inside the final slots read ({got}): read from its slot")
    return min(lib, span[1])


def load(paths):
    """Merge collect outputs: one channel, era and committee (keys, threshold, config tip); posts deduplicated by
    MsgId (a final copy wins over a not-final one; two copies must carry the same transaction); config ops and the
    final slot ranges read (`read.final`, else the `--slots` GETs) kept."""
    doc, by_msg, ranges = None, {}, []
    for path in paths:
        with open(path) as f:
            d = json.load(f)
        if d.get("anomalies") or d.get("unreachable"):
            raise ValueError(f"{path}: collect recorded {len(d.get('anomalies') or [])} anomalies and "
                             f"{len(d.get('unreachable') or [])} blocks it could not read: read again, or pick by hand")
        if doc is None:
            doc = {k: d[k] for k in ("channel", "era", "committee")}
            doc["what"] = "merged by l1sig-update-prep.py from " + ", ".join(os.path.basename(p) for p in paths)
            doc["posts"], doc["configs"] = [], []
        else:
            for k in ("channel", "era"):
                if bare(d[k]) != bare(doc[k]):
                    raise ValueError(f"{path}: {k} {d[k]} differs from {doc[k]}")
            for k in ("keys", "configuration_threshold", "config_tip"):
                if d["committee"].get(k) != doc["committee"].get(k):
                    raise ValueError(f"{path}: the committee's {k} differs (a config change between reads: pick by hand)")
        doc["configs"] += d.get("configs") or []
        r = d.get("read") or {}
        ranges += ([tuple(x) for x in r["final"]] if "final" in r else
                   [(int(m.group(1)), int(m.group(2))) for g in d.get("gets", []) for m in [SLOT_GET.search(g)] if m])
        for p in d["posts"]:
            q = by_msg.get(p["msg_id"])
            if q is None:
                by_msg[p["msg_id"]] = p
                doc["posts"].append(p)
            elif q.get("tx") != p.get("tx"):
                raise ValueError(f"{path}: post 0x{bare(p['msg_id'])[:16]}… read twice with different transactions")
            elif p.get("l1_final_when_read") is True and q.get("l1_final_when_read") is not True:
                doc["posts"][doc["posts"].index(q)] = by_msg[p["msg_id"]] = p
    doc["final_ranges"] = merge(ranges)
    return doc


def pick(posts, keys, threshold, lib, first, cover=None, checkpoint_msg=None, final_ranges=None, configs=()):
    """-> (anchor, signers, run): posts of the update's run. Raises Refuse. With final_ranges (the final slot ranges
    read, merged), those must hold the start post's slot through the LIB without a hole."""
    starts = [p for p in posts if p.get("lez_block_id") is not None and int(p["lez_block_id"]) == first]
    if not starts:
        raise Refuse(f"no post carries LEZ block {first} (the run's first: checkpointTipId() + 1) in the posts read")
    if len(starts) > 1:
        raise Refuse(f"{len(starts)} posts carry LEZ block {first} (a re-post after a reorg?): pick by hand")
    if checkpoint_msg is not None and bare(starts[0]["parent"]) != bare(checkpoint_msg):
        raise Refuse(f"the post carrying LEZ block {first} follows MsgId 0x{bare(starts[0]['parent'])}, "
                     f"not the gate's checkpointMsg() 0x{bare(checkpoint_msg)}")
    by_parent = {}
    for p in posts:
        by_parent.setdefault(p["parent"], []).append(p)
    s0 = int(starts[0]["l1_slot"])
    if final_ranges is not None and not any(a <= s0 and lib <= b for a, b in final_ranges):
        got = ", ".join(f"{a}..{b}" for a, b in final_ranges) or "none"
        raise Refuse(f"the final slots read ({got}) do not hold {s0} (the start post) through the LIB {lib} without "
                     f"a hole: a fork there would not be seen; read the missing slots")
    late = [c for c in configs if int(c["l1_slot"]) >= s0]
    if late:
        raise Refuse(f"a ChannelConfig op of the channel at L1 slot {late[0]['l1_slot']}, at or after the start post: "
                     f"the committee read is not the run's; pick by hand")
    chain = [starts[0]]
    while True:
        nxt = by_parent.get(chain[-1]["msg_id"], [])
        if len(nxt) > 1:
            raise Refuse(f"{len(nxt)} posts follow the post of LEZ block {chain[-1]['lez_block_id']} "
                         f"(a fork or a re-post): pick by hand")
        if not nxt:
            break
        if nxt[0].get("lez_block_id") is None:
            raise Refuse(f"a post without a LEZ block (MsgId 0x{bare(nxt[0]['msg_id'])[:16]}…) follows the post of LEZ "
                         f"block {chain[-1]['lez_block_id']}: pick by hand")
        chain.append(nxt[0])
    run, stop = [], ""
    for p in chain:
        if int(p["l1_slot"]) > lib or p.get("l1_final_when_read") is not True:
            break
        if run and int(p["lez_block_id"]) != int(run[-1]["lez_block_id"]) + 1:
            stop = f"; the run ends before a gap: the chain goes from LEZ block {run[-1]['lez_block_id']} to {p['lez_block_id']}"
            break
        if not p.get("lez_hash_ok"):
            stop = f"; the run ends before LEZ block {p['lez_block_id']}: its block hash does not recompute"
            break
        run.append(p)
    if not run:
        raise Refuse(f"the post carrying LEZ block {first} (L1 slot {chain[0]['l1_slot']}) is above the LIB {lib} "
                     f"or was not read from a final slot window{stop}")
    keys = list(keys)

    def signers_after(i):
        got, seen = [], set()
        for p in run[i + 1:]:
            if p["signer"] in keys and p["signer"] not in seen:
                seen.add(p["signer"])
                got.append(p)
                if len(got) == threshold:
                    return got
        return None

    last = run[-1]
    if cover is not None:
        at = [i for i, p in enumerate(run) if int(p["lez_block_id"]) >= cover]
        if not at:
            raise Refuse(f"no final post at or after LEZ block {cover} yet: the newest final post of the run carries "
                         f"{last['lez_block_id']} (L1 slot {last['l1_slot']}, LIB {lib}){stop}")
        i = at[0]
        sig = signers_after(i)
        if sig is None:
            n = len({p["signer"] for p in run[i + 1:] if p["signer"] in keys})
            raise Refuse(f"after anchor {run[i]['lez_block_id']}, {n} of the threshold {threshold} committee keys have "
                         f"a final post (LIB {lib}): wait for the LIB{stop}")
    else:
        for i in range(len(run) - 1, -1, -1):
            sig = signers_after(i)
            if sig is not None:
                break
        else:
            raise Refuse(f"no post of the run {first}..{last['lez_block_id']} has the threshold {threshold} of "
                         f"committee keys after it among final posts (LIB {lib}): wait for the LIB{stop}")
    end = run.index(sig[-1])
    return run[i], sig, run[:end + 1]


def lib_slot(node):
    req = urllib.request.Request(node.rstrip("/") + "/cryptarchia/info", headers={"Accept": "application/json"})
    with urllib.request.urlopen(req, timeout=30) as r:
        return int(json.load(r)["cryptarchia_info"]["lib_slot"])


def run_tool(cmd):
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        raise RuntimeError(f"{os.path.basename(cmd[0 if cmd[0] != sys.executable else 3])}: "
                           + (r.stderr or r.stdout).strip()[-600:])
    return r.stdout


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--posts", action="append", help="a collect output (repeatable)")
    ap.add_argument("--node", help="collect here: a Logos Blockchain node's API (read-only)")
    ap.add_argument("--slots", action="append", help="with --node: a window A:B of final L1 slots (repeatable)")
    ap.add_argument("--channel")
    ap.add_argument("--era")
    ap.add_argument("--lib", type=int, help="the LIB slot (with --posts; --node reads it)")
    ap.add_argument("--from", dest="first", type=int, required=True, help="checkpointTipId() + 1")
    ap.add_argument("--checkpoint-msg", help="the gate's checkpointMsg(): the first post's parent")
    ap.add_argument("--cover", type=int, help="the last LEZ block the update must cover (default: as far as final posts allow)")
    ap.add_argument("--out", required=True)
    ap.add_argument("--witness-bin", help="l1sig-witness: check the witness and write w.bin")
    a = ap.parse_args(argv)
    if bool(a.posts) == bool(a.node):
        ap.error("give --posts, or --node with --slots")
    if a.node and not (a.slots and a.channel and a.era):
        ap.error("--node needs --slots, --channel and --era")
    if a.posts and a.lib is None:
        ap.error("--posts needs --lib (the slot the posts were final at)")
    os.makedirs(a.out, exist_ok=True)
    for n in OUTPUTS:  # an earlier run's files must not pass for this one's
        if os.path.exists(os.path.join(a.out, n)):
            os.remove(os.path.join(a.out, n))
    wbin, lib, given = None, a.lib, a.lib
    try:
        paths = a.posts or []
        if a.node:
            lib = given = lib_slot(a.node)
            for lo, hi in windows_to(a.slots, lib):  # cut at the LIB read now, and filled up to it
                p = os.path.join(a.out, f"posts-{lo}-{hi}.json")
                run_tool([sys.executable, "-I", "-B", FETCH, "collect", "--node", a.node, "--rate", "1",
                          "--channel", bare(a.channel), "--era", bare(a.era), "--slots", f"{lo}:{hi}", "--out", p])
                paths.append(p)
        doc = load(paths)
        c = doc["committee"]
        lib = read_to(doc["posts"], a.first, lib, doc["final_ranges"])
        anchor, sig, run = pick(doc["posts"], c["keys"], int(c["configuration_threshold"]), lib, a.first,
                                a.cover, a.checkpoint_msg, doc["final_ranges"], doc["configs"])
        merged = os.path.join(a.out, "posts.json")
        with open(merged, "w") as f:
            json.dump(doc, f, indent=1)
        w = os.path.join(a.out, "w.json")
        ids = [int(p["lez_block_id"]) for p in sig]
        run_tool([sys.executable, "-I", "-B", FETCH, "witness", "--posts", merged, "--kind", "update",
                  "--from", str(a.first), "--anchor", str(anchor["lez_block_id"]),
                  "--sign", ",".join(map(str, ids)), "--out", w])
        with open(w) as f:
            wd = json.load(f)  # the witness step finds posts by block id; the pick followed the MsgId chain
        if (wd["anchor"]["block_hash"] != anchor["lez_block_hash"] or len(wd["posts"]) != len(run)
                or [p["tx"] for p in wd["posts"]] != [p["tx"] for p in run]
                or wd["start"]["parent"] != run[0]["parent"]):
            raise RuntimeError("the witness's run is not the picked run (a post id or block hash differs): pick by hand")
        checked = "not checked (no --witness-bin)"
        if a.witness_bin:
            out = run_tool([a.witness_bin, "check", w])
            checked = out.strip().splitlines()[0][:120] if out.strip() else "checked"
            wbin = os.path.join(a.out, "w.bin")
            run_tool([a.witness_bin, "borsh", w, wbin])
        rec = {"from": a.first, "anchor": int(anchor["lez_block_id"]), "signers": ids,
               "signer_keys": [p["signer"] for p in sig], "last": int(run[-1]["lez_block_id"]),
               "posts": len(run), "lib": lib, "threshold": int(c["configuration_threshold"]),
               "checkpoint_msg": bare(a.checkpoint_msg) or None, "check": checked}
        with open(os.path.join(a.out, "pick.json"), "w") as f:
            json.dump(rec, f, indent=1)
    except Refuse as e:
        cut = (f" (the final slots read stop at {lib}, before the LIB {given}: read slots {lib + 1}..{given} too)"
               if lib is not None and given is not None and lib < given else "")
        print(f"REFUSED: {e}{cut}", file=sys.stderr)
        return 1
    except Exception as e:  # noqa: BLE001: anything unexpected is an ERROR (2), never a pick
        print(f"ERROR: {type(e).__name__}: {e}", file=sys.stderr)
        return 2
    n = rec["anchor"]
    print(f"ANCHOR={n}")
    print(f"SIGN={','.join(map(str, ids))}")
    print(f"  run {a.first}..{rec['last']}: {rec['posts']} posts, {len(ids)} signed (threshold {rec['threshold']}), "
          f"all at or below the LIB {lib}" + (f" (the final slots read stop there; the LIB given was {given})"
                                              if lib != given else ""))
    print(f"  witness {w}: {checked}")
    print("next, RUNBOOK §7 steps 1 and 4 (executor only; S = the state file, B = a block folder):")
    print(f"  outbound_host scan --rpc <forwarder> --dir B --from {a.first} --to {n + 3}")
    print(f"  l1sig update --state S --dir B --to {n} --witness {wbin or '<w.bin: run again with --witness-bin>'} --out U "
          f"--elf <ELF_DIR>/outbound_guest_l1sig.bin --image-id <UPDATE_IMAGE_ID>")
    print(f"  outbound_host update --failsafe --no-exec --rpc <forwarder> --dir B --state S --to {n} --out UH")
    print("  cmp UH/journal.hex U/vault-journal.hex")
    return 0


if __name__ == "__main__":
    sys.exit(main())
