# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline tests of deploy/l1sig-watchd.py: `python3 -I -B deploy/test_l1sig_watchd.py`. The gate is the fake RPC
of test_l1sig_watch.py (plus checkpointTipId() and halted()), the node its fake node, and the posts its REAL
channel posts (testdata/l1sig-watch, see there); launchctl is a fake that loads nothing. No network."""
import importlib.util
import io
import json
import os
import plistlib
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, os.path.join(HERE, file))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


D = load("l1sig_watchd", "l1sig-watchd.py")
T = load("test_l1sig_watch", "test_l1sig_watch.py")
M = D.W  # the l1sig-watch module the daemon runs
T.M = M  # one module: the fakes and the daemon must share its node_get/collect
GATE = T.GATE


class Gate(T.FakeRpc):
    def __init__(self, pending, run, tip=24740, halted=0, broken=False, no_logs=False, **kw):
        super().__init__(pending, run, **kw)
        self.tip, self.halted, self.broken, self.no_logs = tip, halted, broken, no_logs

    def __call__(self, method, params):
        if self.broken:
            raise OSError("connection refused")
        if method == "eth_getLogs" and self.no_logs:  # the submit is older than any log search reaches
            self.calls.append(method)
            return []
        if method == "eth_call":
            sel = params[0]["data"][2:10]
            if sel in (D.SEL_TIP, D.SEL_HALTED):
                self.calls.append(method)
            if sel == D.SEL_TIP:
                return "0x%064x" % self.tip
            if sel == D.SEL_HALTED:
                return "0x%064x" % self.halted
        return super().__call__(method, params)


def idle():
    run, p = T.run_and_pending(24741)
    return dict(p, acceptedAt=0), run


class Base(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.mkdtemp(prefix="l1sig-watchd-")
        self.w = os.path.join(self.d, "W")
        self.saved = M.node_get, M.collect
        self.run, p = T.run_and_pending(24741)
        self.now = int(time.time())
        self.pending = dict(p, acceptedAt=self.now - 3600)       # 23 h of the window left
        self.start = T.BY_ID[24740]["l1_slot"]                     # the start parent post (24741's parent)

    def tearDown(self):
        M.node_get, M.collect = self.saved
        shutil.rmtree(self.d)

    def tick(self, rpc, *extra, node=None, now=None):
        if node is not None:
            M.node_get, M.collect = node.get, node.collect
        src = ["--posts"] + list(extra[1:2]) if extra[:1] == ("--posts",) else ["--node", "http://node"]
        rest = list(extra[2:]) if extra[:1] == ("--posts",) else list(extra)
        o, e = io.StringIO(), io.StringIO()
        with redirect_stdout(o), redirect_stderr(e):
            rc = D.main(["tick", "--dir", self.w, "--rpc", "http://fake", "--gate", GATE] + src + rest,
                        rpc=rpc, now=self.now if now is None else now)
        return rc, o.getvalue() + e.getvalue()

    def status(self):
        with open(os.path.join(self.w, "status.json")) as f:
            return json.load(f)

    def alarm(self):
        with open(os.path.join(self.w, "alarm")) as f:
            return f.read().strip()

    def set_start(self, slot=None):
        with redirect_stdout(io.StringIO()):
            D.main(["set-start", "--dir", self.w, "--msg", self.pending["startParent"],
                    "--slot", str(self.start if slot is None else slot)])


class Idle(Base):
    def test_no_pending_update_reads_five_calls_and_is_ok(self):
        rpc = Gate(*idle())
        rc, o = self.tick(rpc, node=T.FakeNode())
        self.assertEqual((rc, self.alarm()), (0, "ok"), o)
        self.assertEqual(rpc.calls, ["eth_call"] * 5)
        self.assertIn("no pending update; checkpoint tip LEZ 24740", o)

    def test_no_update_for_the_stale_hours_is_a_warning(self):
        rpc = Gate(*idle())
        self.tick(rpc, now=self.now - 40 * 3600)
        rc, o = self.tick(rpc)
        self.assertEqual((rc, self.alarm()), (1, "warn"), o)
        self.assertIn("no update accepted for 40 h", o)
        rpc.tip = 24800  # an update finalized: the clock starts again
        rc, o = self.tick(rpc)
        self.assertEqual(rc, 0, o)

    def test_a_gate_that_cannot_be_read_pages(self):
        rc, o = self.tick(Gate(*idle(), broken=True))
        self.assertEqual((rc, self.alarm()), (2, "page"), o)
        self.assertIn("ERROR reading the gate", o)

    def test_a_halted_gate_pages(self):
        rc, o = self.tick(Gate(*idle(), halted=1))
        self.assertEqual(rc, 2, o)
        self.assertIn("HALTED", o)


class Pending(Base):
    def test_an_unknown_start_slot_pages_and_reads_nothing(self):
        node = T.FakeNode()
        rc, o = self.tick(Gate(self.pending, self.run), node=node)
        self.assertEqual((rc, self.alarm()), (2, "page"), o)
        self.assertIn("set-start", o)
        self.assertIsNone(node.block_ids)

    def test_ok_records_the_anchor_slot_and_the_next_update_starts_there(self):
        self.set_start()
        node = T.FakeNode()
        rc, o = self.tick(Gate(self.pending, self.run), node=node)
        self.assertEqual((rc, self.alarm()), (0, "ok"), o)
        self.assertIn("OK: pending update to LEZ 24750", o)
        s = self.status()
        self.assertEqual((s["check_exit"], s["pending_block"]), (0, 24750))
        with open(os.path.join(self.w, "state.json")) as f:
            st = json.load(f)
        anchor = T.BY_ID[24750]
        self.assertEqual(st["anchors"][M.bare(anchor["msg_id"])], anchor["l1_slot"])
        # the next pending update starts from that anchor post: its windows start at the anchor's slot
        seen = []
        orig = node.collect

        def spy(nd, ch, era, extra, path):
            seen.append(extra)
            return orig(nd, ch, era, extra, path)
        nxt = dict(self.pending, startParent=anchor["msg_id"], journalDigest="d2" * 32)
        M.collect = spy
        self.tick(Gate(nxt, self.run))
        slots = [e[1] for e in seen if e[0] == "--slots"]
        self.assertEqual(slots[0], f"{anchor['l1_slot']}:{anchor['l1_slot']}", slots)

    def test_incomplete_early_warns_and_late_pages(self):
        self.set_start()
        node = T.FakeNode(drop_slots=(6259000, 6259500))
        rc, o = self.tick(Gate(self.pending, self.run), node=node)
        self.assertEqual((rc, self.alarm()), (1, "warn"), o)
        late = dict(self.pending, acceptedAt=self.now - 20 * 3600)  # 4 h left, under --page-hours 6
        rc, o = self.tick(Gate(late, self.run), node=node)
        self.assertEqual((rc, self.alarm()), (2, "page"), o)
        self.assertIn("still INCOMPLETE with 4 h 0 min left", o)

    def test_a_check_error_pages(self):
        self.set_start()
        rc, o = self.tick(Gate(self.pending, self.run), node=T.FakeNode(cut_headers=True))
        self.assertEqual(rc, 2, o)
        self.assertIn("ERROR from the check (exit 2)", o)

    def test_window_closed_after_ok_warns_finalize_and_without_ok_pages(self):
        self.set_start()
        closed = dict(self.pending, acceptedAt=self.now - 86_400 - 60)
        rc, o = self.tick(Gate(closed, self.run), node=T.FakeNode())
        self.assertEqual(rc, 1, o)
        self.assertIn("finalize is open", o)
        rc, o = self.tick(Gate(closed, self.run), node=T.FakeNode(drop_slots=(6259000, 6259500)))
        self.assertEqual(rc, 2, o)
        self.assertIn("window is CLOSED and the last check is not OK", o)

    def test_an_open_dispute_pages_even_when_ok(self):
        self.set_start()
        rc, o = self.tick(Gate(self.pending, self.run, dispute=(self.now - 60, 24750, "00" * 32, 4)), node=T.FakeNode())
        self.assertEqual(rc, 2, o)
        self.assertIn("DISPUTE is open", o)

    def test_a_dispute_pages_whatever_the_check_says(self):
        self.set_start()
        rpc = Gate(self.pending, self.run, dispute=(self.now - 60, 24750, "00" * 32, 4))
        rc, o = self.tick(rpc, node=T.FakeNode(drop_slots=(6259000, 6259500)))  # INCOMPLETE, 23 h left
        self.assertEqual((rc, self.alarm()), (2, "page"), o)
        self.assertIn("a DISPUTE is open on the gate (a fork alarm", o)
        self.assertEqual(self.status()["check_exit"], 3)
        self.assertIn("a DISPUTE is open", self.tick(Gate(*idle(), dispute=(self.now - 60, 24750, "00" * 32, 4)))[1])

    def test_the_submit_is_found_once_and_kept(self):
        self.set_start()
        rc, o = self.tick(Gate(self.pending, self.run), node=T.FakeNode())
        self.assertEqual(rc, 0, o)
        late = Gate(self.pending, self.run, no_logs=True)  # 30 h on: no log search finds the submit any more
        rc, o = self.tick(late, node=T.FakeNode())
        self.assertEqual(rc, 0, o)
        self.assertNotIn("eth_getLogs", late.calls)
        self.assertIn("(submit 0x" + "7e" * 32 + ")", o)

    def test_a_conflicting_post_pages_with_its_evidence(self):
        p = T.BY_ID[24746]
        other = next(k for k in T.KEYS if k != p["signer"])
        posts = os.path.join(self.d, "posts.json")
        with open(posts, "w") as f:
            json.dump(dict(T.DOC, posts=T.DOC["posts"] + [T.twin(p, other, 1)],
                           read=dict(T.READ, at=T.iso(self.now - 600))), f)
        rc, o = self.tick(Gate(self.pending, self.run), "--posts", posts)
        self.assertEqual((rc, self.alarm()), (2, "page"), o)
        self.assertRegex(o, r"ALARM: .* evidence: \S+/evidence-5-")  # 24746 is run position 5 of the run from 24741

    def test_old_runs_are_pruned(self):
        self.set_start()
        for k in range(6):
            self.tick(Gate(self.pending, self.run), node=T.FakeNode(), now=self.now + k)
        runs = os.listdir(os.path.join(self.w, "runs", M.bare(self.pending["journalDigest"])[:16]))
        self.assertEqual(len(runs), D.KEEP_RUNS)


class Alerts(Base):
    def test_the_alert_command_runs_on_a_page_and_on_a_change_only(self):
        log = os.path.join(self.d, "alerts.log")
        cmd = os.path.join(self.d, "alert.sh")
        with open(cmd, "w") as f:
            f.write(f'#!/bin/sh\necho "$1 $2" >> {log}\n')
        os.chmod(cmd, os.stat(cmd).st_mode | stat.S_IXUSR)
        rpc = Gate(*idle())
        self.tick(rpc, "--alert-cmd", cmd)          # ok, first: no change from ok
        self.tick(rpc, "--alert-cmd", cmd)
        self.tick(Gate(*idle(), halted=1), "--alert-cmd", cmd)   # page
        self.tick(Gate(*idle(), halted=1), "--alert-cmd", cmd)   # page again
        self.tick(rpc, "--alert-cmd", cmd)          # back to ok: a change
        with open(log) as f:
            lines = f.read().splitlines()
        self.assertEqual([x.split()[0] for x in lines], ["page", "page", "ok"], lines)

    def test_a_tick_already_running_is_skipped(self):
        import fcntl
        os.makedirs(self.w)
        with open(os.path.join(self.w, "lock"), "w") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            rpc = Gate(*idle())
            rc, o = self.tick(rpc)
        self.assertEqual((rc, rpc.calls), (0, []), o)
        self.assertIn("another tick is running", o)


class Launchd(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.mkdtemp(prefix="l1sig-watchd-ld-")
        self.ctl = os.path.join(self.d, "launchctl")
        with open(self.ctl, "w") as f:
            f.write(f'#!/bin/sh\necho "$*" >> {self.d}/launchctl.log\n')
        os.chmod(self.ctl, 0o755)
        self.base = ["--dir", os.path.join(self.d, "W"), "--rpc", "https://rpc.example/sepolia", "--gate", GATE,
                     "--node", "http://127.0.0.1:18080", "--agents", os.path.join(self.d, "agents"),
                     "--launchctl", self.ctl]

    def tearDown(self):
        shutil.rmtree(self.d)

    def run_cli(self, *args):
        r = subprocess.run([sys.executable, "-I", "-B", os.path.join(HERE, "l1sig-watchd.py"), *args],
                           capture_output=True, text=True)
        return r.returncode, r.stdout + r.stderr

    def test_print_writes_a_plist_that_lints_and_runs_a_tick(self):
        rc, o = self.run_cli("print", *self.base, "--interval", "7200")
        self.assertEqual(rc, 0, o)
        body = o.split("\n", 1)[1]
        pl = plistlib.loads(body.encode())
        self.assertEqual(pl["Label"], "local.lez-bridge.l1sig-watch.W")
        self.assertEqual(pl["StartInterval"], 7200)
        self.assertEqual(pl["ProgramArguments"][4:6], ["tick", "--dir"])
        self.assertIn("http://127.0.0.1:18080", pl["ProgramArguments"])
        p = os.path.join(self.d, "p.plist")
        with open(p, "w") as f:
            f.write(body)
        self.assertEqual(subprocess.run(["plutil", "-lint", "-s", p]).returncode, 0)
        self.assertFalse(os.path.exists(os.path.join(self.d, "agents")), "print wrote files")

    def test_refusals(self):
        for args, why in [
            (["--rpc", "https://rpc.example/x?key=1"], "query or user info"),
            (["--node", "http://user:pw@node:8080"], "query or user info"),
            (["--interval", "60"], "at least 900"),
            (["--dir", "/Volumes/x/W"], "external volume"),
            (["--alert-cmd", "/nonexistent/notify"], "not an executable"),
        ]:
            rc, o = self.run_cli("install", *self.base, *args)
            self.assertNotEqual(rc, 0, args)
            self.assertIn(why, o, args)
        self.assertFalse(os.path.exists(os.path.join(self.d, "agents")), "a refused install wrote files")

    def test_install_and_uninstall_through_launchctl(self):
        rc, o = self.run_cli("install", *self.base)
        self.assertEqual(rc, 0, o)
        path = os.path.join(self.d, "agents", "local.lez-bridge.l1sig-watch.W.plist")
        self.assertTrue(os.path.exists(path))
        rc, o = self.run_cli("uninstall", *self.base)
        self.assertEqual(rc, 0, o)
        self.assertFalse(os.path.exists(path))
        with open(os.path.join(self.d, "launchctl.log")) as f:
            calls = [c.split()[0] for c in f.read().splitlines()]
        self.assertEqual(calls, ["bootout", "bootstrap", "bootout"])


if __name__ == "__main__":
    unittest.main(verbosity=1)
