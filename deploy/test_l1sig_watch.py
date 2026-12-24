# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline tests of deploy/l1sig-watch.py: `python3 -I -B deploy/test_l1sig_watch.py`.

testdata/l1sig-watch/posts-24740-24781.json is REAL: the public Logos testnet's channel 0404..04, LEZ 24740-24781
(it crosses the 0x14 post at 24746), collected read-only through l1sig-fetch-041.py on 2026-12-21. The pending
update and its run are built here as the gate would hold them for the run l1sig-update-prep.py picks there
(anchor 24750, signed 24751, 24752, 24766, 24781); the conflicting posts are SYNTHETIC copies with another MsgId.
The file read its final slots 6258500..6261700; the `read` records added here (a read of every block above a LIB
at 6261700) are SYNTHETIC. The gate's answers come from a fake RPC: no network."""
import calendar
import importlib.util
import io
import json
import os
import shutil
import tempfile
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("l1sig_watch", os.path.join(HERE, "l1sig-watch.py"))
M = importlib.util.module_from_spec(spec)
spec.loader.exec_module(M)
POSTS_FILE = os.path.join(HERE, "testdata", "l1sig-watch", "posts-24740-24781.json")
with open(POSTS_FILE) as _f:
    DOC = json.load(_f)
KEYS = DOC["committee"]["keys"]
BY_ID = {p["lez_block_id"]: p for p in DOC["posts"]}
SIGNED = (24751, 24752, 24766, 24781)
GATE = "0x" + "9a" * 20


READ = {"recent": "all", "tip_slot": 6_290_000, "lib_slot": 6_261_700, "blocks": 900, "at": "2026-12-21T00:00:00Z"}
NOW = calendar.timegm(time.strptime(READ["at"], "%Y-%m-%dT%H:%M:%SZ")) + 600


def iso(t):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))


def run_and_pending(first=24740):
    run = []
    for b in range(first, 24782):
        p = BY_ID[b]
        entry = (M.COUNTED | KEYS.index(p["signer"])) if b in SIGNED else 0xFFFF
        run.append((entry, p["msg_id"]))
    a = BY_ID[24750]
    pending = {"journalDigest": "d1" * 32, "prevState": "01" * 32, "newState": "02" * 32, "anchorMsgId": a["msg_id"],
               "blockHash": a["lez_block_hash"], "epoch": 0, "blockId": 24750, "acceptedAt": 1_766_000_000,
               "signers": 0b11101, "runHash": M.run_hash(run), "committee": "44" * 32,
               "startParent": BY_ID[first]["parent"], "newEra": DOC["era"], "eraChange": 0}
    return run, pending


def twin(post, signer, tag):
    return dict(post, msg_id="%064x" % (0xF00D0000 + tag), signer=signer)


class Judge(unittest.TestCase):
    def setUp(self):
        self.run, self.pending = run_and_pending()
        self.posts = [dict(p) for p in DOC["posts"]]

    def test_the_real_run_is_ok(self):
        alarms, unknowns, notes = M.judge(self.pending, self.run, self.posts, KEYS)
        self.assertEqual((alarms, unknowns), ([], []))
        self.assertIn("anchor LEZ 24750", notes[0])

    def test_another_committee_post_at_a_run_parent_is_a_fork_alarm(self):
        p = BY_ID[24746]  # the 0x14 post; its parent is 24745's MsgId: run position 6
        other = next(k for k in KEYS if k != p["signer"])
        alarms, _, _ = M.judge(self.pending, self.run, self.posts + [twin(p, other, 1)], KEYS)
        self.assertEqual(len(alarms), 1)
        self.assertEqual(alarms[0]["at"], 6)
        self.assertIn("a fork", alarms[0]["what"])

    def test_a_second_post_by_the_counted_signer_is_a_double_post(self):
        p = BY_ID[24751]  # counted; its parent is the anchor's MsgId: position 11
        alarms, _, _ = M.judge(self.pending, self.run, self.posts + [twin(p, p["signer"], 2)], KEYS)
        self.assertEqual([(x["at"], "double post" in x["what"]) for x in alarms], [(11, True)])

    def test_the_start_parent_is_watched_too(self):
        p = BY_ID[24740]
        other = next(k for k in KEYS if k != p["signer"])
        alarms, _, _ = M.judge(self.pending, self.run, self.posts + [twin(p, other, 3)], KEYS)
        self.assertEqual([x["at"] for x in alarms], [0])

    def test_a_post_by_a_non_member_is_ignored(self):
        alarms, unknowns, _ = M.judge(self.pending, self.run, self.posts + [twin(BY_ID[24760], "ee" * 32, 4)], KEYS)
        self.assertEqual((alarms, unknowns), ([], []))

    def test_an_anchor_the_l1_does_not_carry_is_an_alarm(self):
        self.pending["blockHash"] = "ab" * 32
        alarms, _, _ = M.judge(self.pending, self.run, self.posts, KEYS)
        self.assertEqual(len(alarms), 1)
        self.assertIn("the gate holds LEZ 24750", alarms[0]["what"])

    def test_a_counted_entry_with_the_wrong_key_is_an_alarm(self):
        e, m = self.run[11]
        self.run[11] = ((e & ~0xFFFF) | ((e & 0xFFFF) + 1) % len(KEYS), m)
        alarms, _, _ = M.judge(self.pending, self.run, self.posts, KEYS)
        self.assertTrue(any("counted for key index" in x["what"] for x in alarms))

    def test_a_run_post_or_anchor_not_read_is_incomplete(self):
        posts = [p for p in self.posts if p["lez_block_id"] != 24770]
        alarms, unknowns, _ = M.judge(self.pending, self.run, posts, KEYS)
        self.assertEqual(alarms, [])
        self.assertEqual(len(unknowns), 1)
        self.assertIn("run post 30", unknowns[0])


def enc_bytes(b):
    n = len(b)
    return "%064x" % n + b.hex() + "00" * ((32 - n % 32) % 32)


def submit_calldata(journal, seal, run):
    j, s = enc_bytes(journal), enc_bytes(seal)
    head = 3 * 32
    oj, os_, orun = head, head + len(j) // 2, head + len(j) // 2 + len(s) // 2
    arr = "%064x" % len(run) + "".join("%064x" % e + M.bare(m) for e, m in run)
    return "0x" + M.SEL_SUBMIT + "%064x" % oj + "%064x" % os_ + "%064x" % orun + j + s + arr


class Coverage(unittest.TestCase):
    """The run starts at 24741: its start parent post, 24740 (slot 6258563), is in the file."""

    def setUp(self):
        self.start = BY_ID[24740]["msg_id"]
        self.posts = DOC["posts"]

    def test_final_slots_to_the_lib_and_every_block_above_it_cover_the_window(self):
        problems, summary = M.coverage([dict(DOC, read=READ)], self.posts, self.start, NOW)
        self.assertEqual(problems, [])
        self.assertIn("final slots read: 6258500..6261700", summary)
        self.assertIn("900 blocks) to the tip (slot 6290000)", summary)
        self.assertIn("posts chain from the start parent post to the newest read (LEZ 24781", summary)

    def test_a_break_in_the_posts_read_is_named(self):
        posts = [p for p in self.posts if p["lez_block_id"] != 24760]
        problems, summary = M.coverage([dict(DOC, read=READ)], posts, self.start, NOW)
        self.assertEqual(len(problems), 1)
        self.assertIn("the posts read break: LEZ 24761", problems[0])
        self.assertNotIn("posts chain from", summary)

    def test_a_block_the_node_did_not_serve_is_named(self):
        doc = dict(DOC, read=READ, unreachable=[{"id": "ab" * 32, "error": "HTTP Error 404"}])
        problems, summary = M.coverage([doc], self.posts, self.start, NOW)
        self.assertEqual(problems, ["1 block(s) the node did not serve (first 0xabababababababab…): read again"])
        self.assertNotIn("every block", summary)
        self.assertIn("the blocks it got above the LIB", summary)

    def test_an_old_read_above_the_lib_is_stale(self):
        problems, _ = M.coverage([dict(DOC, read=READ)], self.posts, self.start, NOW + 3 * 3600)
        self.assertEqual(len(problems), 1)
        self.assertIn("190 min ago (more than 120)", problems[0])
        problems, _ = M.coverage([dict(DOC, read=dict(READ, at="rehearsal"))], self.posts, self.start, NOW)
        self.assertIn("? min ago", problems[0])

    def test_a_plain_collect_file_misses_the_blocks_above_the_lib(self):
        problems, summary = M.coverage([DOC], self.posts, self.start, NOW)
        self.assertIn("final slots read: 6258500..6261700", summary)
        self.assertEqual(len(problems), 1)
        self.assertIn("above the LIB", problems[0])

    def test_a_gap_below_the_lib_is_named(self):
        early = dict(DOC, read=dict(READ, final=[[6258500, 6260000]]))
        problems, _ = M.coverage([early], self.posts, self.start, NOW)
        self.assertEqual(problems, ["final slots 6260001..6261700 were not read (from the start parent post at slot "
                                    "6258563 to the LIB): add --slots 6260001:6261700"])
        later = {"channel": DOC["channel"], "era": DOC["era"], "posts": [], "read": {"final": [[6260001, 6261700]]}}
        self.assertEqual(M.coverage([early, later], self.posts, self.start, NOW)[0], [])

    def test_the_start_parent_post_must_be_read(self):
        problems, _ = M.coverage([dict(DOC, read=READ)], self.posts, BY_ID[24740]["parent"], NOW)
        self.assertEqual(len(problems), 1)
        self.assertIn("start parent post", problems[0])

    def test_a_start_post_above_the_lib_needs_no_final_slots(self):
        top = {"channel": DOC["channel"], "era": DOC["era"], "posts": self.posts,
               "read": dict(READ, lib_slot=6_258_000, final=[])}
        self.assertEqual(M.coverage([top], self.posts, self.start, NOW)[0], [])


class NodeRead(unittest.TestCase):
    """The node's header list comes in pages of at most 512, each from its `from`, both ends included (seen on a node
    of the public testnet, 2026-12-21): a fake with 1,100 ids."""

    def pages(self, ids, cap=512, stop=None):
        def get(path):
            q = dict(x.split("=") for x in path.split("?")[1].split("&"))
            i, j = ids.index(q["from"]), ids.index(q["to"])
            page = ids[i:min(j + 1, i + cap)]
            return page[:stop] if stop and q["from"] != ids[0] else page
        return get

    def test_paged_down_to_the_lib(self):
        ids = ["%064x" % n for n in range(1100)]
        self.assertEqual(M.headers_to_lib(self.pages(ids), ids[0], ids[-1]), ids)
        self.assertEqual(M.headers_to_lib(self.pages(ids), ids[0], ids[100]), ids[:101])

    def test_a_list_that_stops_before_the_lib_is_an_error(self):
        ids = ["%064x" % n for n in range(1100)]
        with self.assertRaisesRegex(RuntimeError, "stops at"):
            M.headers_to_lib(self.pages(ids, stop=1), ids[0], ids[-1])

    def test_windows_are_cut_and_reach_the_lib(self):
        self.assertEqual(M.windows_to(["100:25099"], 40_000),
                         [(100, 10099), (10100, 20099), (20100, 25099), (25100, 35099), (35100, 40000)])
        self.assertEqual(M.windows_to(["5:9"], 7), [(5, 9)])


class FakeNode:
    """`main --node` without a network: node_get answers /cryptarchia/info and the paged header list, collect writes
    the test posts a real read would find (by block id above the LIB, by slot below it). The LIB is at slot 6260000:
    posts 24740..24761 are final, the rest above it. `cut_headers` stops the header list after its first page;
    `drop_slots` leaves out the final posts in that slot range, as a node answer cut short would."""
    LIB = 6_260_000

    def __init__(self, cut_headers=False, drop_slots=None):
        self.cut, self.drop, self.block_ids = cut_headers, drop_slots, None
        above = sorted((p for p in DOC["posts"] if p["l1_slot"] > self.LIB), key=lambda p: -p["l1_slot"])
        ids = [f"{n:064x}" for n in range(1, 1100)]
        for k, q in enumerate(above):  # the posts' L1 blocks among the filler, tip first
            ids[k * 40] = q["l1_block_id"]
        self.ids = ids + ["ee" * 32]   # ... down to the LIB

    def get(self, node, path, timeout=120):
        if path == "/cryptarchia/info":
            return {"cryptarchia_info": {"tip": self.ids[0], "lib": self.ids[-1], "slot": 6_262_000,
                                         "lib_slot": self.LIB}}
        q = dict(x.split("=") for x in path.split("?")[1].split("&"))
        i = self.ids.index(q["from"])
        if self.cut and i > 0:
            return [q["from"]]
        return self.ids[i:min(self.ids.index(q["to"]) + 1, i + 512)]

    def collect(self, node, channel, era, extra, path):
        if extra[0] == "--block-ids":
            self.block_ids = extra[1].split(",")
            posts = [dict(p, l1_final_when_read=False) for p in DOC["posts"] if p["l1_block_id"] in self.block_ids]
        else:
            lo, hi = (int(x) for x in extra[1].split(":"))
            posts = [dict(p, l1_final_when_read=True) for p in DOC["posts"] if lo <= p["l1_slot"] <= hi
                     and not (self.drop and self.drop[0] <= p["l1_slot"] <= self.drop[1])]
        with open(path, "w") as f:
            json.dump(dict(DOC, posts=posts, gets=[]), f)


class MainNode(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.mkdtemp(prefix="l1sig-watch-node-")
        self.run, self.pending = run_and_pending(24741)
        self.saved = M.node_get, M.collect

    def tearDown(self):
        M.node_get, M.collect = self.saved
        shutil.rmtree(self.d)

    def go(self, node):
        M.node_get, M.collect = node.get, node.collect
        o, e = io.StringIO(), io.StringIO()
        with redirect_stdout(o), redirect_stderr(e):
            rc = M.main(["--rpc", "http://fake", "--gate", GATE, "--node", "http://node", "--slots", "6258000:6258999",
                         "--out", self.d], rpc=FakeRpc(self.pending, self.run), now=int(time.time()))
        return rc, o.getvalue(), e.getvalue()

    def test_reads_every_block_to_the_lib_and_is_ok(self):
        node = FakeNode()
        rc, o, e = self.go(node)
        self.assertEqual(rc, 0, o + e)
        self.assertEqual(node.block_ids, node.ids)
        self.assertIn("final slots read: 6258000..6260000; every block above the LIB (slot 6260000, 1100 blocks)", o)

    def test_a_header_list_cut_short_is_an_error_not_ok(self):
        rc, o, e = self.go(FakeNode(cut_headers=True))
        self.assertEqual(rc, 2)
        self.assertIn("the header list stops at", e)

    def test_a_slot_answer_cut_short_is_incomplete(self):
        rc, o, _ = self.go(FakeNode(drop_slots=(6259000, 6259500)))
        self.assertEqual(rc, 3, o)
        self.assertIn("the posts read break", o)
        self.assertNotIn("posts chain from", o)


class Abi(unittest.TestCase):
    def test_submit_run_round_trip(self):
        run, _ = run_and_pending()
        data = submit_calldata(b"\x01" * 333, b"\x02" * 260, run)
        self.assertEqual(M.decode_submit_run(data), [(e, M.bare(m)) for e, m in run])
        with self.assertRaisesRegex(ValueError, "not a submit call"):
            M.decode_submit_run("0xdeadbeef" + data[10:])

    def test_pending_and_keys(self):
        _, p = run_and_pending()
        hexd = "".join(("%064x" % p[k]) if k in M.UINT_FIELDS else M.bare(p[k]) for k in M.PENDING_FIELDS)
        self.assertEqual(M.decode_pending("0x" + hexd), {k: (p[k] if k in M.UINT_FIELDS else M.bare(p[k]))
                                                         for k in M.PENDING_FIELDS})
        arr = "0x" + "%064x" % 32 + "%064x" % len(KEYS) + "".join(KEYS)
        self.assertEqual(M.decode_bytes32_array(arr), KEYS)


class FakeRpc:
    def __init__(self, pending, run, window=86_400, digest_in_log=None, ejected=(), alarm_epoch=None, empty=(),
                 dispute=(0, 0, "00" * 32, 0)):
        self.p, self.run, self.window, self.dispute = pending, run, window, dispute
        self.digest = digest_in_log or pending["journalDigest"]
        self.ejected, self.alarm_epoch, self.empty = {M.bare(k) for k in ejected}, alarm_epoch or {}, empty
        self.calls = []

    def __call__(self, method, params):
        self.calls.append(method)
        if method == "eth_call":
            sel, arg = params[0]["data"][2:10], params[0]["data"][10:]
            if sel in self.empty:
                return "0x"
            if sel == M.SEL_EJECTED:
                return "0x%064x" % (arg in self.ejected)
            if sel == M.SEL_ALARM_EPOCH:
                return "0x%064x" % self.alarm_epoch.get(arg, 0)
            if sel == M.SEL_EPOCH:
                return "0x%064x" % self.p["epoch"]
            if sel == M.SEL_DISPUTE:
                at, bid, h, kind = self.dispute
                return "0x%064x%064x%s%064x" % (at, bid, h, kind)
            if sel == M.SEL_PENDING:
                return "0x" + "".join(("%064x" % self.p[k]) if k in M.UINT_FIELDS else M.bare(self.p[k])
                                      for k in M.PENDING_FIELDS)
            if sel == M.SEL_CONTEST_WINDOW:
                return "0x%064x" % self.window
            if sel == M.SEL_KEYS:
                return "0x" + "%064x" % 32 + "%064x" % len(KEYS) + "".join(KEYS)
            if sel == M.SEL_CHANNEL:
                return "0x" + M.bare(DOC["channel"])
            if sel == M.SEL_ERA:
                return "0x" + M.bare(DOC["era"])
            raise AssertionError(sel)
        if method == "eth_blockNumber":
            return hex(9_000_000)
        if method == "eth_getLogs":
            lo = int(params[0]["fromBlock"], 16)
            if lo <= 8_998_500 <= int(params[0]["toBlock"], 16):
                return [{"data": "0x" + M.bare(self.digest) + "00" * 160, "transactionHash": "0x" + "7e" * 32}]
            return []
        if method == "eth_getTransactionByHash":
            return {"to": GATE, "input": submit_calldata(b"\x01" * 333, b"\x02" * 260, self.run)}
        raise AssertionError(method)


class Main(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.mkdtemp(prefix="l1sig-watch-test-")
        self.run, self.pending = run_and_pending(24741)

    def tearDown(self):
        shutil.rmtree(self.d)

    def write(self, posts, read=READ, name="posts.json"):
        path = os.path.join(self.d, name)
        with open(path, "w") as f:
            json.dump(dict(DOC, posts=posts, read=read) if read else dict(DOC, posts=posts), f)
        return path

    def go(self, rpc, posts=None, now=None):
        now = now if now is not None else self.pending["acceptedAt"] + 3600
        posts = posts or self.write(DOC["posts"], read=dict(READ, at=iso(now - 600)))
        o, e = io.StringIO(), io.StringIO()
        with redirect_stdout(o), redirect_stderr(e):
            rc = M.main(["--rpc", "http://fake", "--gate", GATE, "--posts", posts, "--out", self.d], rpc=rpc, now=now)
        return rc, o.getvalue(), e.getvalue()

    def test_ok_finds_the_submit_through_its_log(self):
        rpc = FakeRpc(self.pending, self.run)
        rc, o, e = self.go(rpc)
        self.assertEqual(rc, 0, e)
        self.assertTrue(o.startswith("OK: pending update to LEZ 24750"))
        self.assertIn("contest window closes in 23 h 0 min", o)
        self.assertIn("final slots read: 6258500..6261700; every block above the LIB", o)
        self.assertIn("eth_getLogs", rpc.calls)

    def test_the_plain_collect_file_alone_is_incomplete(self):
        rc, o, _ = self.go(FakeRpc(self.pending, self.run), posts=POSTS_FILE)
        self.assertEqual(rc, 3)
        self.assertTrue(o.startswith("INCOMPLETE: pending update to LEZ 24750"))
        self.assertIn("no read of the blocks above the LIB", o)

    def test_alarm_writes_evidence(self):
        posts = [dict(p) for p in DOC["posts"]]
        p = BY_ID[24746]  # run position 5 of the run from 24741
        posts.append(twin(p, next(k for k in KEYS if k != p["signer"]), 5))
        now = self.pending["acceptedAt"] + 3600
        rc, o, _ = self.go(FakeRpc(self.pending, self.run), now=now,
                           posts=self.write(posts, read=dict(READ, at=iso(now - 600)), name="fork.json"))
        self.assertEqual(rc, 1)
        self.assertIn("ALARM at run position 5", o)
        ev = [f for f in os.listdir(self.d) if f.startswith("evidence-5-")]
        self.assertEqual(len(ev), 1)
        with open(os.path.join(self.d, ev[0])) as f:
            w = json.load(f)
        self.assertEqual((w["kind"], w["post"]["tx"]), ("post", p["tx"]))
        self.assertEqual(w["post"]["era"], M.bare(DOC["era"]))

    def fork(self, **kw):
        posts = [dict(p) for p in DOC["posts"]]
        p = BY_ID[24746]  # run position 5 of the run from 24741
        other = next(k for k in KEYS if k != p["signer"])
        posts.append(twin(p, other, 5))
        now = self.pending["acceptedAt"] + 3600
        rc, o, e = self.go(FakeRpc(self.pending, self.run, **{k: (v(other) if callable(v) else v) for k, v in kw.items()}),
                           now=now, posts=self.write(posts, read=dict(READ, at=iso(now - 600)), name="fork.json"))
        return rc, o, e

    def test_a_conflict_the_gate_already_acted_on_is_not_an_alarm(self):
        rc, o, _ = self.fork(ejected=lambda k: [k])
        self.assertEqual(rc, 0, o)
        self.assertIn("all already contested", o)
        self.assertIn("its key is already ejected (contest reverts NotAMember)", o)
        self.assertEqual([f for f in os.listdir(self.d) if f.startswith("evidence-")], [])
        rc, o, _ = self.fork(alarm_epoch=lambda k: {M.bare(k): self.pending["epoch"] + 1},
                             dispute=(1_766_003_600, 24750, "aa" * 32, 4))
        self.assertEqual(rc, 0, o)
        self.assertIn("already raised its fork alarm in this epoch (contest reverts AlarmSpent)", o)
        self.assertTrue(o.startswith("OK, but a DISPUTE is open (a fork alarm, opened at 1766003600, LEZ 24750): "
                                     "finalize reverts Disputed until it is resolved: pending update"), o)
        rc, o, _ = self.fork(alarm_epoch=lambda k: {M.bare(k): self.pending["epoch"]})  # an earlier epoch's alarm
        self.assertEqual(rc, 1, o)

    def test_a_submit_whose_run_is_not_the_pending_one_is_an_error(self):
        other = dict(self.pending, runHash="33" * 32)
        rc, _, e = self.go(FakeRpc(other, self.run))
        self.assertEqual(rc, 2)
        self.assertIn("is not the pending update's (its hash differs from pending().runHash)", e)

    def test_an_unexpected_error_is_exit_2_not_an_alarm(self):
        rc, _, e = self.go(FakeRpc(self.pending, self.run, empty=(M.SEL_CHANNEL,)))
        self.assertEqual(rc, 2)
        self.assertIn("ERROR: IndexError", e)

    def test_no_pending_and_a_closed_window(self):
        idle = dict(self.pending, acceptedAt=0)
        rc, o, _ = self.go(FakeRpc(idle, self.run))
        self.assertEqual((rc, o.strip()), (0, "OK: no pending update"))
        rc, o, _ = self.go(FakeRpc(self.pending, self.run), now=self.pending["acceptedAt"] + 86_400 + 600)
        self.assertEqual(rc, 0)
        self.assertIn("contest window CLOSED 10 min ago", o)

    def test_no_matching_log_is_an_error(self):
        rc, _, e = self.go(FakeRpc(self.pending, self.run, digest_in_log="ee" * 32))
        self.assertEqual(rc, 2)
        self.assertIn("no UpdateAccepted with journal digest", e)


if __name__ == "__main__":
    unittest.main()
