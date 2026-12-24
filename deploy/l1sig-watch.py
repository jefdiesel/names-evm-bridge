# SPDX-License-Identifier: MIT OR Apache-2.0
"""l1sig-watch: before `finalize`, check the L1SigGate's pending update against the L1's own posts. Read-only, stdlib
only; run with `python3 -I -B`. It never calls `contest`, proves nothing and holds no key.

  l1sig-watch.py --rpc <Sepolia RPC> --gate <L1SigGate> (--posts F [--posts F ...] | --node URL --slots A:B ...)
                 [--submit-tx HASH] [--lookback BLOCKS] [--out DIR]

It reads the gate's `pending()`, `committeeKeys()`, `CHANNEL_ID()`, `era()` and `CONTEST_WINDOW()`, finds the `submit`
transaction whose `UpdateAccepted` carries the pending journal digest (or takes --submit-tx) and decodes its run, then
walks that run against the channel's posts (step 2's collect output, or collected here through l1sig-fetch-041.py,
at most one GET a second). Read the posts up to the newest final slot: a conflicting post may land after the run's.

ALARM (exit 1) when the L1 holds, at a parent of the run (the gate's startParent, then each run post's MsgId), a post
by a committee key other than the run's post there: the gate's `contest` kind POST takes it (a double post by the
run's counted signer ejects that key; another key opens a fork dispute). Also when the pending anchor's block id or
hash differs from the L1 post with the anchor's MsgId, or a counted run entry names a key other than the post's
signer. For each conflicting post it writes DIR/evidence-<at>-<msg>.json, the aux guest's `post` witness
(`lez-bridge/outbound-l1sig/colab-prove.sh aux <it> NAME`, the owner's proof), and prints the `contest` arguments.
INCOMPLETE (exit 3) when a run post or the anchor is not among the posts read, or when what was read does not
cover the L1 without a gap from the gate's start parent post to the tip: the final slot ranges must run from that
post's slot up to the LIB, every block from the LIB to the tip must have been read at most 2 h ago, and the posts
read must chain without a break from the newest back to the start parent post. With --node it reads that itself:
the node's header list paged down to the LIB (it answers 512 ids a page) and each of those blocks by id (about
1,000 blocks, 8 h, on the public testnet), then the given --slots and more up to the LIB in 10,000-slot windows,
at one GET a second; the files it writes record the read (`read`). Posts files without a `read` record count only
their final slot ranges (from `gets`): a check of them alone ends INCOMPLETE. OK (exit 0) when
every run post is on the L1, nothing conflicts and the read covers the window. Exit 0 also with no pending update;
2 for usage or a read error. Every line says how long the contest window has left.
"""
import argparse
import calendar
import hashlib
import json
import os
import re
import subprocess
import sys
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
FETCH = os.path.join(HERE, "l1sig-fetch-041.py")

# selectors and the event topic, from `cast sig` / `cast keccak` (vault/src/L1SigGate.sol)
SEL_PENDING = "e20ccec3"          # pending()
SEL_CONTEST_WINDOW = "3cb39682"   # CONTEST_WINDOW()
SEL_KEYS = "0b7b0291"             # committeeKeys()
SEL_CHANNEL = "b0c0c514"          # CHANNEL_ID()
SEL_ERA = "143e55e0"              # era(): the L1 fork digest the gate takes posts under
SEL_SUBMIT = "841ad310"           # submit(bytes,bytes,(uint256,bytes32)[])
SEL_EJECTED = "40b63b87"          # ejected(bytes32)
SEL_ALARM_EPOCH = "7555848a"      # alarmEpoch(bytes32)
SEL_EPOCH = "900cf0cf"            # epoch()
SEL_DISPUTE = "f240f7c3"          # dispute(): (uint64 at, uint64 blockId, bytes32 pendingHash, uint256 kind)
RUN_TAG = b"RFP022/l1sig/run/v1"  # L1SigGate.runHashOf
TOPIC_ACCEPTED = "6ee5972afdd0fad1567e1b5625d1996b7272d869740f14a110280b8b32879a74"
# UpdateAccepted(bytes32 journalDigest, bytes32 newState, uint64 blockId, bytes32 blockHash, uint64 signers, uint256 finalizableAt)
COUNTED = 1 << 16
MAX_AGE = 2 * 3600   # a read above the LIB older than this no longer reaches the tip
PENDING_FIELDS = ["journalDigest", "prevState", "newState", "anchorMsgId", "blockHash", "epoch", "blockId",
                  "acceptedAt", "signers", "runHash", "committee", "startParent", "newEra", "eraChange"]
UINT_FIELDS = {"epoch", "blockId", "acceptedAt", "signers", "eraChange"}


def bare(h):
    h = (h or "").strip().lower()
    return h[2:] if h.startswith("0x") else h


def words(hexdata):
    d = bare(hexdata)
    if len(d) % 64:
        raise ValueError(f"ABI data of {len(d) // 2} bytes is not whole words")
    return [d[i:i + 64] for i in range(0, len(d), 64)]


def decode_pending(hexdata):
    w = words(hexdata)
    if len(w) != len(PENDING_FIELDS):
        raise ValueError(f"pending(): {len(w)} words, expected {len(PENDING_FIELDS)}")
    return {k: int(v, 16) if k in UINT_FIELDS else v for k, v in zip(PENDING_FIELDS, w)}


def decode_bytes32_array(hexdata):
    w = words(hexdata)
    off = int(w[0], 16) // 32
    n = int(w[off], 16)
    return w[off + 1:off + 1 + n]


def run_hash(run):
    """L1SigGate.runHashOf: sha256(tag || (entry, msgId) as 64 bytes each)."""
    return hashlib.sha256(RUN_TAG + b"".join(int(e).to_bytes(32, "big") + bytes.fromhex(bare(m)) for e, m in run)).hexdigest()


def decode_submit_run(calldata):
    """submit(bytes journal, bytes seal, (uint256 entry, bytes32 msgId)[] run) -> [(entry, msgId)]."""
    d = bare(calldata)
    if d[:8] != SEL_SUBMIT:
        raise ValueError(f"not a submit call (selector 0x{d[:8]})")
    w = words(d[8:])
    off = int(w[2], 16) // 32
    n = int(w[off], 16)
    return [(int(w[off + 1 + 2 * i], 16), w[off + 2 + 2 * i]) for i in range(n)]


def judge(pending, run, posts, keys):
    """-> (alarms, unknowns, notes). alarms: dicts with what, at (or None), post (or None)."""
    alarms, unknowns, notes = [], [], []
    keys = [bare(k) for k in keys]
    by_parent, by_msg = {}, {}
    for p in posts:
        by_parent.setdefault(bare(p["parent"]), []).append(p)
        by_msg[bare(p["msg_id"])] = p
    parent = bare(pending["startParent"])
    for at, (entry, msg) in enumerate(run):
        msg = bare(msg)
        here = by_parent.get(parent, [])
        mine = [p for p in here if bare(p["msg_id"]) == msg]
        if not mine:
            unknowns.append(f"run post {at} (MsgId 0x{msg[:16]}…) is not among the posts read")
        else:
            p = mine[0]
            if entry & COUNTED:
                idx = entry & 0xFFFF
                if idx >= len(keys) or bare(p["signer"]) != keys[idx]:
                    alarms.append({"what": f"run post {at} (LEZ {p['lez_block_id']}) is counted for key index {idx}, "
                                           f"but the L1 post is signed by 0x{bare(p['signer'])[:16]}…",
                                   "at": None, "post": None})
        for q in here:
            if bare(q["msg_id"]) == msg or bare(q["signer"]) not in keys:
                continue
            counted_key = keys[entry & 0xFFFF] if entry & COUNTED and (entry & 0xFFFF) < len(keys) else None
            double = bare(q["signer"]) == counted_key
            kind = ("a double post by the run's counted signer (contest ejects the key)"
                    if double else "a fork: another post at the run's parent (contest opens a dispute)")
            final = "final" if q.get("l1_final_when_read") else "NOT final yet"
            alarms.append({"what": f"at run position {at}: L1 post LEZ {q.get('lez_block_id')} (MsgId 0x{bare(q['msg_id'])[:16]}…, "
                                   f"key 0x{bare(q['signer'])[:16]}…, {final}) shares the parent 0x{parent[:16]}…: {kind}",
                           "at": at, "post": q, "key": bare(q["signer"]), "double": double})
        parent = msg
    a = by_msg.get(bare(pending["anchorMsgId"]))
    if a is None:
        unknowns.append(f"the anchor post (MsgId 0x{bare(pending['anchorMsgId'])[:16]}…) is not among the posts read")
    elif int(a["lez_block_id"]) != int(pending["blockId"]) or bare(a["lez_block_hash"]) != bare(pending["blockHash"]):
        alarms.append({"what": f"the anchor post carries LEZ {a['lez_block_id']} hash 0x{bare(a['lez_block_hash'])[:16]}…, "
                               f"the gate holds LEZ {pending['blockId']} hash 0x{bare(pending['blockHash'])[:16]}…",
                       "at": None, "post": None})
    else:
        notes.append(f"anchor LEZ {pending['blockId']} hash 0x{bare(pending['blockHash'])[:16]}… matches the L1 post")
    return alarms, unknowns, notes


SLOT_GET = re.compile(r"/cryptarchia/blocks\?slot_from=(\d+)&slot_to=(\d+)")


def final_ranges(doc):
    """The final slot ranges a posts file read: its `read` record, else its `collect --slots` GETs."""
    r = doc.get("read") or {}
    if "final" in r:
        return [(int(a), int(b)) for a, b in r["final"]]
    return [(int(m.group(1)), int(m.group(2))) for g in doc.get("gets", []) for m in [SLOT_GET.search(g)] if m]


def merge(ranges):
    out = []
    for a, b in sorted(ranges):
        if out and a <= out[-1][1] + 1:
            out[-1] = (out[-1][0], max(out[-1][1], b))
        else:
            out.append((a, b))
    return out


def iso_age(at, now):
    try:
        return now - calendar.timegm(time.strptime(at, "%Y-%m-%dT%H:%M:%SZ"))
    except (TypeError, ValueError):
        return None


def coverage(docs, posts, start_parent, now, max_age=MAX_AGE):
    """-> (problems, summary). The read must reach from the gate's start parent post to the L1 tip: final slot
    ranges without a gap from that post's slot up to the LIB, every block above the LIB (a `read` record with
    recent "all", written only by a read that paged the node's header list down to the LIB), made at most
    `max_age` seconds ago; and the posts read must chain without a break from the newest one back to the start
    parent post (a node answer cut short shows as a break). A conflicting post at a run parent can only follow the
    start parent post."""
    problems = []
    ranges = merge(r for d in docs for r in final_ranges(d))
    tops = [d["read"] for d in docs if (d.get("read") or {}).get("recent") == "all"]
    top = max(tops, key=lambda r: int(r["tip_slot"])) if tops else None
    by_msg = {bare(p["msg_id"]): p for p in posts}
    start = by_msg.get(bare(start_parent))
    got = ", ".join(f"{a}..{b}" for a, b in ranges) or "none"
    summary = f"final slots read: {got}"
    lost = [u.get("id", "?") for d in docs for u in d.get("unreachable") or []]
    if lost:
        problems.append(f"{len(lost)} block(s) the node did not serve (first 0x{str(lost[0])[:16]}…): read again")
    if top:
        summary += (f"; {'every block' if not lost else 'the blocks it got'} above the LIB (slot {top['lib_slot']}, "
                    f"{top.get('blocks', '?')} blocks) to the tip (slot {top['tip_slot']}), read {top.get('at', '?')}")
        age = iso_age(top.get("at"), now)
        if age is None or age > max_age:
            problems.append(f"the read above the LIB was made at {top.get('at')}, "
                            f"{'?' if age is None else age // 60} min ago (more than {max_age // 60}): run with --node")
    else:
        problems.append("no read of the blocks above the LIB (the last ~8 h on the public testnet): a conflicting "
                        "post there would be missed; run with --node")
    if start is None:
        problems.append(f"the gate's start parent post (MsgId 0x{bare(start_parent)[:16]}…) is not among the posts "
                        f"read: read from its slot")
        return problems, summary
    if not (top and int(start["l1_slot"]) > int(top["lib_slot"])):
        s0 = int(start["l1_slot"])
        need = int(top["lib_slot"]) if top else max((b for _, b in ranges), default=s0)
        span = next(((a, b) for a, b in ranges if a <= s0 <= b), None)
        if span is None or span[1] < need:
            frm = s0 if span is None else span[1] + 1
            problems.append(f"final slots {frm}..{need} were not read (from the start parent post at slot {s0} "
                            f"to the LIB): add --slots {frm}:{need}")
    newest = max(posts, key=lambda p: int(p["l1_slot"]))
    cur, seen = newest, set()
    while bare(cur["msg_id"]) != bare(start_parent):
        nxt = by_msg.get(bare(cur["parent"]))
        if nxt is None or bare(cur["msg_id"]) in seen:
            problems.append(f"the posts read break: LEZ {cur.get('lez_block_id')} (L1 slot {cur['l1_slot']}) has a parent "
                            f"(0x{bare(cur['parent'])[:16]}…) that was not read, so blocks between the start parent post "
                            f"and it are missing")
            return problems, summary
        seen.add(bare(cur["msg_id"]))
        cur = nxt
    summary += f"; posts chain from the start parent post to the newest read (LEZ {newest.get('lez_block_id')}, slot {newest['l1_slot']})"
    return problems, summary


class Rpc:
    def __init__(self, url, pause=0.25):
        self.url, self.pause, self.n = url, pause, 0

    def __call__(self, method, params):
        if self.n:
            time.sleep(self.pause)
        self.n += 1
        body = json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}).encode()
        req = urllib.request.Request(self.url, data=body, method="POST", headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=60) as r:
            out = json.load(r)
        if "error" in out:
            raise RuntimeError(f"{method}: {json.dumps(out['error'])[:300]}")
        return out["result"]


def call(rpc, gate, sel, arg=""):
    return rpc("eth_call", [{"to": gate, "data": "0x" + sel + bare(arg)}, "latest"])


def handled(rpc, gate, alarms):
    """Split post alarms the gate has already acted on (contest would revert): a key already ejected (NotAMember),
    or a fork alarm this key has already raised in this epoch (AlarmSpent). -> (still to act on, handled)."""
    act, done, epoch = [], [], None
    for x in alarms:
        if not x.get("key"):
            act.append(x)
            continue
        if int(call(rpc, gate, SEL_EJECTED, x["key"]), 16):
            done.append(dict(x, why="its key is already ejected (contest reverts NotAMember)"))
            continue
        if not x["double"]:
            epoch = int(call(rpc, gate, SEL_EPOCH), 16) if epoch is None else epoch
            if int(call(rpc, gate, SEL_ALARM_EPOCH, x["key"]), 16) == epoch + 1:
                done.append(dict(x, why="this key already raised its fork alarm in this epoch (contest reverts AlarmSpent)"))
                continue
        act.append(x)
    return act, done


def find_submit(rpc, gate, digest, lookback, span=1000):
    """The transaction whose UpdateAccepted carries `digest`, searched back from the head in spans of `span`."""
    head = int(rpc("eth_blockNumber", []), 16)
    hi = head
    while hi > head - lookback and hi >= 0:
        lo = max(hi - span + 1, head - lookback + 1, 0)
        logs = rpc("eth_getLogs", [{"address": gate, "topics": ["0x" + TOPIC_ACCEPTED],
                                    "fromBlock": hex(lo), "toBlock": hex(hi)}])
        for lg in reversed(logs):
            if words(lg["data"])[0] == bare(digest):
                return lg["transactionHash"]
        hi = lo - 1
    raise RuntimeError(f"no UpdateAccepted with journal digest 0x{bare(digest)} in the last {lookback} blocks "
                       f"(give --submit-tx, or a larger --lookback)")


def node_get(node, path, timeout=120):
    req = urllib.request.Request(node.rstrip("/") + path, method="GET", headers={"Accept": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        out = json.load(r)
    time.sleep(1)  # at most one GET a second, as collect
    return out


def headers_to_lib(get, tip, lib, pages=40):
    """The node's block ids from `tip` down to `lib`, both included. The node answers at most 512 a page (seen
    2026-12-21), each page starting at its `from`: page from the last id until `lib` comes back."""
    ids, frm = [], tip
    for _ in range(pages):
        page = get(f"/cryptarchia/headers?from={frm}&to={lib}")
        new = [i for i in page if i not in ids]
        if page and page[0] != frm:
            raise RuntimeError(f"the header page from {frm} starts at {page[0]}")
        ids += new
        if lib in page:
            return ids
        if not new:
            raise RuntimeError(f"the header list stops at {frm} before the LIB {lib}")
        frm = page[-1]
    raise RuntimeError(f"more than {pages} header pages between the tip and the LIB")


def collect(node, channel, era, extra, path):
    r = subprocess.run([sys.executable, "-I", "-B", FETCH, "collect", "--node", node, "--rate", "1",
                        "--channel", channel, "--era", era, *extra, "--out", path], capture_output=True, text=True)
    if r.returncode != 0:
        raise RuntimeError("collect: " + (r.stderr or r.stdout).strip()[-400:])


def stamp(path, read):
    with open(path) as f:
        d = json.load(f)
    d["read"] = read
    with open(path, "w") as f:
        json.dump(d, f)


def windows_to(slots, lib, size=10_000):
    """The given final windows and more up to `lib`, every one cut to at most `size` slots."""
    out = []
    for w in slots:
        lo, hi = (int(x) for x in w.split(":"))
        for a in range(lo, hi + 1, size):
            out.append((a, min(hi, a + size - 1)))
    hi = max((b for _, b in out), default=None)
    while hi is not None and lib > hi:
        out.append((hi + 1, min(lib, hi + size)))
        hi = out[-1][1]
    return out


def read_node(node, slots, channel, era, out):
    """Every block from the LIB to the tip (the node's header list, paged down to the LIB, then each block by id),
    then the given final windows and more up to that LIB."""
    os.makedirs(out, exist_ok=True)
    at = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    i = node_get(node, "/cryptarchia/info")["cryptarchia_info"]
    ids = headers_to_lib(lambda p: node_get(node, p), i["tip"], i["lib"])
    recent = os.path.join(out, "watch-posts-recent.json")
    collect(node, channel, era, ["--block-ids", ",".join(ids)], recent)
    stamp(recent, {"recent": "all", "tip_slot": int(i["slot"]), "lib_slot": int(i["lib_slot"]), "lib_id": i["lib"],
                   "blocks": len(ids), "at": at, "final": []})
    paths = [recent]
    for lo, hi in windows_to(slots, int(i["lib_slot"])):
        path = os.path.join(out, f"watch-posts-{lo}-{hi}.json")
        collect(node, channel, era, ["--slots", f"{lo}:{hi}"], path)
        stamp(path, {"final": [[lo, hi]], "at": at})
        paths.append(path)
    return paths


def evidence(post, era):
    return {"kind": "post", "post": {"era": bare(era) or None, "tx": post["tx"], "sig": post["signature"]},
            "note": "REAL post of the channel, from l1sig-watch.py: the aux guest's post witness for the gate's contest"}


def main(argv=None, rpc=None, now=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--rpc", required=True)
    ap.add_argument("--gate", required=True)
    ap.add_argument("--posts", action="append")
    ap.add_argument("--node")
    ap.add_argument("--slots", action="append")
    ap.add_argument("--submit-tx")
    ap.add_argument("--lookback", type=int, default=9000, help="Sepolia blocks to search for the submit (default 9000, ~30 h)")
    ap.add_argument("--out", help="where evidence and collected posts go (default: the current directory)")
    a = ap.parse_args(argv)
    if bool(a.posts) == bool(a.node):
        ap.error("give --posts, or --node with --slots")
    if a.node and not a.slots:
        ap.error("--node needs --slots")
    out = a.out or "."
    rpc = rpc or Rpc(a.rpc)
    now = int(time.time()) if now is None else now
    try:
        p = decode_pending(call(rpc, a.gate, SEL_PENDING))
        window = int(call(rpc, a.gate, SEL_CONTEST_WINDOW), 16)
        if p["acceptedAt"] == 0:
            print("OK: no pending update")
            return 0
        left = p["acceptedAt"] + window - now
        when = (f"contest window closes in {left // 3600} h {left % 3600 // 60} min" if left > 0
                else f"contest window CLOSED {-left // 60} min ago: finalize is open")
        keys = decode_bytes32_array(call(rpc, a.gate, SEL_KEYS))
        channel = words(call(rpc, a.gate, SEL_CHANNEL))[0]
        era = words(call(rpc, a.gate, SEL_ERA))[0]
        tx = a.submit_tx or find_submit(rpc, a.gate, p["journalDigest"], a.lookback)
        t = rpc("eth_getTransactionByHash", [tx])
        if t is None or bare(t.get("to")) != bare(a.gate):
            raise RuntimeError(f"transaction {tx} is not a call to the gate")
        run = decode_submit_run(t["input"])
        if run_hash(run) != bare(p["runHash"]):
            raise RuntimeError(f"the run in {tx} is not the pending update's (its hash differs from pending().runHash): "
                               f"a cancelled or older submit? Give the pending one's --submit-tx, or none")
        paths = list(a.posts or [])
        if a.node:
            paths += read_node(a.node, a.slots, channel, era, out)
        posts, seen, docs = [], set(), []
        for path in paths:
            with open(path) as f:
                d = json.load(f)
            docs.append(d)
            if bare(d["channel"]) != channel:
                raise ValueError(f"{path}: channel {d['channel']} is not the gate's 0x{channel}")
            if bare(d.get("era")) != era:
                raise ValueError(f"{path}: era {d.get('era')} is not the gate's 0x{era}")
            for q in d["posts"]:
                if q["msg_id"] not in seen:
                    seen.add(q["msg_id"])
                    posts.append(q)
        alarms, unknowns, notes = judge(p, run, posts, keys)
        alarms, done = handled(rpc, a.gate, alarms)
        d = words(call(rpc, a.gate, SEL_DISPUTE))
        disputed = ""
        if int(d[0], 16):
            kind = {4: "a fork alarm", 3: "a conflicting checkpoint"}.get(int(d[3], 16), f"kind {int(d[3], 16)}")
            disputed = (f"a DISPUTE is open ({kind}, opened at {int(d[0], 16)}, LEZ {int(d[1], 16)}): finalize reverts "
                        f"Disputed until it is resolved")
        gaps, read = coverage(docs, posts, p["startParent"], now)
        unknowns += gaps
    except Exception as e:  # noqa: BLE001: anything unexpected is an ERROR (2), never read as an ALARM (1) or OK
        print(f"ERROR: {type(e).__name__}: {e}", file=sys.stderr)
        return 2
    gone = [f"already handled: {x['what']}: {x['why']}" for x in done]
    head = f"pending update to LEZ {p['blockId']} (submit {tx}), run of {len(run)} posts; {when}"
    if alarms:
        print(f"ALARM: {head}")
        print(f"  {read}")
        if disputed:
            print(f"  {disputed}")
        os.makedirs(out, exist_ok=True)
        for x in alarms:
            print(f"  ALARM {x['what']}")
            if x["post"] is not None:
                path = os.path.join(out, f"evidence-{x['at']}-{bare(x['post']['msg_id'])[:16]}.json")
                with open(path, "w") as f:
                    json.dump(evidence(x["post"], era), f, indent=1)
                print(f"    evidence {path}: prove it with the aux guest (the owner's run), then "
                      f"contest(<its journal>, <its seal>, <the run above>, {x['at']}) from any account, in time")
        for u in unknowns:
            print(f"  also INCOMPLETE: {u}")
        for g in gone:
            print(f"  {g}")
        return 1
    if unknowns:
        print(f"INCOMPLETE: {head}")
        print(f"  {read}")
        if disputed:
            print(f"  {disputed}")
        for u in unknowns:
            print(f"  {u}")
        for g in gone:
            print(f"  {g}")
        return 3
    print(f"OK: {head}" if not disputed else f"OK, but {disputed}: {head}")
    if gone:
        print(f"  every run post is the L1's post at its parent; other committee posts at some, all already contested "
              f"({len(posts)} posts read):")
        for g in gone:
            print(f"    {g}")
    else:
        print(f"  every run post is the L1's post at its parent; no other committee post at any of them ({len(posts)} posts read)")
    print(f"  {read}")
    for n in notes:
        print(f"  {n}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
