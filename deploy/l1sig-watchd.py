# SPDX-License-Identifier: MIT OR Apache-2.0
"""l1sig-watchd: RUNBOOK §7 step 7 on a timer. Every INTERVAL it runs deploy/l1sig-watch.py on the L1SigGate's
pending update and says plainly whether the owner must act. Read-only, stdlib only; run with `python3 -I -B`. It
never calls `contest` or `finalize`, proves nothing and holds no key.

  l1sig-watchd.py tick      --dir W --rpc URL --gate ADDR (--node URL | --posts F ...) [--start-slot N]
                            [--page-hours 6] [--stale-hours 36] [--alert-cmd PATH]
  l1sig-watchd.py set-start --dir W --msg MSGID --slot N   the slot of the post with that MsgId (once, after the
                                                           deploy: the checkpoint's post, `checkpointMsg()`)
  l1sig-watchd.py status    --dir W
  l1sig-watchd.py print|install|uninstall --dir W --rpc URL --gate ADDR --node URL [--interval 10800] [...]

A tick reads the gate's `pending()`, `CONTEST_WINDOW()`, `checkpointTipId()`, `halted()` and `dispute()` (five
eth_calls).
With no pending update that is all it does. With one, it runs l1sig-watch.py --node over the final slots from the
update's start parent post (the previous update's anchor post) to the LIB, and every block above it. It learns
that slot itself: after an OK it records the slot of the pending update's anchor post, which the next update
starts from. Only the first update after the deploy needs `set-start` (or --start-slot). It finds the update's
`submit` transaction once (a log search back --lookback blocks, default 9000, about 30 h) and keeps it, so a long
window or a late finalize does not lose it.

Each tick writes W/status.json, W/alarm (ok | warn | page, as lc-handoff.sh writes run/alarm), one line in
W/watch.log and the check's whole output in W/last.txt; each check's files (its posts, any evidence) go in
W/runs/<journal digest>/<time>/, the newest 4 kept. The level:
  page  the check found a conflict (ALARM: prove the evidence and contest while the window is open), could not run
        (ERROR, or the start slot is unknown), is still INCOMPLETE with --page-hours or less of the window left,
        found the window closed with no OK, a dispute is open (read from the gate on every tick), or the gate is
        halted;
  warn  INCOMPLETE with more time left (normal early in a window: posts are not final yet); the window is closed
        after an OK (the owner's `finalize` is open: run the check once more just before it, RUNBOOK §7); no
        update accepted for --stale-hours (withdrawals past the checkpoint tip wait for one);
  ok    otherwise.
On a page, and on a level that changed, --alert-cmd runs as `CMD LEVEL MESSAGE` (30 s at most): a notifier.

The launchd job (print, the default, writes nothing): <PREFIX>.l1sig-watch.<NAME> runs a tick every --interval
seconds (default 3 h: a 24 h window gets about 8 looks, and a conflict found leaves time to prove and contest)
and once when loaded. install refuses a path under /Volumes, a URL carrying a query or user info (a key: the
plist must hold none) and an interval under 900 s. Logs: W/launchd.console.
Exit: 0 ok, 1 warn, 2 page (a tick); 2 usage.
"""
import argparse
import fcntl
import glob
import importlib.util
import io
import json
import os
import shutil
import subprocess
import sys
import time
from contextlib import redirect_stderr, redirect_stdout
from urllib.parse import urlsplit

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("l1sig_watch", os.path.join(HERE, "l1sig-watch.py"))
W = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(W)

SEL_TIP = "b4c10d75"     # checkpointTipId(), from `cast sig` (vault/src/L1SigGate.sol)
SEL_HALTED = "b9b8af0b"  # halted()
LEVELS = ("ok", "warn", "page")
KEEP_RUNS = 4


def iso(t):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))


def hours(s):
    s = int(s)
    return f"{s // 3600} h {s % 3600 // 60} min" if s >= 0 else f"-{-s // 3600} h {-s % 3600 // 60} min"


def load_state(d):
    try:
        with open(os.path.join(d, "state.json")) as f:
            return json.load(f)
    except FileNotFoundError:
        return {"anchors": {}, "digests": {}}


def save_json(path, obj):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(obj, f, indent=1)
    os.replace(tmp, path)


def anchor_slot(run_dir, msg_id):
    """The L1 slot of the post with `msg_id` among the posts a check read, or None."""
    for path in sorted(glob.glob(os.path.join(run_dir, "*.json"))):
        try:
            with open(path) as f:
                d = json.load(f)
        except (OSError, ValueError):
            continue
        for p in d.get("posts") or []:
            if W.bare(p.get("msg_id")) == W.bare(msg_id) and p.get("l1_slot") is not None:
                return int(p["l1_slot"])
    return None


def prune(parent, keep=KEEP_RUNS):
    runs = sorted(glob.glob(os.path.join(parent, "*")))
    for old in runs[:-keep]:
        shutil.rmtree(old, ignore_errors=True)


def check(a, rpc, now, start, run_dir, submit_tx=None):
    """l1sig-watch.py in process (its main, on the same rpc) -> (exit code, its output)."""
    argv = ["--rpc", a.rpc, "--gate", a.gate, "--out", run_dir]
    if submit_tx:  # found once per pending update: a log search reaches back only --lookback blocks
        argv += ["--submit-tx", submit_tx]
    if a.posts:
        for p in a.posts:
            argv += ["--posts", p]
    else:
        argv += ["--node", a.node, "--slots", f"{start}:{start}"]  # the check fills windows from it up to the LIB
    o, e = io.StringIO(), io.StringIO()
    with redirect_stdout(o), redirect_stderr(e):
        try:
            rc = W.main(argv, rpc=rpc, now=now)
        except SystemExit as x:  # argparse
            rc = 2 if x.code else 0
    return rc, (o.getvalue() + e.getvalue()).strip()


def tick(a, rpc=None, now=None):
    os.makedirs(a.dir, exist_ok=True)
    with open(os.path.join(a.dir, "lock"), "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            print("l1sig-watchd: another tick is running on this folder", file=sys.stderr)
            return 0
        return _tick(a, rpc, now)


def _tick(a, rpc, now):
    now = int(time.time()) if now is None else now
    rpc = rpc or W.Rpc(a.rpc)
    st = load_state(a.dir)
    prev = st.get("level", "ok")
    level, line, full, extra = "ok", "", "", {}
    try:
        p = W.decode_pending(W.call(rpc, a.gate, W.SEL_PENDING))
        window = int(W.call(rpc, a.gate, W.SEL_CONTEST_WINDOW), 16)
        tip = int(W.call(rpc, a.gate, SEL_TIP), 16)
        halted = int(W.call(rpc, a.gate, SEL_HALTED), 16)
        dispute = [int(x, 16) for x in W.words(W.call(rpc, a.gate, W.SEL_DISPUTE))]  # at, blockId, pendingHash, kind
    except Exception as e:  # noqa: BLE001: a gate that cannot be read is a page, never an ok
        p, level, line = None, "page", f"ERROR reading the gate: {type(e).__name__}: {e}"
    if p is not None:
        if st.get("tip") != tip:
            st["tip"], st["tip_changed_at"] = tip, now
        since = now - int(st.get("tip_changed_at", now))
        extra = {"checkpoint_tip": tip, "tip_unchanged_for_s": since}
        if p["acceptedAt"] == 0:
            line = f"no pending update; checkpoint tip LEZ {tip}"
            if since > a.stale_hours * 3600:
                level, line = "warn", (f"no update accepted for {hours(since)} (checkpoint tip LEZ {tip}): "
                                       f"withdrawals past it wait for the next update (RUNBOOK §7 steps 1-6)")
        else:
            digest = W.bare(p["journalDigest"])
            left = p["acceptedAt"] + window - now
            rec = st["digests"].setdefault(digest, {"first_seen": now, "block": p["blockId"], "last_ok": None})
            extra.update(pending_block=p["blockId"], digest="0x" + digest, window_left_s=left,
                         accepted_at=iso(p["acceptedAt"]), finalizable_at=iso(p["acceptedAt"] + window))
            start = st["anchors"].get(W.bare(p["startParent"]), a.start_slot)
            if start is None and not a.posts:
                level, line = "page", (f"cannot watch the pending update to LEZ {p['blockId']}: the slot of its start "
                                       f"parent post 0x{W.bare(p['startParent'])} is unknown (l1sig-watchd.py "
                                       f"set-start --dir {a.dir} --msg 0x{W.bare(p['startParent'])} --slot <its L1 "
                                       f"slot>); window {hours(left)} left")
            else:
                parent = os.path.join(a.dir, "runs", digest[:16])
                run_dir = os.path.join(parent, time.strftime("%Y%m%dT%H%M%SZ", time.gmtime(now)))
                os.makedirs(run_dir, exist_ok=True)
                if not rec.get("submit_tx"):
                    try:
                        rec["submit_tx"] = W.find_submit(rpc, a.gate, p["journalDigest"], a.lookback)
                    except Exception:  # noqa: BLE001: the check searches again and says why
                        pass
                rc, full = check(a, rpc, now, start, run_dir, rec.get("submit_tx"))
                first = full.splitlines()[0] if full else f"exit {rc}, no output"
                rec["last"], rec["last_at"] = rc, now
                extra.update(check_exit=rc, run_dir=run_dir)
                if rc == 0:
                    rec["last_ok"] = now
                    s = anchor_slot(run_dir, p["anchorMsgId"])
                    if s is not None:  # where the next update's run starts
                        st["anchors"][W.bare(p["anchorMsgId"])] = s
                    if left <= 0:
                        level, line = "warn", (f"{first} -- the window is closed and the check is OK: the owner's "
                                               f"finalize is open (run the check once more just before it)")
                    else:
                        line = first
                elif rc == 1:
                    ev = sorted(glob.glob(os.path.join(run_dir, "evidence-*.json")))
                    level, line = "page", f"{first} -- evidence: {', '.join(ev) or 'none written'}"
                elif rc == 3:
                    level = "page" if left <= a.page_hours * 3600 else "warn"
                    line = first if level == "warn" else f"{first} -- still INCOMPLETE with {hours(left)} left"
                else:
                    level, line = "page", f"ERROR from the check (exit {rc}): {full.splitlines()[-1] if full else ''}"
                if left <= 0 and rc != 0:
                    level, line = "page", f"the contest window is CLOSED and the last check is not OK: {line}"
                prune(parent)
        if dispute[0]:  # read here, whatever the check's result: finalize reverts while it is open
            kind = {4: "a fork alarm", 3: "a conflicting checkpoint"}.get(dispute[3], f"kind {dispute[3]}")
            level, line = "page", (f"a DISPUTE is open on the gate ({kind}, opened {iso(dispute[0])}, LEZ {dispute[1]}): "
                                   f"finalize reverts until it is resolved; {line}")
        if halted:
            level, line = "page", f"the gate is HALTED; {line}"
    st["level"], st["at"] = level, now
    save_json(os.path.join(a.dir, "state.json"), st)
    save_json(os.path.join(a.dir, "status.json"), dict({"at": iso(now), "level": level, "line": line}, **extra))
    with open(os.path.join(a.dir, "alarm"), "w") as f:
        f.write(level + "\n")
    with open(os.path.join(a.dir, "last.txt"), "w") as f:
        f.write(f"{iso(now)} {level}: {line}\n\n{full}\n")
    with open(os.path.join(a.dir, "watch.log"), "a") as f:
        f.write(f"{iso(now)} {level} {line}\n")
    print(f"{level}: {line}")
    if a.alert_cmd and (level == "page" or level != prev):
        try:
            subprocess.run([a.alert_cmd, level, line], timeout=30, check=False)
        except (OSError, subprocess.SubprocessError) as e:
            print(f"l1sig-watchd: alert command failed: {e}", file=sys.stderr)
    return LEVELS.index(level)


def set_start(a):
    os.makedirs(a.dir, exist_ok=True)
    st = load_state(a.dir)
    st["anchors"][W.bare(a.msg)] = a.slot
    save_json(os.path.join(a.dir, "state.json"), st)
    print(f"the post 0x{W.bare(a.msg)} is at L1 slot {a.slot}: an update starting from it is watched from there")
    return 0


def status(a):
    try:
        with open(os.path.join(a.dir, "status.json")) as f:
            s = json.load(f)
    except FileNotFoundError:
        print("no tick has run on this folder")
        return 2
    print(f"{s['level']} at {s['at']}: {s['line']}")
    for k in ("pending_block", "finalizable_at", "window_left_s", "check_exit", "run_dir", "checkpoint_tip"):
        if k in s:
            print(f"  {k}: {hours(s[k]) if k == 'window_left_s' else s[k]}")
    return LEVELS.index(s["level"])


# --- launchd ---------------------------------------------------------------------------------------------------

def x(s):
    return str(s).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def refuse_url(name, url):
    u = urlsplit(url)
    if u.scheme not in ("http", "https") or not u.hostname:
        sys.exit(f"l1sig-watchd: {name} {url!r} is not an http(s) URL")
    if u.query or u.username or u.password or u.fragment:
        sys.exit(f"l1sig-watchd: {name} carries a query or user info (a key?): the plist must hold none; "
                 f"put a keyless URL here, or run a local forwarder")


def plist(a, label):
    me = os.path.abspath(__file__)
    args = ["/usr/bin/python3", "-I", "-B", me, "tick", "--dir", a.dir, "--rpc", a.rpc, "--gate", a.gate,
            "--node", a.node, "--page-hours", str(a.page_hours), "--stale-hours", str(a.stale_hours)]
    if a.start_slot is not None:
        args += ["--start-slot", str(a.start_slot)]
    if a.alert_cmd:
        args += ["--alert-cmd", a.alert_cmd]
    console = os.path.join(a.dir, "launchd.console")
    return f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- written by deploy/l1sig-watchd.py: a tick every {a.interval} s, and at load -->
<plist version="1.0">
<dict>
\t<key>Label</key><string>{x(label)}</string>
\t<key>ProgramArguments</key>
\t<array>{''.join(f'<string>{x(s)}</string>' for s in args)}</array>
\t<key>EnvironmentVariables</key>
\t<dict><key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string></dict>
\t<key>RunAtLoad</key><true/>
\t<key>StartInterval</key><integer>{a.interval}</integer>
\t<key>WorkingDirectory</key><string>{x(a.dir)}</string>
\t<key>StandardOutPath</key><string>{x(console)}</string>
\t<key>StandardErrorPath</key><string>{x(console)}</string>
\t<key>ProcessType</key><string>Background</string>
</dict>
</plist>
"""


def launchd(a):
    a.dir = os.path.abspath(a.dir)
    label = f"{a.prefix}.l1sig-watch.{a.name or os.path.basename(a.dir)}"
    agents = a.agents or os.path.expanduser("~/Library/LaunchAgents")
    path = os.path.join(agents, label + ".plist")
    dom = f"gui/{os.getuid()}"
    if a.cmd == "uninstall":
        if os.path.exists(path):
            subprocess.run([a.launchctl, "bootout", f"{dom}/{label}"], capture_output=True)
            os.remove(path)
            print(f"removed {label}")
        return 0
    for name in ("rpc", "gate", "node"):
        if not getattr(a, name):
            sys.exit(f"l1sig-watchd: {a.cmd} needs --{name}")
    refuse_url("--rpc", a.rpc)
    refuse_url("--node", a.node)
    for p in (a.dir, os.path.abspath(__file__), a.alert_cmd or ""):
        if p.startswith("/Volumes/"):
            sys.exit(f"l1sig-watchd: {p} is on an external volume: launchd jobs cannot read it (macOS privacy rules)")
    if a.alert_cmd and not os.access(a.alert_cmd, os.X_OK):
        sys.exit(f"l1sig-watchd: --alert-cmd {a.alert_cmd} is not an executable file")
    if a.interval < 900:
        sys.exit(f"l1sig-watchd: --interval {a.interval}: give seconds, at least 900")
    text = plist(a, label)
    if a.cmd == "print":
        print(f"# {path}")
        print(text, end="")
        return 0
    os.makedirs(agents, exist_ok=True)
    os.makedirs(a.dir, exist_ok=True)
    with open(path, "w") as f:
        f.write(text)
    if subprocess.run(["plutil", "-lint", "-s", path]).returncode != 0:
        os.remove(path)
        sys.exit("l1sig-watchd: bad plist")
    subprocess.run([a.launchctl, "bootout", f"{dom}/{label}"], capture_output=True)
    if subprocess.run([a.launchctl, "bootstrap", dom, path]).returncode != 0:
        sys.exit(f"l1sig-watchd: bootstrap {label} failed")
    print(f"loaded {label}: a tick now and every {a.interval} s; status: l1sig-watchd.py status --dir {a.dir}")
    return 0


def main(argv=None, rpc=None, now=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("cmd", nargs="?", default="print", choices=["tick", "set-start", "status", "print", "install",
                                                                 "uninstall"])
    ap.add_argument("--dir", required=True, help="the watcher's folder")
    ap.add_argument("--rpc")
    ap.add_argument("--gate")
    ap.add_argument("--node", help="a Logos Blockchain node's API (read-only)")
    ap.add_argument("--posts", action="append", help="instead of --node: collect files (rehearsals and tests)")
    ap.add_argument("--start-slot", type=int, help="the start parent post's L1 slot, when state does not have it")
    ap.add_argument("--page-hours", type=float, default=6)
    ap.add_argument("--stale-hours", type=float, default=36)
    ap.add_argument("--lookback", type=int, default=9000, help="Sepolia blocks to search for the submit (once per update)")
    ap.add_argument("--alert-cmd")
    ap.add_argument("--msg")
    ap.add_argument("--slot", type=int)
    ap.add_argument("--interval", type=int, default=10800)
    ap.add_argument("--name")
    ap.add_argument("--prefix", default="local.lez-bridge")
    ap.add_argument("--agents", help="the LaunchAgents folder (tests)")
    ap.add_argument("--launchctl", default="launchctl")
    a = ap.parse_args(argv)
    if a.cmd == "tick":
        if not (a.rpc and a.gate) or bool(a.node) == bool(a.posts):
            ap.error("tick needs --rpc, --gate and one of --node or --posts")
        return tick(a, rpc=rpc, now=now)
    if a.cmd == "set-start":
        if not a.msg or a.slot is None:
            ap.error("set-start needs --msg and --slot")
        return set_start(a)
    if a.cmd == "status":
        return status(a)
    return launchd(a)


if __name__ == "__main__":
    sys.exit(main())
