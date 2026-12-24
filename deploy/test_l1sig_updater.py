# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline tests of deploy/l1sig-updater.py: `python3 -I -B deploy/test_l1sig_updater.py`. The posts are the REAL
channel posts of testdata/l1sig-watch (LEZ 24740-24781, see test_l1sig_watch.py), picked by the real
l1sig-update-prep.py and l1sig-fetch-041.py; the gate is a fake RPC and outbound_host, l1sig and l1sig-witness are
fakes that write what the real ones would (the rehearsal, deploy/test-deploy-l1sig.sh 6c, runs the real ones).
No network."""
import importlib.util
import io
import json
import os
import shutil
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, os.path.join(HERE, file))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


U = load("l1sig_updater", "l1sig-updater.py")
T = load("test_l1sig_watch", "test_l1sig_watch.py")
M = U.W
T.M = M
POSTS = T.POSTS_FILE
LIB = 6_261_700           # the file's final slots read end here
FIRST = 24740             # checkpointTipId() + 1
CT = FIRST - 1
CM = T.BY_ID[FIRST]["parent"]
CFG, G2, NEW, IMAGE = "c5" * 32, "a2" * 32, "b3" * 32, "1d" * 32
VAULT = "0x" + "7a" * 20

FAKE = r'''#!/usr/bin/env python3
import json, os, sys
d = os.environ["FAKE_DIR"]
with open(os.path.join(d, "calls.log"), "a") as f:
    f.write(os.path.basename(sys.argv[0]) + " " + " ".join(sys.argv[1:]) + "\n")
name, args = os.path.basename(sys.argv[0]), sys.argv[1:]
if os.path.exists(os.path.join(d, "fail-" + name)):
    print(name + ": refused for the test"); sys.exit(1)
opt = lambda k: args[args.index(k) + 1]
vj = open(os.path.join(d, "vj.hex")).read().strip()
if name == "witness":
    if args[0] == "check":
        print("ACCEPTED (fake)")
    else:
        open(args[2], "wb").write(b"witness")
elif name == "host" and args[0] == "update":
    os.makedirs(opt("--out"), exist_ok=True)
    hj = open(os.path.join(d, "hj.hex")).read().strip() if os.path.exists(os.path.join(d, "hj.hex")) else vj
    open(os.path.join(opt("--out"), "journal.hex"), "w").write(hj)
    open(os.path.join(opt("--out"), "next-state.bin"), "wb").write(b"next state after " + opt("--to").encode())
elif name == "l1sig":
    os.makedirs(opt("--out"), exist_ok=True)
    open(os.path.join(opt("--out"), "vault-journal.hex"), "w").write(vj)
    tail = json.load(open(os.path.join(d, "tail.json")))
    tail[7] = "%064x" % int(opt("--to"))  # the anchor block
    open(os.path.join(opt("--out"), "journal.hex"), "w").write(vj + "".join(tail))
    open(os.path.join(opt("--out"), "run.txt"), "w").write("[(1,0x00)]")
'''


COMMITTEE, TIP_HASH = "cc" * 32, "5e" * 32
THRESHOLD = int(T.DOC["committee"]["configuration_threshold"])


def tail():
    """The gate journal's tail (L1SigGate.Tail, 19 words) that passes the fake gate's submit checks."""
    era = M.bare(T.DOC["era"])
    t = {0: COMMITTEE, 1: "%064x" % THRESHOLD, 2: "%064x" % len(T.KEYS), 3: "%064x" % ((1 << len(T.KEYS)) - 1),
         4: "4a" * 32, 5: M.bare(T.DOC["channel"]), 6: era, 7: "%064x" % 0, 8: "8b" * 32, 9: "9a" * 32, 10: "10" * 32,
         11: M.bare(CM), 12: "%064x" % CT, 13: TIP_HASH, 14: era, 15: "%064x" % 0, 16: "%064x" % 0, 17: "%064x" % 0,
         18: "%064x" % 1}
    return [t[i] for i in range(19)]


def journal(cfg=CFG, prev=G2, new=NEW):
    return "0x" + "%064x" % 32 + cfg + prev + new + "%064x" % 0


class Gate(T.FakeRpc):
    def __init__(self, pending=None, halted=0, tip=CT, cm=CM, **kw):
        run, p = T.run_and_pending(24741)
        super().__init__(pending or dict(p, acceptedAt=0), run, **kw)
        self.halted, self.tip, self.cm = halted, tip, cm

    def __call__(self, method, params):
        if method == "eth_call":
            to, sel = params[0]["to"], params[0]["data"][2:10]
            self.calls.append(method)
            if to == VAULT:
                assert sel == U.SEL_G2STATE, sel
                return "0x" + G2
            ans = {U.SEL_TIP: "%064x" % self.tip, U.SEL_HALTED: "%064x" % self.halted, U.SEL_CHECKPOINT: M.bare(self.cm),
                   U.SEL_UPDATE_IMAGE: IMAGE, U.SEL_CFG: CFG, U.SEL_VAULT: "%064x" % int(VAULT, 16),
                   U.SEL_COMMITTEE: COMMITTEE, U.SEL_THRESHOLD: "%064x" % THRESHOLD, U.SEL_PREV_ERA: "00" * 32,
                   U.SEL_TIP_HASH: TIP_HASH}.get(sel)
            if ans is not None:
                return "0x" + ans
            self.calls.pop()
        return super().__call__(method, params)


class Base(unittest.TestCase):
    def setUp(self):
        self.d = tempfile.mkdtemp(prefix="l1sig-updater-")
        self.u = os.path.join(self.d, "U")
        self.fd = os.path.join(self.d, "fakes")
        os.makedirs(self.fd)
        for n in ("host", "l1sig", "witness"):
            p = os.path.join(self.fd, n)
            with open(p, "w") as f:
                f.write(FAKE.replace("/usr/bin/env python3", sys.executable))
            os.chmod(p, 0o755)
        self.write("vj.hex", journal())
        self.write("tail.json", json.dumps(tail()))
        os.environ["FAKE_DIR"] = self.fd
        self.state0 = os.path.join(self.d, "state0.bin")
        with open(self.state0, "wb") as f:
            f.write(b"genesis state")
        self.now = 1_766_000_000

    def tearDown(self):
        shutil.rmtree(self.d)

    def write(self, name, text):
        with open(os.path.join(self.fd, name), "w") as f:
            f.write(text)

    def calls(self):
        try:
            with open(os.path.join(self.fd, "calls.log")) as f:
                return f.read().splitlines()
        except FileNotFoundError:
            return []

    def genesis(self, *extra):
        with redirect_stdout(io.StringIO()):
            U.main(["set-genesis", "--dir", self.u, "--tip", str(CT), "--state", self.state0, *extra])

    def prep(self, rpc=None, *extra, src=None):
        src = src if src is not None else ["--posts", POSTS, "--lib", str(LIB)]
        o, e = io.StringIO(), io.StringIO()
        with redirect_stdout(o), redirect_stderr(e):
            rc = U.main(["prep", "--dir", self.u, "--rpc", "http://fake", "--gate", T.GATE, "--lez", "http://lez",
                         "--host", os.path.join(self.fd, "host"), "--l1sig", os.path.join(self.fd, "l1sig"),
                         "--witness-bin", os.path.join(self.fd, "witness"), *src, *extra],
                        rpc=rpc or Gate(), now=self.now)
        return rc, o.getvalue() + e.getvalue()

    def status(self):
        with open(os.path.join(self.u, "status.json")) as f:
            return json.load(f)


class Prep(Base):
    def test_prepares_the_update_on_the_real_posts_and_stops_before_the_proof(self):
        self.genesis()
        rc, o = self.prep(Gate(), "--elf", "/elf/outbound_guest_l1sig.bin")
        self.assertEqual(rc, 1, o)
        self.assertIn("the update to LEZ 24750 (from 24740, 42 posts) is ready to prove", o)
        ready = os.path.join(self.u, "ready", "000000024750")
        for n in ("journal.hex", "vault-journal.hex", "run.txt", "w.bin", "next-state.bin", "pick.json", "NEXT.txt"):
            self.assertTrue(os.path.exists(os.path.join(ready, n)), n)
        with open(os.path.join(ready, "pick.json")) as f:
            pick = json.load(f)
        self.assertEqual((pick["from"], pick["anchor"], pick["signers"]), (24740, 24750, [24751, 24752, 24766, 24781]))
        calls = self.calls()
        self.assertIn("host scan --rpc http://lez --dir " + os.path.join(self.u, "blocks") + " --from 24740 --to 24753", calls)
        guest = next(c for c in calls if c.startswith("l1sig update"))
        self.assertIn(f"--state {os.path.join(self.u, 'states', '24739.bin')} ", guest)
        self.assertIn(f"--to 24750 --witness ", guest)
        self.assertIn(f"--elf /elf/outbound_guest_l1sig.bin --image-id 0x{IMAGE}", guest)
        with open(os.path.join(self.u, "states", "24750.bin"), "rb") as f:
            self.assertEqual(f.read(), b"next state after 24750")
        with open(os.path.join(self.u, "state.json")) as f:
            st = json.load(f)
        a = T.BY_ID[24750]
        self.assertEqual(st["anchors"][M.bare(a["msg_id"])], a["l1_slot"])  # where the next update starts
        with open(os.path.join(ready, "NEXT.txt")) as f:
            nxt = f.read()
        self.assertIn("colab-prove.sh update", nxt)
        self.assertIn("'submit(bytes,bytes,(uint256,bytes32)[])'", nxt)
        self.assertIn("'finalize(bytes)'", nxt)
        self.assertEqual(self.status()["level"], "warn")

    def test_a_ready_update_is_not_prepared_again(self):
        self.genesis()
        self.prep()
        n = len(self.calls())
        rc, o = self.prep()
        self.assertEqual(rc, 1, o)
        self.assertIn("is ready to prove", o)
        self.assertEqual(len(self.calls()), n, "ran the steps again")

    def test_nothing_while_pending_halted_or_disputed(self):
        self.genesis()
        run, p = T.run_and_pending(24741)
        for rpc, want in [(Gate(pending=dict(p, acceptedAt=self.now - 60)), "is pending"),
                          (Gate(halted=1), "halted"),
                          (Gate(dispute=(self.now - 60, 24750, "00" * 32, 4)), "dispute is open")]:
            rc, o = self.prep(rpc)
            self.assertEqual(rc, 0, o)
            self.assertIn(want, o)
        self.assertEqual(self.calls(), [])

    def test_no_state_file_pages(self):
        rc, o = self.prep()
        self.assertEqual(rc, 2, o)
        self.assertIn("no state file for the checkpoint LEZ 24739", o)

    def test_journals_that_differ_page(self):
        self.genesis()
        self.write("hj.hex", journal(new="99" * 32))
        rc, o = self.prep()
        self.assertEqual(rc, 2, o)
        self.assertIn("differ", o)
        self.assertFalse(os.path.exists(os.path.join(self.u, "ready")))

    def test_a_journal_that_does_not_continue_the_vault_pages(self):
        self.genesis()
        self.write("vj.hex", journal(prev="44" * 32))
        rc, o = self.prep()
        self.assertEqual(rc, 2, o)
        self.assertIn("is not the vault's g2State()", o)
        self.write("vj.hex", journal(cfg="45" * 32))
        rc, o = self.prep()
        self.assertEqual(rc, 2, o)
        self.assertIn("is not the gate's CFG_ID()", o)

    def test_a_tail_the_gate_would_refuse_pages_before_the_proof(self):
        self.genesis()
        for over, want in [({0: "00" * 32}, "(WrongCommittee"), ({2: "%064x" % (len(T.KEYS) + 1)}, "(WrongCommittee"),
                           ({5: "c4" * 32}, "(WrongChannel)"), ({6: "e1" * 32}, "(WrongEra)"),
                           ({13: "00" * 32}, "(WrongStart)"), ({12: "%064x" % (CT - 1)}, "(WrongStart)"),
                           ({3: "%064x" % ((1 << (THRESHOLD - 1)) - 1)}, "(BadSignerBitmap)")]:
            self.write("tail.json", json.dumps(self.over(over)))
            rc, o = self.prep()
            self.assertEqual(rc, 2, (over, o))
            self.assertIn("the update to LEZ 24750 would be refused at submit", o)
            self.assertIn(want, o)
            self.assertFalse(os.path.exists(os.path.join(self.u, "ready")), over)
        self.write("tail.json", json.dumps(tail()))
        rc, o = self.prep()
        self.assertEqual(rc, 1, o)
        self.assertIn("is ready to prove", o)

    @staticmethod
    def over(changes):
        t = tail()
        for k, v in changes.items():
            t[k] = v
        return t

    def test_posts_not_final_yet_wait_and_a_wrong_start_pages(self):
        self.genesis()
        signer_slot = T.BY_ID[24751]["l1_slot"]
        rc, o = self.prep(None, src=["--posts", POSTS, "--lib", str(signer_slot - 1)])
        self.assertEqual(rc, 0, o)
        self.assertIn("no update to prepare yet", o)
        rc, o = self.prep(Gate(cm="66" * 32))
        self.assertEqual(rc, 2, o)
        self.assertIn("not the gate's checkpointMsg()", U.text(os.path.join(self.latest(), "prep.log")))

    def latest(self):
        return sorted(os.path.join(self.u, "prep", x) for x in os.listdir(os.path.join(self.u, "prep")))[-1]

    def test_a_failed_step_pages_with_its_log(self):
        self.genesis()
        self.write("fail-host", "")
        rc, o = self.prep()
        self.assertEqual(rc, 2, o)
        self.assertRegex(o, r"host scan failed \(exit 1\): host: refused for the test \(log \S+/scan.log\)")

    def test_node_mode_needs_the_checkpoint_posts_slot(self):
        self.genesis()
        rc, o = self.prep(None, src=["--node", "http://127.0.0.1:1"])
        self.assertEqual(rc, 2, o)
        self.assertIn("L1 slot is unknown", o)
        w = os.path.join(self.d, "W")
        os.makedirs(w)
        with open(os.path.join(w, "state.json"), "w") as f:
            json.dump({"anchors": {M.bare(CM): 6_258_600}}, f)
        rc, o = self.prep(None, "--watch-dir", w, src=["--node", "http://127.0.0.1:1"])
        self.assertEqual(rc, 2, o)  # the node is not there: but the prep was asked from the watcher's slot
        self.assertIn("--slots 6258600:6258600", U.text(os.path.join(self.latest(), "prep.log")))


if __name__ == "__main__":
    unittest.main(verbosity=1)
