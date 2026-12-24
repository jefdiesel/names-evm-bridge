# SPDX-License-Identifier: MIT OR Apache-2.0
"""l1sig-updater: RUNBOOK §7's withdrawal steps 1-4 for ROUTE=l1sig, as one command that a timer can run. It stops
before the proof, which the owner starts. Read-only on every chain; it proves, signs and sends nothing and holds
no key. Stdlib only; run with `python3 -I -B`.

  l1sig-updater.py set-genesis --dir U --tip CT --state state0.bin [--blocks DIR] [--msg MSGID --slot N]
  l1sig-updater.py prep --dir U --rpc URL --gate ADDR --lez URL --host outbound_host --l1sig l1sig
                        --witness-bin l1sig-witness (--node URL | --posts F ... --lib SLOT)
                        [--elf ELF] [--start-slot N] [--watch-dir W] [--cover N] [--min-hours 0]
  l1sig-updater.py status --dir U

prep reads the gate (`pending()`, `halted()`, `dispute()`, `checkpointTipId()`, `checkpointMsg()`, `CHANNEL_ID()`,
`era()`, `UPDATE_IMAGE_ID()`, `CFG_ID()`, `VAULT()` and the vault's `g2State()`). It prepares nothing while an update
is pending or disputed, the gate is halted, an update for this checkpoint is already ready (U/ready/<N>/), or the
checkpoint moved less than --min-hours ago (default 0: the next update is prepared as soon as the last one is
finalized; the 24 h window already spaces them about a day apart). Then:
  2-3. deploy/l1sig-update-prep.py from the checkpoint post (its slot: U's own record, the watcher's (--watch-dir,
       l1sig-watchd.py's folder), or --start-slot; set-genesis --msg/--slot for the first update) to the LIB;
  1.   `outbound_host scan` of LEZ blocks CT+1 .. N+3 into U/blocks;
  4.   the executor: `l1sig update` (the guest, no proof) and `outbound_host update --failsafe --no-exec`, from the
       state file of the checkpoint (U/states/<CT>.bin); their vault journals must be equal, the journal's cfgId
       the gate's CFG_ID() and its prevState the vault's g2State().
It writes U/ready/<N>/ (journal.hex, vault-journal.hex, run.txt, w.bin, next-state.bin, pick.json and NEXT.txt with
the owner's commands: the proof, the submit, the watch and the finalize) and keeps next-state.bin as
U/states/<N>.bin, the state file once the gate's checkpoint reaches N. It also records the slot of the anchor post
(the next checkpoint post), so the next prep starts from it.

Each run writes U/status.json, U/alarm (ok | warn | page, as l1sig-watchd.py) and a line in U/updater.log:
  warn  an update is ready to prove: the owner's step (NEXT.txt);
  page  a step failed (its output is in U/prep/<time>/), no state file or start slot for the checkpoint, the
        journals differ, or the journal does not continue the vault's state;
  ok    nothing to do now (an update pending, the checkpoint too recent, or posts not final yet: the prep's "wait
        for the LIB" refusals), or the gate is halted or disputed (l1sig-watchd.py pages for those).
Exit: 0 ok, 1 warn, 2 page; 2 usage.
"""
import argparse
import fcntl
import glob
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
PREP = os.path.join(HERE, "l1sig-update-prep.py")
_spec = importlib.util.spec_from_file_location("l1sig_watch", os.path.join(HERE, "l1sig-watch.py"))
W = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(W)

# selectors from `cast sig` (vault/src/L1SigGate.sol, BridgeVault.sol)
SEL_TIP = "b4c10d75"         # checkpointTipId()
SEL_HALTED = "b9b8af0b"      # halted()
SEL_CHECKPOINT = "6d1d2342"  # checkpointMsg()
SEL_UPDATE_IMAGE = "872109a5"  # UPDATE_IMAGE_ID()
SEL_CFG = "58d4e3c1"          # CFG_ID()
SEL_VAULT = "411557d1"        # VAULT()
SEL_G2STATE = "fd64db0a"      # g2State() (the vault)
SEL_COMMITTEE = "609d4544"    # committeeHash()
SEL_THRESHOLD = "4dd0a0c9"    # committeeThreshold()
SEL_PREV_ERA = "40fb3eb3"     # prevEra()
SEL_TIP_HASH = "bd0cd725"     # checkpointTipHash()
TAIL_WORDS = 19               # L1SigGate.Tail: the gate journal is the vault journal then these 608 bytes
LEVELS = ("ok", "warn", "page")
STEP_TIMEOUT = 4 * 3600
# the prep's refusals that only mean "not final yet": wait for the next run. Any other refusal (a fork, a re-post, a
# start post that is not the checkpoint's, a hole in the slots read) pages.
WAIT_MARKS = ("wait for the LIB", "above the LIB", "no final post at or after", "no post carries LEZ block")


class Stop(Exception):
    """A step that cannot go on: (level, line)."""

    def __init__(self, level, line):
        super().__init__(line)
        self.level, self.line = level, line


def iso(t):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))


def load(path, default):
    try:
        with open(path) as f:
            return json.load(f)
    except FileNotFoundError:
        return default


def save(path, obj):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(obj, f, indent=1)
    os.replace(tmp, path)


def text(path):
    with open(path) as f:
        return f.read()


def word(rpc, to, sel):
    return W.words(W.call(rpc, to, sel))[0]


def run(cmd, log, timeout=STEP_TIMEOUT):
    """Run a step, its output to `log`; -> its stdout. A non-zero exit is a Stop(page)."""
    with open(log, "w") as f:
        f.write("$ " + " ".join(cmd) + "\n")
        f.flush()
        try:
            r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            raise Stop("page", f"{os.path.basename(cmd[0])} ran past {timeout} s (log {log})")
        f.write(r.stdout)
    if r.returncode != 0:
        last = (r.stdout.strip().splitlines() or [""])[-1][:300]
        raise Stop("page", f"{os.path.basename(cmd[0])} {cmd[1] if len(cmd) > 1 else ''} failed (exit {r.returncode}): "
                           f"{last} (log {log})")
    return r.stdout


def start_slot(a, st, msg):
    s = st["anchors"].get(msg)
    if s is None and a.watch_dir:
        s = load(os.path.join(a.watch_dir, "state.json"), {"anchors": {}})["anchors"].get(msg)
    return s if s is not None else a.start_slot


def anchor_post(prep_dir, anchor_block):
    d = load(os.path.join(prep_dir, "posts.json"), {"posts": []})
    for p in d["posts"]:
        if p.get("lez_block_id") is not None and int(p["lez_block_id"]) == anchor_block:
            return W.bare(p["msg_id"]), int(p["l1_slot"])
    return None, None


def check_tail(rpc, gate, t, n, channel, era, ct, cm, work):
    """L1SigGate.submit's checks of the journal tail (_checkTail, the signer bitmap), against the gate read now: a
    package failing one would be refused at submit, after hours of proving. t = the tail's words (struct Tail)."""
    committee, threshold = word(rpc, gate, SEL_COMMITTEE), int(W.call(rpc, gate, SEL_THRESHOLD), 16)
    size = int(W.words(W.call(rpc, gate, W.SEL_KEYS))[1], 16)
    prev_era, tip_hash = word(rpc, gate, SEL_PREV_ERA), word(rpc, gate, SEL_TIP_HASH)
    num = [int(x, 16) for x in t]
    bad = []
    if (t[0], num[1], num[2]) != (committee, threshold, size):
        bad.append(f"its committee 0x{t[0]}, threshold {num[1]}, {num[2]} keys are not the gate's 0x{committee}, "
                   f"{threshold}, {size} (WrongCommittee: is the committee read's config tip right?)")
    if t[5] != channel:
        bad.append(f"its channel 0x{t[5]} is not the gate's CHANNEL_ID() 0x{channel} (WrongChannel)")
    if not (t[6] == era or (t[6] == prev_era and t[14] == era)):
        bad.append(f"its era 0x{t[6]} (last 0x{t[14]}) does not fit the gate's era() 0x{era} (WrongEra)")
    if (t[11], num[12], t[13]) != (cm, ct, tip_hash):
        bad.append(f"it starts at 0x{t[11]} / LEZ {num[12]}, not the gate's checkpoint 0x{cm} / LEZ {ct} (WrongStart)")
    if bin(num[3]).count("1") < threshold or num[3] >> size:
        bad.append(f"its signers 0x{num[3]:x} are not {threshold} of the {size} keys (BadSignerBitmap)")
    if num[7] != n:
        bad.append(f"its anchor is LEZ {num[7]}, not the picked {n}")
    if bad:
        raise Stop("page", f"the update to LEZ {n} would be refused at submit: " + "; ".join(bad) + f" ({work}): do not prove it")


def prep(a, rpc, now):
    st = load(os.path.join(a.dir, "state.json"), {"anchors": {}})
    try:
        p = W.decode_pending(W.call(rpc, a.gate, W.SEL_PENDING))
        halted = int(W.call(rpc, a.gate, SEL_HALTED), 16)
        disputed = int(W.words(W.call(rpc, a.gate, W.SEL_DISPUTE))[0], 16)
        ct = int(W.call(rpc, a.gate, SEL_TIP), 16)
        cm = word(rpc, a.gate, SEL_CHECKPOINT)
        channel = word(rpc, a.gate, W.SEL_CHANNEL)
        era = word(rpc, a.gate, W.SEL_ERA)
        image = word(rpc, a.gate, SEL_UPDATE_IMAGE)
        cfg = word(rpc, a.gate, SEL_CFG)
        vault = "0x" + word(rpc, a.gate, SEL_VAULT)[24:]
        g2 = word(rpc, vault, SEL_G2STATE)
    except Exception as e:  # noqa: BLE001
        raise Stop("page", f"ERROR reading the gate: {type(e).__name__}: {e}")
    if st.get("tip") != ct:
        st["tip"], st["tip_changed_at"] = ct, now
    info = {"checkpoint_tip": ct, "checkpoint_msg": "0x" + cm}
    save(os.path.join(a.dir, "state.json"), st)
    if halted:
        return "ok", "the gate is halted: nothing to prepare", info
    if disputed:
        return "ok", "a dispute is open on the gate: nothing to prepare until it is resolved", info
    if p["acceptedAt"]:
        return "ok", f"an update to LEZ {p['blockId']} is pending: nothing to prepare until it is finalized", info
    ready = [r for r in sorted(glob.glob(os.path.join(a.dir, "ready", "*", "pick.json")))
             if load(r, {}).get("from") == ct + 1]
    if ready and not a.force:
        n = load(ready[-1], {})["anchor"]
        return "warn", (f"the update to LEZ {n} (from {ct + 1}) is ready to prove: the owner's step, "
                        f"{os.path.join(os.path.dirname(ready[-1]), 'NEXT.txt')}"), dict(info, ready=os.path.dirname(ready[-1]))
    age = now - int(st.get("tip_changed_at", now))
    if age < a.min_hours * 3600 and not a.force and st.get("prepared_once"):
        return "ok", f"the checkpoint (LEZ {ct}) moved {age // 3600} h ago: the next update waits for {a.min_hours:g} h", info
    state = os.path.join(a.dir, "states", f"{ct}.bin")
    if not os.path.exists(state):
        raise Stop("page", f"no state file for the checkpoint LEZ {ct} ({state}): set-genesis for the first update, "
                           f"else the ready folder of the update that reached {ct} kept it")
    work = os.path.join(a.dir, "prep", time.strftime("%Y%m%dT%H%M%SZ", time.gmtime(now)))
    os.makedirs(work, exist_ok=True)
    pd = os.path.join(work, "p")
    cmd = [sys.executable, "-I", "-B", PREP, "--from", str(ct + 1), "--checkpoint-msg", "0x" + cm, "--out", pd,
           "--witness-bin", a.witness_bin]
    if a.posts:
        for f in a.posts:
            cmd += ["--posts", f]
        cmd += ["--lib", str(a.lib)]
    else:
        s = start_slot(a, st, cm)
        if s is None:
            raise Stop("page", f"the checkpoint post 0x{cm}'s L1 slot is unknown: set-genesis --msg 0x{cm} --slot <its "
                               f"slot>, or --start-slot")
        cmd += ["--node", a.node, "--slots", f"{s}:{s}", "--channel", channel, "--era", era]
    if a.cover is not None:
        cmd += ["--cover", str(a.cover)]
    try:
        run(cmd, os.path.join(work, "prep.log"))
    except Stop as e:
        log = text(os.path.join(work, "prep.log"))
        if "REFUSED" in log and any(m in log for m in WAIT_MARKS):  # posts not final yet: wait, not a page
            return "ok", f"no update to prepare yet ({e.line})", info
        raise
    pick = load(os.path.join(pd, "pick.json"), None)
    if pick is None or pick.get("from") != ct + 1:
        raise Stop("page", f"the prep wrote no pick for {ct + 1} ({pd})")
    n = int(pick["anchor"])
    blocks = os.path.join(a.dir, "blocks")
    os.makedirs(blocks, exist_ok=True)
    run([a.host, "scan", "--rpc", a.lez, "--dir", blocks, "--from", str(ct + 1), "--to", str(n + 3)],
        os.path.join(work, "scan.log"))
    u, uh = os.path.join(work, "u"), os.path.join(work, "uh")
    g = [a.l1sig, "update", "--state", state, "--dir", blocks, "--to", str(n), "--witness", os.path.join(pd, "w.bin"),
         "--out", u]
    if a.elf:
        g += ["--elf", a.elf, "--image-id", "0x" + image]
    run(g, os.path.join(work, "guest.log"))
    run([a.host, "update", "--failsafe", "--no-exec", "--rpc", a.lez, "--dir", blocks, "--state", state, "--to", str(n),
         "--out", uh], os.path.join(work, "host.log"))
    vj = text(os.path.join(u, "vault-journal.hex")).strip().lower()
    hj = text(os.path.join(uh, "journal.hex")).strip().lower()
    if W.bare(vj) != W.bare(hj):
        raise Stop("page", f"the guest's vault journal and outbound_host's differ ({work}): do not prove it")
    jw = W.words(vj)  # an ABI-encoded struct with dynamic members: word 0 its offset, then cfgId, prevState, newState
    if jw[1] != cfg:
        raise Stop("page", f"the journal's cfgId 0x{jw[1]} is not the gate's CFG_ID() 0x{cfg} ({work})")
    if jw[2] != g2:
        raise Stop("page", f"the journal's prevState 0x{jw[2]} is not the vault's g2State() 0x{g2}: the state file "
                           f"{state} is not the vault's ({work})")
    gj = W.bare(text(os.path.join(u, "journal.hex")).strip().lower())
    if not gj.startswith(W.bare(vj)) or len(gj) != len(W.bare(vj)) + 64 * TAIL_WORDS:
        raise Stop("page", f"the guest's journal is not its vault journal and the gate's {32 * TAIL_WORDS}-byte tail ({work})")
    check_tail(rpc, a.gate, W.words(gj[len(W.bare(vj)):]), n, channel, era, ct, cm, work)
    out = os.path.join(a.dir, "ready", f"{n:012d}")
    if os.path.exists(out):
        shutil.rmtree(out)
    os.makedirs(out)
    for src, name in [(os.path.join(u, "journal.hex"), "journal.hex"), (os.path.join(u, "vault-journal.hex"), "vault-journal.hex"),
                      (os.path.join(u, "run.txt"), "run.txt"), (os.path.join(pd, "w.bin"), "w.bin"),
                      (os.path.join(uh, "next-state.bin"), "next-state.bin"), (os.path.join(pd, "pick.json"), "pick.json")]:
        shutil.copy(src, os.path.join(out, name))
    os.makedirs(os.path.join(a.dir, "states"), exist_ok=True)
    shutil.copy(os.path.join(uh, "next-state.bin"), os.path.join(a.dir, "states", f"{n}.bin"))
    msg, slot = anchor_post(pd, n)
    if msg is not None:
        st["anchors"][msg] = slot
    st["prepared_once"] = True
    save(os.path.join(a.dir, "state.json"), st)
    name = f"update-{ct + 1}-{n}"
    with open(os.path.join(out, "NEXT.txt"), "w") as f:
        f.write(f"""Update LEZ {ct + 1}..{n} (anchor {n}, {pick['posts']} posts, {len(pick['signers'])} signers), prepared {iso(now)}.
Executor checks passed: guest vault journal = outbound_host's; cfgId = the gate's; prevState = the vault's g2State();
the journal's tail passes the gate's submit checks (committee, channel, era, start, signers) read now.
The owner's steps (RUNBOOK §7 steps 5-7):
  5. proof (Colab GPU): lez-bridge/outbound-l1sig/colab-prove.sh update {state} {blocks} {n} {out}/w.bin {name}
  6. submit:  cast send {a.gate} 'submit(bytes,bytes,(uint256,bytes32)[])' "$(cat {out}/journal.hex)" <out/{name}/wrap/seal.hex> "$(cat {out}/run.txt)"
  7. watch:   deploy/l1sig-watchd.py (its timer), then after the window and an OK:
              cast send {a.gate} 'finalize(bytes)' "$(cat {out}/vault-journal.hex)"
""")
    return "warn", (f"the update to LEZ {n} (from {ct + 1}, {pick['posts']} posts) is ready to prove: the owner's step, "
                    f"{out}/NEXT.txt"), dict(info, ready=out, anchor=n)


def main(argv=None, rpc=None, now=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("cmd", choices=["prep", "set-genesis", "status"])
    ap.add_argument("--dir", required=True)
    ap.add_argument("--rpc")
    ap.add_argument("--gate")
    ap.add_argument("--lez", help="a LEZ RPC (the loopback forwarder)")
    ap.add_argument("--node", help="a Logos Blockchain node's API (read-only)")
    ap.add_argument("--posts", action="append", help="instead of --node: collect files (rehearsals and tests)")
    ap.add_argument("--lib", type=int, help="with --posts: the LIB slot they were final at")
    ap.add_argument("--host", help="outbound_host")
    ap.add_argument("--l1sig", help="the l1sig host (lez-bridge/outbound-l1sig)")
    ap.add_argument("--witness-bin", help="l1sig-witness")
    ap.add_argument("--elf", help="outbound_guest_l1sig.bin (the deploy's; default: the host's own)")
    ap.add_argument("--start-slot", type=int)
    ap.add_argument("--watch-dir")
    ap.add_argument("--cover", type=int)
    ap.add_argument("--min-hours", type=float, default=0)
    ap.add_argument("--force", action="store_true", help="prepare even when one is ready or the checkpoint is recent")
    ap.add_argument("--tip", type=int)
    ap.add_argument("--state")
    ap.add_argument("--blocks", help="set-genesis: a folder of block-*.bin files to start U/blocks with")
    ap.add_argument("--msg")
    ap.add_argument("--slot", type=int)
    a = ap.parse_args(argv)
    os.makedirs(a.dir, exist_ok=True)
    if a.cmd == "set-genesis":
        if a.tip is None or not a.state or bool(a.msg) != (a.slot is not None):
            ap.error("set-genesis needs --tip and --state, and --msg with --slot or neither")
        os.makedirs(os.path.join(a.dir, "states"), exist_ok=True)
        shutil.copy(a.state, os.path.join(a.dir, "states", f"{a.tip}.bin"))
        if a.blocks:  # the genesis's own block files (l1sig genesis writes them beside state0.bin)
            os.makedirs(os.path.join(a.dir, "blocks"), exist_ok=True)
            for b in glob.glob(os.path.join(a.blocks, "block-*.bin")):
                shutil.copy(b, os.path.join(a.dir, "blocks", os.path.basename(b)))
        st = load(os.path.join(a.dir, "state.json"), {"anchors": {}})
        if a.msg:
            st["anchors"][W.bare(a.msg)] = a.slot
        save(os.path.join(a.dir, "state.json"), st)
        print(f"state file for the checkpoint LEZ {a.tip} kept" + (f"; the post 0x{W.bare(a.msg)} is at slot {a.slot}" if a.msg else ""))
        return 0
    if a.cmd == "status":
        s = load(os.path.join(a.dir, "status.json"), None)
        if s is None:
            print("no prep has run on this folder")
            return 2
        print(f"{s['level']} at {s['at']}: {s['line']}")
        return LEVELS.index(s["level"])
    need = ["rpc", "gate", "lez", "host", "l1sig", "witness_bin"]
    miss = [n for n in need if not getattr(a, n)]
    if miss or bool(a.node) == bool(a.posts) or (a.posts and a.lib is None):
        ap.error(f"prep needs --{', --'.join(n.replace('_', '-') for n in need)} and --node, or --posts with --lib"
                 + (f" (missing: {', '.join(miss)})" if miss else ""))
    with open(os.path.join(a.dir, "lock"), "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            print("l1sig-updater: another prep is running on this folder", file=sys.stderr)
            return 0
        now = int(time.time()) if now is None else now
        rpc = rpc or W.Rpc(a.rpc)
        try:
            level, line, info = prep(a, rpc, now)
        except Stop as e:
            level, line, info = e.level, e.line, {}
        save(os.path.join(a.dir, "status.json"), dict({"at": iso(now), "level": level, "line": line}, **info))
        with open(os.path.join(a.dir, "alarm"), "w") as f:
            f.write(level + "\n")
        with open(os.path.join(a.dir, "updater.log"), "a") as f:
            f.write(f"{iso(now)} {level} {line}\n")
        print(f"{level}: {line}")
        return LEVELS.index(level)


if __name__ == "__main__":
    sys.exit(main())
