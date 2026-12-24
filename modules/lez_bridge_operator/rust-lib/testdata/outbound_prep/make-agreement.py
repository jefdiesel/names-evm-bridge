# SPDX-License-Identifier: MIT OR Apache-2.0
"""Writes agreement.json: what deploy/l1sig-update-prep.py (the pick and the witness) and deploy/l1sig-updater.py
(the prep tick) answer in every case of their offline tests that the operator module's outbound_prep can express,
on the same inputs (deploy/test_l1sig_update_prep.py's synthetic chain, deploy/test_l1sig_updater.py's Gate and
step fakes, and the REAL posts deploy/testdata/l1sig-watch/posts-24740-24781.json). The Rust table test
(src/outbound/prep_agreement.rs) replays each case on the module's code with stand-ins built from what is recorded
here, and must get the same exit code, texts, files and calls.

  python3 -I -B modules/lez_bridge_operator/rust-lib/testdata/outbound_prep/make-agreement.py [--witness-bin PATH]

--witness-bin is a built lez-bridge/l1sig `l1sig-witness` (feature cli): with it, the real-posts case runs the
real check and borsh, and its check line and the SHA-256 of w.json and w.bin are recorded (without it the case is
recorded unchecked; the updater cases need it). Offline, stdlib only; it changes nothing outside a temporary folder and this file's
agreement.json."""
import argparse
import hashlib
import importlib.util
import io
import json
import os
import shutil
import sys
import tempfile
from contextlib import redirect_stderr, redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.normpath(os.path.join(HERE, "..", "..", "..", "..", ".."))
DEPLOY = os.path.join(REPO, "deploy")
POSTS = os.path.join(DEPLOY, "testdata", "l1sig-watch", "posts-24740-24781.json")
sys.dont_write_bytecode = True


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, os.path.join(DEPLOY, file))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


TP = load("test_l1sig_update_prep", "test_l1sig_update_prep.py")  # loads l1sig-update-prep.py as TP.M
TU = load("test_l1sig_updater", "test_l1sig_updater.py")  # loads l1sig-updater.py (TU.U) and the watch tests
P = TP.M
K, SEQ, OUTSIDER, chain, doc = TP.K, TP.SEQ, TP.OUTSIDER, TP.chain, TP.doc
BIG = 10**9
with open(POSTS) as _f:
    REAL = json.load(_f)


def ids(ps):
    return [p["lez_block_id"] for p in ps]


def pick_cases():
    """Every M.pick call of test_l1sig_update_prep.Pick, as data."""
    out = []

    def case(name, posts, threshold, lib, first, cover=None, checkpoint_msg=None, final_ranges=None, configs=()):
        c = {"name": name, "posts": posts, "keys": K, "threshold": threshold, "lib": lib, "first": first,
             "cover": cover, "checkpoint_msg": checkpoint_msg, "final_ranges": final_ranges, "configs": list(configs)}
        try:
            a, sig, run = P.pick(posts, K, threshold, lib, first, cover, checkpoint_msg, final_ranges, configs)
            c["want"] = {"anchor": a["lez_block_id"], "signers": ids(sig), "run": ids(run)}
        except P.Refuse as e:
            c["want"] = {"refuse": str(e)}
        out.append(c)

    s = chain(100, SEQ)
    case("cover", s, 4, BIG, 100, cover=102)
    case("newest anchor", s, 4, BIG, 100)
    case("too few keys follow", s, 4, BIG, 100, cover=110)
    case("above the lib", s, 4, 1011, 100)
    case("above the lib, cover", s, 4, 1011, 100, cover=108)
    p = chain(100, SEQ)
    p[9]["l1_final_when_read"] = False
    case("not final ends the run", p, 4, BIG, 100)
    case("outsider", chain(100, [K[0], OUTSIDER, K[1], OUTSIDER, K[2], K[3]]), 3, BIG, 100, cover=100)
    p = chain(100, SEQ, parent="77" * 32)
    case("checkpoint msg", p, 4, BIG, 100, checkpoint_msg="0x" + "77" * 32)
    case("checkpoint msg wrong", p, 4, BIG, 100, checkpoint_msg="66" * 32)
    p = chain(100, SEQ)
    case("fork", p + [dict(p[3], msg_id="%064x" % 0xDEAD, signer=K[2])], 4, BIG, 100)
    case("repost", p + [dict(p[0], msg_id="%064x" % 0xBEEF)], 4, BIG, 100)
    p = chain(100, SEQ)
    p[5]["lez_block_id"] = 107
    case("gap", p, 4, BIG, 100)
    p = chain(100, SEQ)
    p[2]["lez_hash_ok"] = False
    case("bad hash", p, 4, BIG, 100)
    p = chain(100, SEQ)
    p[13]["lez_hash_ok"] = False
    case("bad hash after the signers", p, 4, BIG, 100, cover=102)
    p = chain(100, SEQ)
    p[4] = dict(p[4], lez_block_id=None)
    case("no lez block", p, 4, BIG, 100)
    p = chain(100, SEQ)
    case("no lez block beside one", p + [dict(p[3], msg_id="%064x" % 0xFACE, lez_block_id=None)], 4, BIG, 100)
    case("final ranges hold", s, 4, 2000, 100, 102, final_ranges=[(1000, 2000)])
    case("final ranges hole", s, 4, 2000, 100, 102, final_ranges=[(1000, 1500), (1600, 2000)])
    case("final ranges short", s, 4, 2000, 100, 102, final_ranges=[(1000, 1999)])
    case("config before", s, 4, 2000, 100, 102, configs=[{"l1_slot": 999}])
    case("config after", s, 4, 2000, 100, 102, configs=[{"l1_slot": 1007}])
    case("no first post", s, 4, BIG, 99)
    case("first post above the lib", s, 4, 999, 100)
    return out


def window_cases():
    return [{"slots": sl, "lib": lib, "want": P.windows_to(sl, lib)}
            for sl, lib in ((["900:1200"], 25_000), (["900:99999"], 1500), (["1600:1700", "900:1000"], 1500),
                            (["900:1005"], 1500), (["5:5"], 4))]


def run_main(args):
    o, e = io.StringIO(), io.StringIO()
    with redirect_stdout(o), redirect_stderr(e):
        rc = P.main(list(args))
    return rc, o.getvalue(), e.getvalue()


def outputs(out, d):
    files = sorted(os.listdir(out)) if os.path.isdir(out) else []
    rec = {"files": files}
    for n in ("w.json", "pick.json"):
        p = os.path.join(out, n)
        if os.path.exists(p):
            with open(p, "rb") as f:
                b = f.read()
            rec[n] = b.decode() if len(b) < 20_000 else None
            rec[n + " sha256"] = hashlib.sha256(b).hexdigest()
    p = os.path.join(out, "w.bin")
    if os.path.exists(p):
        with open(p, "rb") as f:
            rec["w.bin sha256"] = hashlib.sha256(f.read()).hexdigest()
    p = os.path.join(out, "posts.json")
    if os.path.exists(p):
        with open(p) as f:
            m = json.load(f)
        # the real posts' merge is 170 kB: its parts but the posts themselves (their count and order instead)
        rec["posts.json"] = m if os.path.getsize(p) < 50_000 else dict(
            {k: v for k, v in m.items() if k != "posts"}, posts=[q["msg_id"] for q in m["posts"]])
    return rec


def main_cases(witness_bin):
    """Every M.main call of test_l1sig_update_prep.Main that the job can express (not argparse's usage error), and
    the prep on the real posts."""
    out = []
    d = tempfile.mkdtemp(prefix="outbound-prep-agreement-")
    try:
        def write(name, x):
            p = os.path.join(d, name)
            with open(p, "w") as f:
                json.dump(x, f)
            return p

        def case(name, docs, lib, first, cover=None, checkpoint_msg=None, pre=(), wbin=None):
            o = os.path.join(d, "out-%d" % len(out))
            os.makedirs(o, exist_ok=True)
            for n in pre:
                with open(os.path.join(o, n), "w") as f:
                    f.write("old")
            args = []
            for n, x in docs:
                args += ["--posts", write(n, x)]
            args += ["--lib", str(lib), "--from", str(first), "--out", o]
            if cover is not None:
                args += ["--cover", str(cover)]
            if checkpoint_msg is not None:
                args += ["--checkpoint-msg", checkpoint_msg]
            if wbin:
                args += ["--witness-bin", wbin]
            rc, so, se = run_main(args)
            out.append({"name": name, "docs": [[n, "<REAL POSTS>" if x is REAL else x] for n, x in docs], "lib": lib, "first": first, "cover": cover,
                        "checkpoint_msg": checkpoint_msg, "pre": list(pre), "check": bool(wbin),
                        "want": dict({"rc": rc, "stdout": so.replace(o, "<OUT>").replace(d, "<D>"),
                                      "stderr": se.replace(o, "<OUT>").replace(d, "<D>")}, **outputs(o, d))})

        posts = chain(100, SEQ)
        case("two merged files", [("a.json", doc(posts[:7])), ("b.json", doc(posts[5:]))], 2000, 100, cover=102)
        case("refusal", [("a.json", doc(chain(100, SEQ)))], 2000, 100, cover=110)
        d2 = doc(chain(100, SEQ)[5:])
        d2["committee"]["configuration_threshold"] = 3
        case("committee change", [("a.json", doc(chain(100, SEQ)[:7])), ("b.json", d2)], 2000, 100)
        early = doc([dict(p, l1_final_when_read=False) for p in posts[6:]])
        early["gets"] = ["/cryptarchia/blocks/" + "aa" * 32]
        case("final copy wins", [("recent.json", early), ("final.json", doc(posts))], 2000, 100, cover=102)
        case("changed tx", [("final2.json", doc(posts)), ("x.json", doc([dict(posts[7], tx="ff" * 8)]))], 2000, 100)
        da = doc(chain(100, SEQ))
        da["anomalies"] = [{"what": "a signature did not verify"}]
        case("anomalies", [("a.json", da)], 2000, 100)
        case("earlier outputs removed, refused", [("a.json", doc(chain(100, SEQ)))], 2000, 100, cover=110,
             pre=P.OUTPUTS)
        case("earlier outputs removed, picked", [("a.json", doc(chain(100, SEQ)))], 2000, 100, cover=102,
             pre=P.OUTPUTS)
        dr = doc(chain(100, SEQ))
        dr["gets"] = ["/cryptarchia/blocks?slot_from=900&slot_to=1500"]
        case("read to below the lib", [("a.json", dr)], 2000, 100, cover=102)
        case("read to below the lib, refused", [("c.json", dr)], 2000, 100, cover=110)
        ds = dict(dr, gets=["/cryptarchia/blocks?slot_from=1003&slot_to=2000"])
        case("start slot not read", [("b.json", ds)], 2000, 100)
        dc = doc(chain(100, SEQ))
        dc["read"] = {"final": [[900, 1004]], "at": "x"}
        case("read.final wins over gets", [("a.json", dc)], 2000, 100)
        real = REAL
        cm = next(p for p in real["posts"] if p["lez_block_id"] == 24740)["parent"]
        case("real posts", [("posts-24740-24781.json", real)], 6_261_700, 24740, checkpoint_msg="0x" + cm,
             wbin=witness_bin)
        case("real posts, wrong checkpoint", [("posts-24740-24781.json", real)], 6_261_700, 24740,
             checkpoint_msg="0x" + "66" * 32)
        case("real posts, lib before the signers", [("posts-24740-24781.json", real)], 6_260_000, 24740)
    finally:
        shutil.rmtree(d)
    return out


def node_cases():
    """test_node_windows_are_cut_and_filled_to_the_lib_it_reads: the node's LIB and windows, collect faked."""
    out = []
    posts, real, got = chain(100, SEQ), P.run_tool, []

    def fake(cmd):
        if "collect" not in cmd:
            return real(cmd)
        lo, hi = (int(x) for x in cmd[cmd.index("--slots") + 1].split(":"))
        got.append((lo, hi))
        x = doc([q for q in posts if lo <= q["l1_slot"] <= hi])
        x["gets"] = [f"/cryptarchia/blocks?slot_from={lo}&slot_to={hi}"]
        with open(cmd[cmd.index("--out") + 1], "w") as f:
            json.dump(x, f)
        return ""

    saved = P.lib_slot, P.run_tool
    P.lib_slot, P.run_tool = (lambda node: 1500), fake
    d = tempfile.mkdtemp(prefix="outbound-prep-agreement-")
    try:
        for w in ("900:1005", "900:99999", "1600:1700"):
            got.clear()
            o = os.path.join(d, "n-%d" % len(out))
            rc, so, se = run_main(["--node", "http://node", "--slots", w, "--channel", "04" * 32, "--era", "c0" * 32,
                                   "--from", "100", "--cover", "102", "--out", o])
            out.append({"slots": w, "lib": 1500, "posts": posts, "doc": doc([]), "windows": [list(x) for x in got],
                        "want": dict({"rc": rc, "stdout": so.replace(o, "<OUT>"), "stderr": se.replace(o, "<OUT>")},
                                     **outputs(o, d))})
    finally:
        P.lib_slot, P.run_tool = saved
        shutil.rmtree(d)
    return out


NOW = 1_766_000_000  # test_l1sig_updater.Base.now


def gates():
    """The answers of test_l1sig_updater's Gate variants to every call the prep makes, by contract and selector."""
    U, W = TU.U, TU.M
    _, p = TU.T.run_and_pending(24741)
    variants = {"default": TU.Gate(), "pending": TU.Gate(pending=dict(p, acceptedAt=NOW - 60)),
                "halted": TU.Gate(halted=1), "dispute": TU.Gate(dispute=(NOW - 60, 24750, "00" * 32, 4)),
                "cm66": TU.Gate(cm="66" * 32)}
    sels = [W.SEL_PENDING, U.SEL_HALTED, W.SEL_DISPUTE, U.SEL_TIP, U.SEL_CHECKPOINT, W.SEL_CHANNEL, W.SEL_ERA,
            U.SEL_UPDATE_IMAGE, U.SEL_CFG, U.SEL_VAULT, U.SEL_COMMITTEE, U.SEL_THRESHOLD, W.SEL_KEYS, U.SEL_PREV_ERA,
            U.SEL_TIP_HASH]
    out = {}
    for name, g in variants.items():
        ans = {"gate|" + sel: g("eth_call", [{"to": TU.T.GATE, "data": "0x" + sel}, "latest"]) for sel in sels}
        ans["vault|" + U.SEL_G2STATE] = g("eth_call", [{"to": TU.VAULT, "data": "0x" + U.SEL_G2STATE}, "latest"])
        out[name] = ans
    return {"gate": TU.T.GATE, "vault": TU.VAULT, "answers": out}


def tree(root):
    out = []
    for d, _, fs in os.walk(root):
        for f in fs:
            out.append(os.path.relpath(os.path.join(d, f), root))
    return sorted(out)


def updater_cases(wbin):
    """Every test of test_l1sig_updater.Prep, as steps on one folder (the fakes' files written, set-genesis, a
    prep), with what each prep answered and left. The real l1sig-witness stands in for the tests' fake one (the
    module checks the witness in process): the pick.json `check` line and w.bin are then the real ones."""
    cases = []
    E = ("--elf", "/elf/outbound_guest_l1sig.bin")
    for name, plan in [
        ("prepared on the real posts", [("genesis",), ("prep", "default", None, E)]),
        ("a ready update is not prepared again", [("genesis",), ("prep",), ("prep",)]),
        ("nothing while pending, halted or disputed",
         [("genesis",), ("prep", "pending"), ("prep", "halted"), ("prep", "dispute")]),
        ("no state file", [("prep",)]),
        ("journals that differ", [("genesis",), ("write", "hj.hex", TU.journal(new="99" * 32)), ("prep",)]),
        ("a journal that does not continue the vault",
         [("genesis",), ("write", "vj.hex", TU.journal(prev="44" * 32)), ("prep",),
          ("write", "vj.hex", TU.journal(cfg="45" * 32)), ("prep",)]),
        ("a tail the gate would refuse",
         [("genesis",)] + [x for over in [{0: "00" * 32}, {2: "%064x" % (len(TU.T.KEYS) + 1)}, {5: "c4" * 32},
                                          {6: "e1" * 32}, {13: "00" * 32}, {12: "%064x" % (TU.CT - 1)},
                                          {3: "%064x" % ((1 << (TU.THRESHOLD - 1)) - 1)}]
                           for x in (("write", "tail.json", json.dumps(TU.Prep.over(over))), ("prep",))]
         + [("write", "tail.json", json.dumps(TU.tail())), ("prep",)]),
        ("posts not final yet wait and a wrong start pages",
         [("genesis",), ("prep", "default", TU.T.BY_ID[24751]["l1_slot"] - 1), ("prep", "cm66")]),
        ("a failed step pages with its log", [("genesis",), ("write", "fail-host", ""), ("prep",)]),
        ("node mode needs the checkpoint post's slot",
         [("genesis",), ("prep", "default", "node"), ("watch", {TU.M.bare(TU.CM): 6_258_600}),
          ("prep", "default", "node", ("--watch-dir", "<W>"))]),
    ]:
        b = TU.Prep("test_no_state_file_pages")
        b.setUp()
        try:
            os.remove(os.path.join(b.fd, "witness"))
            os.symlink(wbin, os.path.join(b.fd, "witness"))
            py = os.path.basename(sys.executable)

            def norm(x):
                # the Python's own paths (the interpreter, the checkout) are not kept: the replay does not use them
                return (x.replace(b.u, "<U>").replace(b.fd, "<F>").replace(b.d, "<D>").replace(wbin, "<WITNESS>")
                        .replace(sys.executable, "<PYTHON>").replace(REPO, "<R>")
                        .replace(py + " -I failed", "<PY> -I failed"))

            steps = []
            for st in plan:
                if st[0] == "genesis":
                    b.genesis()
                    steps.append({"do": "genesis"})
                elif st[0] == "write":
                    b.write(st[1], st[2])
                    steps.append({"do": "write", "file": st[1], "text": st[2]})
                elif st[0] == "watch":
                    w = os.path.join(b.d, "W")
                    os.makedirs(w, exist_ok=True)
                    with open(os.path.join(w, "state.json"), "w") as f:
                        json.dump({"anchors": st[1]}, f)
                    steps.append({"do": "watch", "anchors": st[1]})
                else:
                    gate = st[1] if len(st) > 1 else "default"
                    src = st[2] if len(st) > 2 else None
                    extra = list(st[3]) if len(st) > 3 else []
                    extra = [os.path.join(b.d, "W") if x == "<W>" else x for x in extra]
                    lib = TU.LIB if src is None else src
                    args = ["--node", "http://127.0.0.1:1"] if src == "node" else ["--posts", TU.POSTS, "--lib", str(lib)]
                    before = len(b.calls())
                    rc, o = b.prep(TU.Gate() if gate == "default" else gates_live(gate), *extra, src=args)
                    want = {"rc": rc, "out": norm(o), "calls": [norm(c) for c in b.calls()[before:]],
                            "tree": [norm(x) for x in tree(b.u)]}
                    for f in ("status.json", "state.json"):
                        want[f] = json.loads(norm(json.dumps(TU.U.load(os.path.join(b.u, f), None))))
                    want["alarm"] = TU.U.text(os.path.join(b.u, "alarm"))
                    want["log"] = norm(TU.U.text(os.path.join(b.u, "updater.log")).splitlines()[-1])
                    ready = {}
                    for r in sorted(os.listdir(os.path.join(b.u, "ready"))) if os.path.isdir(os.path.join(b.u, "ready")) else []:
                        files = {}
                        for n in sorted(os.listdir(os.path.join(b.u, "ready", r))):
                            with open(os.path.join(b.u, "ready", r, n), "rb") as f:
                                data = f.read()
                            files[n] = (norm(data.decode()) if n != "w.bin" else "sha256 " + hashlib.sha256(data).hexdigest())
                        ready[r] = files
                    want["ready"] = ready
                    states = {}
                    if os.path.isdir(os.path.join(b.u, "states")):
                        for n in sorted(os.listdir(os.path.join(b.u, "states"))):
                            with open(os.path.join(b.u, "states", n), "rb") as f:
                                states[n] = f.read().decode("latin-1")
                    want["states"] = states
                    prep_dir = os.path.join(b.u, "prep")
                    if os.path.isdir(prep_dir):
                        latest = sorted(os.listdir(prep_dir))[-1]
                        lp = os.path.join(prep_dir, latest, "prep.log")
                        want["prep_log"] = norm(TU.U.text(lp)) if os.path.exists(lp) else None
                    steps.append({"do": "prep", "gate": gate, "src": "node" if src == "node" else lib,
                                  "elf": "/elf/outbound_guest_l1sig.bin" if "--elf" in extra else None,
                                  "watch_dir": "--watch-dir" in extra, "want": want})
            cases.append({"name": name, "steps": steps})
        finally:
            b.tearDown()
    return cases


def gates_live(name):
    _, p = TU.T.run_and_pending(24741)
    return {"pending": lambda: TU.Gate(pending=dict(p, acceptedAt=NOW - 60)), "halted": lambda: TU.Gate(halted=1),
            "dispute": lambda: TU.Gate(dispute=(NOW - 60, 24750, "00" * 32, 4)),
            "cm66": lambda: TU.Gate(cm="66" * 32)}[name]()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--witness-bin")
    a = ap.parse_args()
    if not a.witness_bin:
        ap.error("--witness-bin is needed (the updater cases run the real check)")
    wb = os.path.abspath(a.witness_bin)
    rec = {
        "what": "recorded by testdata/outbound_prep/make-agreement.py from deploy/l1sig-update-prep.py and "
                "deploy/l1sig-updater.py",
        "pick": pick_cases(),
        "windows": window_cases(),
        "main": main_cases(wb),
        "node": node_cases(),
        "gates": gates(),
        "fakes": {"vj.hex": TU.journal(), "tail.json": json.dumps(TU.tail()), "state0": "genesis state",
                  "posts_lib": TU.LIB, "ct": TU.CT, "now": NOW},
        "updater": updater_cases(wb),
    }
    with open(os.path.join(HERE, "agreement.json"), "w") as f:
        json.dump(rec, f, indent=1, sort_keys=True)
        f.write("\n")
    print(f"agreement.json: {len(rec['pick'])} pick cases, {len(rec['windows'])} window cases, "
          f"{len(rec['main'])} prep cases, {len(rec['node'])} node cases, {len(rec['updater'])} updater cases "
          f"({sum(1 for c in rec['updater'] for x in c['steps'] if x['do'] == 'prep')} preps)")


if __name__ == "__main__":
    main()
