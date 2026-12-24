# SPDX-License-Identifier: MIT OR Apache-2.0
"""Writes agreement.json: what deploy/l1sig-watch.py (the check) and deploy/l1sig-watchd.py (the tick) answer in
every case of their offline tests that the operator module's outbound_watch can express, on the same fakes
(deploy/test_l1sig_watch.py's FakeRpc and FakeNode, deploy/test_l1sig_watchd.py's Gate) and the same REAL posts
(deploy/testdata/l1sig-watch/posts-24740-24781.json). The Rust table test (src/outbound/agreement.rs) replays each
case on the module's code with stand-ins built from what is recorded here, and must get the same exit code, level,
lines, evidence bytes, anchors and calls.

  python3 -I -B modules/lez_bridge_operator/rust-lib/testdata/outbound_watch/make-agreement.py

Offline, stdlib only; it changes nothing outside a temporary folder and this file's agreement.json. The times are
pinned (the tests' own `now` where they pin one, a fixed one where they read the clock), and so is the time a node
read stamps (l1sig-watch.py's read_node stamps the wall clock at the read's start, which is the tick's `now` in
production)."""
import importlib.util
import io
import json
import os
import shutil
import sys
import tempfile
import time
from contextlib import redirect_stderr, redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.normpath(os.path.join(HERE, "..", "..", "..", "..", ".."))
DEPLOY = os.path.join(REPO, "deploy")
sys.dont_write_bytecode = True


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, os.path.join(DEPLOY, file))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


DT = load("test_l1sig_watchd", "test_l1sig_watchd.py")  # loads l1sig-watchd.py, its l1sig-watch.py and the watch tests
D, T, M = DT.D, DT.T, DT.M
DOC, BY_ID, KEYS, READ, GATE = T.DOC, T.BY_ID, T.KEYS, T.READ, T.GATE
BY_MSG = {p["msg_id"]: p for p in DOC["posts"]}


_t = time


class Clock:
    """l1sig-watch.py's `time`, pinned: read_node stamps `at` from it."""
    strptime = staticmethod(_t.strptime)

    def __init__(self):
        self.now = 0

    def time(self):
        return self.now

    def gmtime(self, t=None):
        return _t.gmtime(self.now if t is None else t)

    def strftime(self, fmt, t=None):
        return _t.strftime(fmt, _t.gmtime(self.now) if t is None else t)

    def sleep(self, s):
        pass


CLK = Clock()
M.time = CLK


def word(n):
    return "%064x" % n


BLOBS = {}


def blob(v):
    """Long answers (the submit calldata, pending(), committeeKeys()) once, in `blobs`, by id."""
    for k, x in BLOBS.items():
        if x == v:
            return k
    k = f"b{len(BLOBS)}"
    BLOBS[k] = v
    return k


def gate_record(rpc):
    """What the Rust stand-in needs to answer as this FakeRpc (or watchd Gate) does."""
    def ask(sel):
        return rpc("eth_call", [{"to": GATE, "data": "0x" + sel}, "latest"])
    saved = list(rpc.calls)
    g = getattr(rpc, "broken", False)
    rec = {"gate": GATE, "broken": bool(g)}
    if not g:
        for k, sel in [("pending", M.SEL_PENDING), ("window", M.SEL_CONTEST_WINDOW), ("keys", M.SEL_KEYS),
                       ("channel", M.SEL_CHANNEL), ("era", M.SEL_ERA), ("epoch", M.SEL_EPOCH),
                       ("dispute", M.SEL_DISPUTE)]:
            rec[k] = ask(sel)
        rec["pending"], rec["keys"] = blob(rec["pending"]), blob(rec["keys"])
        for k, sel in [("tip", D.SEL_TIP), ("halted", D.SEL_HALTED)]:
            rec[k] = ask(sel) if isinstance(rpc, DT.Gate) else None
        rec["empty"] = sorted(rpc.empty)
        rec["ejected"] = sorted(rpc.ejected)
        rec["alarm_epoch"] = {k: v for k, v in sorted(rpc.alarm_epoch.items())}
        rec["log_digest"] = M.bare(rpc.digest)
        rec["no_logs"] = bool(getattr(rpc, "no_logs", False))
        rec["tx_input"] = blob(rpc("eth_getTransactionByHash", ["0x" + "7e" * 32])["input"])
    rpc.calls[:] = saved
    return rec


def counts(calls):
    out = {}
    for c in calls:
        if c != "eth_blockNumber":  # the module reads its finality block once per check instead
            out[c] = out.get(c, 0) + 1
    return out


def squeeze(doc):
    """A posts document, its posts by MsgId where they are the fixture's own ("fixture": all of them, in order;
    {"fixture_then": [...]}: all of them, then these)."""
    posts = [p["msg_id"] if BY_MSG.get(p["msg_id"]) == p else p for p in doc.get("posts", [])]
    every = [p["msg_id"] for p in DOC["posts"]]
    if posts == every:
        posts = "fixture"
    elif posts[:len(every)] == every:
        posts = {"fixture_then": posts[len(every):]}
    out = {k: doc[k] for k in ("channel", "era", "read", "gets", "unreachable") if k in doc}
    out["posts"] = posts
    return out


def norm(s, *dirs):
    for d, tag in dirs:
        s = s.replace(d, tag)
    return s


def write_doc(d, name, doc):
    path = os.path.join(d, name)
    with open(path, "w") as f:
        json.dump(doc, f)
    return path


CASES = []


def check_case(name, rpc, now, docs=None, node=None, slots=None, submit_tx=None):
    tmp = tempfile.mkdtemp(prefix="agree-check-")
    try:
        out, ind = os.path.join(tmp, "out"), os.path.join(tmp, "in")
        os.makedirs(ind)
        record = gate_record(rpc)
        argv = ["--rpc", "http://fake", "--gate", GATE, "--out", out]
        if submit_tx:
            argv += ["--submit-tx", submit_tx]
        if docs is not None:
            for i, d in enumerate(docs):
                argv += ["--posts", write_doc(ind, f"posts-{i}.json", d)]
            source = {"kind": "posts", "docs": [squeeze(d) for d in docs]}
        else:
            M.node_get, M.collect = node.get, node.collect
            argv += ["--node", "http://node"] + [x for s in slots for x in ("--slots", s)]
            source = {"kind": "node", "cut": node.cut, "drop": list(node.drop) if node.drop else None,
                      "slots": [[int(x) for x in s.split(":")] for s in slots]}
        CLK.now = now
        o, e = io.StringIO(), io.StringIO()
        with redirect_stdout(o), redirect_stderr(e):
            rc = M.main(argv, rpc=rpc, now=now)
        text = (o.getvalue() + e.getvalue()).strip()
        ev = {}
        if os.path.isdir(out):
            for f in sorted(os.listdir(out)):
                if f.startswith("evidence-"):
                    with open(os.path.join(out, f)) as fh:
                        ev[f] = fh.read()
        CASES.append({"name": name, "kind": "check", "now": now, "gate": record, "source": source,
                      "submit_tx": submit_tx, "lookback": 9000,
                      "expect": {"rc": rc, "text": norm(text, (out, "<OUT>")), "evidence": ev,
                                 "calls": counts(rpc.calls)}})
    finally:
        shutil.rmtree(tmp)


def fork_posts(tag=5, signer=None, of=24746, extra=()):
    posts = [dict(p) for p in DOC["posts"]]
    p = BY_ID[of]
    other = signer or next(k for k in KEYS if k != p["signer"])
    posts.append(T.twin(p, other, tag))
    return posts + list(extra), other


def docs_with(posts, now, read=None, **kw):
    return [dict(DOC, posts=posts, read=read if read is not None else dict(READ, at=T.iso(now - 600)), **kw)]


def check_cases():
    run, p = T.run_and_pending(24741)
    now = p["acceptedAt"] + 3600
    base = docs_with(DOC["posts"], now)
    FR = T.FakeRpc
    check_case("ok_finds_the_submit_through_its_log", FR(p, run), now, base)
    check_case("the_plain_collect_file_alone_is_incomplete", FR(p, run), now, [DOC])
    posts, other = fork_posts()
    check_case("alarm_writes_evidence", FR(p, run), now, docs_with(posts, now))
    check_case("a_conflict_whose_key_is_ejected_is_handled", FR(p, run, ejected=[other]), now, docs_with(posts, now))
    check_case("a_fork_alarm_already_raised_this_epoch_is_handled_and_a_dispute_is_said",
               FR(p, run, alarm_epoch={M.bare(other): p["epoch"] + 1}, dispute=(1_766_003_600, 24750, "aa" * 32, 4)),
               now, docs_with(posts, now))
    check_case("an_earlier_epochs_alarm_is_an_alarm", FR(p, run, alarm_epoch={M.bare(other): p["epoch"]}), now,
               docs_with(posts, now))
    check_case("a_submit_whose_run_is_not_the_pending_one_is_an_error", FR(dict(p, runHash="33" * 32), run), now, base)
    check_case("an_unexpected_error_is_exit_2", FR(p, run, empty=(M.SEL_CHANNEL,)), now, base)
    check_case("no_pending_update", FR(dict(p, acceptedAt=0), run), now, base)
    late = p["acceptedAt"] + 86_400 + 600
    check_case("a_closed_window", FR(p, run), late, docs_with(DOC["posts"], late))
    check_case("no_matching_log_is_an_error", FR(p, run, digest_in_log="ee" * 32), now, base)
    q = BY_ID[24751]
    posts2, _ = fork_posts(tag=2, signer=q["signer"], of=24751)
    check_case("a_second_post_by_the_counted_signer_is_a_double_post", FR(p, run), now, docs_with(posts2, now))
    posts3, _ = fork_posts(tag=3, of=24741)
    check_case("the_start_parent_is_watched_too", FR(p, run), now, docs_with(posts3, now))
    posts4, _ = fork_posts(tag=4, signer="ee" * 32, of=24760)
    check_case("a_post_by_a_non_member_is_ignored", FR(p, run), now, docs_with(posts4, now))
    check_case("an_anchor_the_l1_does_not_carry_is_an_alarm", FR(dict(p, blockHash="ab" * 32), run), now, base)
    run2 = list(run)
    e, m = run2[10]
    run2[10] = ((e & ~0xFFFF) | ((e & 0xFFFF) + 1) % len(KEYS), m)
    check_case("a_counted_entry_with_the_wrong_key_is_an_alarm", FR(dict(p, runHash=M.run_hash(run2)), run2), now, base)
    gone = [x for x in DOC["posts"] if x["lez_block_id"] != 24770]
    check_case("a_run_post_not_read_is_incomplete", FR(p, run), now, docs_with(gone, now))
    gone = [x for x in DOC["posts"] if x["lez_block_id"] != 24760]
    check_case("a_break_in_the_posts_read_is_incomplete", FR(p, run), now, docs_with(gone, now))
    check_case("a_block_the_node_did_not_serve_is_incomplete", FR(p, run), now,
               docs_with(DOC["posts"], now, unreachable=[{"id": "ab" * 32, "error": "HTTP Error 404"}]))
    check_case("an_old_read_above_the_lib_is_stale", FR(p, run), now,
               docs_with(DOC["posts"], now, read=dict(READ, at=T.iso(now - 600 - 3 * 3600))))
    check_case("a_read_time_that_is_not_a_time_is_stale", FR(p, run), now,
               docs_with(DOC["posts"], now, read=dict(READ, at="rehearsal")))
    early = dict(DOC, read=dict(READ, at=T.iso(now - 600), final=[[6258500, 6260000]]))
    check_case("a_gap_below_the_lib_is_incomplete", FR(p, run), now, [early])
    later = {"channel": DOC["channel"], "era": DOC["era"], "posts": [], "read": {"final": [[6260001, 6261700]]}}
    check_case("a_second_file_fills_the_gap", FR(p, run), now, [early, later])
    top = {"channel": DOC["channel"], "era": DOC["era"], "posts": DOC["posts"],
           "read": dict(READ, at=T.iso(now - 600), lib_slot=6_258_000, final=[])}
    check_case("a_start_post_above_the_lib_needs_no_final_slots", FR(p, run), now, [top])
    rpc = FR(p, run)
    check_case("a_given_submit_needs_no_log_search", rpc, now, base, submit_tx="0x" + "7e" * 32)
    check_case("an_alarm_while_a_dispute_is_open", FR(p, run, dispute=(1_766_003_000, 24750, "aa" * 32, 3)), now,
               docs_with(posts, now))
    gone = [x for x in DOC["posts"] if x["lez_block_id"] != 24770]
    check_case("incomplete_while_a_dispute_is_open", FR(p, run, dispute=(1_766_003_000, 24750, "aa" * 32, 7)), now,
               docs_with(gone, now))
    check_case("node_reads_every_block_to_the_lib_and_is_ok", FR(p, run), now, node=T.FakeNode(),
               slots=["6258000:6258999"])
    check_case("node_a_header_list_cut_short_is_an_error", FR(p, run), now, node=T.FakeNode(cut_headers=True),
               slots=["6258000:6258999"])
    check_case("node_a_slot_answer_cut_short_is_incomplete", FR(p, run), now,
               node=T.FakeNode(drop_slots=(6259000, 6259500)), slots=["6258000:6258999"])


class Spy:
    """FakeNode with its collects recorded (the windows a tick read)."""
    def __init__(self, node):
        self.node, self.slots = node, []

    def get(self, *a, **k):
        return self.node.get(*a, **k)

    def collect(self, nd, ch, era, extra, path):
        if extra[0] == "--slots":
            self.slots.append([int(x) for x in extra[1].split(":")])
        return self.node.collect(nd, ch, era, extra, path)


def watch_case(name, steps):
    tmp = tempfile.mkdtemp(prefix="agree-watch-")
    w = os.path.join(tmp, "W")
    out = []
    try:
        for s in steps:
            if "set_start" in s:
                msg, slot = s["set_start"]
                with redirect_stdout(io.StringIO()):
                    D.main(["set-start", "--dir", w, "--msg", msg, "--slot", str(slot)])
                out.append({"set_start": {"msg": msg, "slot": slot}})
                continue
            rpc, now = s["rpc"], s["now"]
            record = gate_record(rpc)
            prev = D.load_state(w).get("level", "ok") if os.path.isdir(w) else "ok"
            argv = ["tick", "--dir", w, "--rpc", "http://fake", "--gate", GATE]
            spy = None
            if "posts" in s:
                ind = os.path.join(tmp, "in")
                os.makedirs(ind, exist_ok=True)
                argv += ["--posts", write_doc(ind, "posts.json", s["posts"][0])]
                source = {"kind": "posts", "docs": [squeeze(d) for d in s["posts"]]}
            else:
                node = s.get("node") or T.FakeNode()
                spy = Spy(node)
                M.node_get, M.collect = spy.get, spy.collect
                argv += ["--node", "http://node"]
                source = {"kind": "node", "cut": node.cut, "drop": list(node.drop) if node.drop else None}
            if s.get("start_slot") is not None:
                argv += ["--start-slot", str(s["start_slot"])]
            CLK.now = now
            o, e = io.StringIO(), io.StringIO()
            with redirect_stdout(o), redirect_stderr(e):
                rc = D.main(argv, rpc=rpc, now=now)
            with open(os.path.join(w, "status.json")) as f:
                status = json.load(f)
            st = D.load_state(w)
            level = status["level"]
            dig = st["digests"].get(M.bare(status.get("digest", "")), {}) if status.get("digest") else {}
            parent = os.path.join(w, "runs", M.bare(status.get("digest", ""))[:16]) if status.get("digest") else None
            runs = len(os.listdir(parent)) if parent and os.path.isdir(parent) else 0
            status = json.loads(norm(json.dumps(status), (w, "<W>")))
            out.append({"tick": {
                "now": now, "gate": record, "source": source, "start_slot": s.get("start_slot"),
                "expect": {"rc": rc, "level": level, "line": status["line"], "status": status,
                           "alert": level == "page" or level != prev, "anchors": st["anchors"],
                           "calls": counts(rpc.calls), "submit_tx": dig.get("submit_tx"), "runs": runs,
                           "slots": spy.slots if spy else [], "node_read": bool(spy and spy.node.block_ids)}}})
    finally:
        shutil.rmtree(tmp)
    CASES.append({"name": name, "kind": "watch", "steps": out})


def watch_cases():
    G = DT.Gate
    NOW = 1_797_818_400  # 2026-12-21T02:00:00Z
    run, p0 = T.run_and_pending(24741)
    p = dict(p0, acceptedAt=NOW - 3600)  # 23 h of the window left
    idle = dict(p0, acceptedAt=0)
    start = BY_ID[24740]["l1_slot"]
    ss = {"set_start": (p["startParent"], start)}
    watch_case("no_pending_update_reads_five_calls_and_is_ok", [{"rpc": G(idle, run), "now": NOW}])
    watch_case("no_update_for_the_stale_hours_is_a_warning", [
        {"rpc": G(idle, run), "now": NOW - 40 * 3600}, {"rpc": G(idle, run), "now": NOW},
        {"rpc": G(idle, run, tip=24800), "now": NOW}])
    watch_case("a_gate_that_cannot_be_read_pages", [{"rpc": G(idle, run, broken=True), "now": NOW}])
    watch_case("a_halted_gate_pages", [{"rpc": G(idle, run, halted=1), "now": NOW}])
    watch_case("an_unknown_start_slot_pages_and_reads_nothing", [{"rpc": G(p, run), "now": NOW}])
    anchor = BY_ID[24750]
    nxt = dict(p, startParent=anchor["msg_id"], journalDigest="d2" * 32)
    watch_case("ok_records_the_anchor_slot_and_the_next_update_starts_there", [
        ss, {"rpc": G(p, run), "now": NOW}, {"rpc": G(nxt, run), "now": NOW + 60}])
    late = dict(p, acceptedAt=NOW - 20 * 3600)
    drop = (6259000, 6259500)
    watch_case("incomplete_early_warns_and_late_pages", [
        ss, {"rpc": G(p, run), "now": NOW, "node": T.FakeNode(drop_slots=drop)},
        {"rpc": G(late, run), "now": NOW, "node": T.FakeNode(drop_slots=drop)}])
    watch_case("a_check_error_pages", [ss, {"rpc": G(p, run), "now": NOW, "node": T.FakeNode(cut_headers=True)}])
    closed = dict(p, acceptedAt=NOW - 86_400 - 60)
    watch_case("window_closed_after_ok_warns_finalize_and_without_ok_pages", [
        ss, {"rpc": G(closed, run), "now": NOW}, {"rpc": G(closed, run), "now": NOW, "node": T.FakeNode(drop_slots=drop)}])
    d = (NOW - 60, 24750, "00" * 32, 4)
    watch_case("an_open_dispute_pages_even_when_ok", [ss, {"rpc": G(p, run, dispute=d), "now": NOW}])
    watch_case("a_dispute_pages_whatever_the_check_says", [
        ss, {"rpc": G(p, run, dispute=d), "now": NOW, "node": T.FakeNode(drop_slots=drop)},
        {"rpc": G(idle, run, dispute=d), "now": NOW}])
    watch_case("the_submit_is_found_once_and_kept", [
        ss, {"rpc": G(p, run), "now": NOW}, {"rpc": G(p, run, no_logs=True), "now": NOW + 60}])
    q = BY_ID[24746]
    other = next(k for k in KEYS if k != q["signer"])
    posts = dict(DOC, posts=DOC["posts"] + [T.twin(q, other, 1)], read=dict(READ, at=T.iso(NOW - 600)))
    watch_case("a_conflicting_post_pages_with_its_evidence", [{"rpc": G(p, run), "now": NOW, "posts": [posts]}])
    watch_case("old_runs_are_pruned", [ss] + [{"rpc": G(p, run), "now": NOW + k} for k in range(6)])
    watch_case("alerts_on_a_page_and_on_a_change_only", [
        {"rpc": G(idle, run), "now": NOW}, {"rpc": G(idle, run), "now": NOW},
        {"rpc": G(idle, run, halted=1), "now": NOW}, {"rpc": G(idle, run, halted=1), "now": NOW},
        {"rpc": G(idle, run), "now": NOW}])
    watch_case("a_start_slot_given_instead_of_set_start", [{"rpc": G(p, run), "now": NOW, "start_slot": start}])


def main():
    saved = M.node_get, M.collect
    try:
        check_cases()
        watch_cases()
    finally:
        M.node_get, M.collect = saved
    doc = {"what": "deploy/l1sig-watch.py and deploy/l1sig-watchd.py on their tests' fakes: the cases the operator "
                   "module's outbound_watch replays (src/outbound/agreement.rs). Written by make-agreement.py; do not edit.",
           "posts_fixture": "deploy/testdata/l1sig-watch/posts-24740-24781.json",
           "blobs": BLOBS, "cases": CASES}
    path = os.path.join(HERE, "agreement.json")
    with open(path, "w") as f:
        json.dump(doc, f, indent=1)
        f.write("\n")
    print(f"{path}: {len(CASES)} cases")


if __name__ == "__main__":
    main()
