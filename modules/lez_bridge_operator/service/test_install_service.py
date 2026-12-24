# SPDX-License-Identifier: MIT OR Apache-2.0
"""Offline tests of install-service.sh (install_service.py) and service-run.sh:
`python3 -I -B modules/lez_bridge_operator/service/test_install_service.py`. Stdlib unittest, Python 3.9 or later.

launchctl and systemctl are fakes that log their calls and load nothing; logosctl is a fake daemon (a bash stand-in
that answers daemon start / status / stop, module load and call); every file lives in a throwaway folder. plutil
lints the plists on macOS, systemd-analyze checks the units where it exists."""
import contextlib
import importlib.util
import io
import json
import os
import plistlib
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("install_service", os.path.join(HERE, "install_service.py"))
svc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(svc)

UID = os.geteuid()
PW_MARKER = "pw-MARKER-7731"  # a stand-in password's content: must never show anywhere

FAKE_LAUNCHCTL = r"""#!/bin/bash
S=$(dirname "$0")/../launchd-state; mkdir -p "$S"
echo "$*" >> "$S/calls.log"
case $1 in
  print) [ -f "$S/loaded-${2##*/}" ] || exit 113; printf '\tstate = running\n\tpid = 4242\n\truns = 1\n' ;;
  bootstrap) l=$(basename "$3" .plist); [ -f "$S/loaded-$l" ] && exit 37; touch "$S/loaded-$l" ;;
  bootout) [ -f "$S/loaded-${2##*/}" ] || exit 113; rm -f "$S/loaded-${2##*/}" ;;
  *) exit 64 ;;
esac
"""

FAKE_SYSTEMCTL = r"""#!/bin/bash
S=$(dirname "$0")/../systemd-state; mkdir -p "$S"
echo "$*" >> "$S/calls.log"
exit 0
"""

# A fake logosctl: `daemon start` stays in the foreground until a `daemon stop` (or SIGTERM) and exits 0; FAKE_DIR
# switches: die-before-ready (exit 1 at once), fail-load-<m> (that load fails once), slow-<m> (that load takes 30 s),
# refuse-<method> (the call answers success:false once).
FAKE_LOGOSCTL = r"""#!/bin/bash
F=${FAKE_DIR:?}
shift 2   # --config-dir D
echo "$*" >> "$F/calls.log"
case "$1 $2" in
  "daemon start")
    [ -f "$F/die-before-ready" ] && exit 1
    echo $$ > "$F/daemon.pid"
    trap 'echo TERM >> "$F/calls.log"; rm -f "$F/ready"; exit 0' TERM
    ( sleep 0.3; touch "$F/ready" ) &
    while [ ! -f "$F/stop-request" ]; do sleep 0.1; done
    rm -f "$F/stop-request" "$F/ready"; exit 0 ;;
  "daemon status")
    [ -f "$F/ready" ] && kill -0 "$(cat "$F/daemon.pid" 2>/dev/null)" 2>/dev/null && exit 0; exit 1 ;;
  "daemon stop")
    touch "$F/stop-request"; p=$(cat "$F/daemon.pid")
    for i in $(seq 1 50); do kill -0 "$p" 2>/dev/null || exit 0; sleep 0.1; done; exit 1 ;;
  "module load")
    [ -f "$F/slow-$3" ] && sleep 30
    if [ -f "$F/fail-load-$3" ]; then rm -f "$F/fail-load-$3"; echo "Error: module $3 not found"; exit 3; fi
    echo "Loaded $3"; exit 0 ;;
  call*)
    if [ -f "$F/refuse-$3" ]; then rm -f "$F/refuse-$3"
      echo "{\"method\":\"$3\",\"module\":\"$2\",\"result\":\"{\\\"success\\\":false,\\\"error\\\":\\\"dry_run is on\\\"}\",\"status\":\"ok\"}"; exit 0; fi
    echo "{\"method\":\"$3\",\"module\":\"$2\",\"result\":\"{\\\"success\\\":true}\",\"status\":\"ok\"}"; exit 0 ;;
esac
exit 64
"""


def read(path):
    with open(path) as f:
        return f.read()


def write(path, text, mode=0o644):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)
    os.chmod(path, mode)
    return path


class World:
    """A throwaway folder with a fake logosctl, a session per role and the fakes for launchctl and systemctl."""

    def __init__(self, t):
        self.t = t
        self.bin = os.path.join(t, "bin")
        self.logosctl = write(os.path.join(self.bin, "logosctl"), FAKE_LOGOSCTL, 0o755)
        write(os.path.join(self.bin, "launchctl"), FAKE_LAUNCHCTL, 0o755)
        write(os.path.join(self.bin, "systemctl"), FAKE_SYSTEMCTL, 0o755)
        self.agents = os.path.join(t, "agents")
        self.home = os.path.join(t, "home")
        os.makedirs(self.home)
        self.tmp = "/tmp"  # short: the daemon's sockets ($TMPDIR/logos_<module>_<id>) must fit sun_path

    def session(self, role, cfg=None, modules=None, name=None):
        d = os.path.join(self.t, name or role)
        mods = modules if modules is not None else {
            "watch": ["eth_rpc_module", "lez_bridge_operator"],
            "relay": ["lez_core", "eth_rpc_module", "lez_bridge_operator"],
            "follower": ["lez_core", "beacon_api_module", "lez_light_client"]}[role]
        for m in mods:
            os.makedirs(os.path.join(d, "modules", m), exist_ok=True)
        if cfg is not None:
            mod, fname = ("lez_light_client", "job-config.json") if role == "follower" else ("lez_bridge_operator", "config.json")
            write(os.path.join(d, "data", mod, "0123456789ab", fname), json.dumps(cfg))
        return d

    def pw(self, name="pw", mode=0o600):
        return write(os.path.join(self.t, "secrets", name), PW_MARKER + "\n", mode)

    def role_file(self, role, config_dir, label=None, **extra):
        vals = {"ROLE": role, "LABEL": label or "local.lez-bridge.test-" + role, "LOGOSCTL": self.logosctl,
                "CONFIG_DIR": config_dir, "SERVICE_HOME": self.home, "TMPDIR": self.tmp}
        vals.update(extra)
        lines = [f"{k}={v}" for k, v in vals.items()]
        return write(os.path.join(self.t, f"{role}-{len(os.listdir(self.t))}.conf"), "\n".join(lines) + "\n")

    def main(self, *args, kind="launchd"):
        out, err = io.StringIO(), io.StringIO()
        stdin, sys.stdin = sys.stdin, io.StringIO("")  # not a terminal: install and uninstall need --yes
        argv = list(args) + ["--kind", kind, "--agents", self.agents, "--domain", f"gui/{UID}",
                             "--launchctl", os.path.join(self.bin, "launchctl"),
                             "--systemctl", os.path.join(self.bin, "systemctl")]
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                rc = svc.main(argv, environ={"TMPDIR": self.tmp})
        finally:
            sys.stdin = stdin
        return rc, out.getvalue(), err.getvalue()

    def calls(self, kind="launchd"):
        p = os.path.join(self.t, f"{kind}-state", "calls.log")
        return read(p).splitlines() if os.path.exists(p) else []


WATCH = {"chain_id": 11155111, "jobs": {"noop": {"interval_s": 5, "autostart": True}}}


def relay_cfg(pw, **jobs):
    j = {"claim_relay": {"interval_s": 15, "autostart": True,
                         "relay": {"cli": "/usr/bin/true", "wallet_config": "/usr/bin/true"}}}
    j.update(jobs)
    return {"chain_id": 11155111, "jobs": j, "password_file": pw}


def follower_cfg(pw=None, dry_run=False):
    w = {"config_path": "/usr/bin/true", "storage_path": "/usr/bin/true"}
    if pw:
        w["password_file"] = pw
    return {"program": "x", "instance": "0x00", "operator": "Public/x", "wallet": w, "dry_run": dry_run}


class Base(unittest.TestCase):
    def setUp(self):
        self.t = os.path.realpath(tempfile.mkdtemp(prefix="svc-test-"))
        self.w = World(self.t)

    def tearDown(self):
        shutil.rmtree(self.t, ignore_errors=True)

    def refused(self, role_file, pattern, *more, kind="launchd", cmd="print"):
        rc, out, err = self.w.main(cmd, role_file, *more, kind=kind)
        self.assertEqual(rc, 1, f"accepted: {out}{err}")
        self.assertIn("refused:", err)
        self.assertRegex(err, pattern)
        self.assertNotIn(PW_MARKER, out + err)
        return err


class Rendering(Base):
    def rendered(self, role, kind, cfg, **extra):
        d = self.w.session(role, cfg)
        rc, out, err = self.w.main("print", self.w.role_file(role, d, **extra), kind=kind)
        self.assertEqual(rc, 0, err)
        return d, out

    def files_in(self, out):
        """{path: text} of the files print shows in full."""
        files, cur = {}, None
        for line in out.splitlines(keepends=True):
            if line.startswith("# ---- "):
                cur = None
                head = line[7:].strip()
                if head.endswith(")") and " (mode " in head:
                    cur = head.split(" (mode ")[0]
                    files[cur] = ""
                continue
            if cur is not None:
                files[cur] += line
        return files

    def test_each_role_renders_for_launchd_and_systemd_with_no_secret(self):
        pw = self.w.pw()
        cfgs = {"watch": WATCH, "relay": relay_cfg(pw), "follower": follower_cfg(self.w.pw("fpw"))}
        steps = {"watch": ["load eth_rpc_module", "call eth_rpc_module set_network_scope both", "load lez_bridge_operator"],
                 "relay": ["load lez_core", "load lez_bridge_operator"],
                 "follower": ["load lez_core", "load lez_light_client", "call lez_light_client lc_start"]}
        for role, cfg in cfgs.items():
            for kind in ("launchd", "systemd"):
                with self.subTest(role=role, kind=kind):
                    shutil.rmtree(os.path.join(self.t, role), ignore_errors=True)
                    d, out = self.rendered(role, kind, cfg)
                    files = self.files_in(out)
                    conf = files[os.path.join(d, "service", "service.conf")]
                    self.assertEqual([ln[5:] for ln in conf.splitlines() if ln.startswith("STEP=")], steps[role])
                    for path, text in files.items():
                        self.assertNotIn(PW_MARKER, text, path)
                        self.assertNotIn(os.path.join(self.t, "secrets"), text, f"a password path in {path}")
                        self.assertNotRegex(text, svc.SECRETISH, path)
                    self.assertNotIn(os.path.join(self.t, "secrets"), out.split("# checked:")[0])
                    agent = os.path.join(self.w.agents, f"local.lez-bridge.test-{role}." + ("plist" if kind == "launchd" else "service"))
                    text = files[agent]
                    if kind == "launchd":
                        p = plistlib.loads(text.encode())
                        self.assertEqual(p["Label"], f"local.lez-bridge.test-{role}")
                        self.assertEqual(p["ProgramArguments"], ["/bin/bash", os.path.join(d, "service", "service-run.sh"),
                                                                 os.path.join(d, "service", "service.conf")])
                        self.assertEqual(p["KeepAlive"], {"SuccessfulExit": False})
                        self.assertEqual((p["ThrottleInterval"], p["ExitTimeOut"], p["RunAtLoad"]), (30, 30, True))
                        self.assertEqual(set(p["EnvironmentVariables"]), {"HOME", "TMPDIR", "PATH"})
                        self.assertEqual(p["EnvironmentVariables"]["TMPDIR"], self.w.tmp)
                        self.assertNotIn("AbandonProcessGroup", p)
                        if shutil.which("plutil"):
                            f = write(os.path.join(self.t, "lint.plist"), text)
                            self.assertEqual(subprocess.run(["plutil", "-lint", "-s", f]).returncode, 0)
                    else:
                        lines = text.splitlines()
                        for want in ("Restart=on-failure", "RestartSec=30", "KillMode=mixed", "TimeoutStopSec=30",
                                     "StartLimitIntervalSec=0", "WantedBy=default.target", "Type=simple",
                                     f'Environment="TMPDIR={self.w.tmp}"'):
                            self.assertIn(want, lines)
                        self.assertIn(f'ExecStart=/bin/bash "{d}/service/service-run.sh" "{d}/service/service.conf"', lines)
                        if shutil.which("systemd-analyze"):
                            f = write(os.path.join(self.t, f"local.lez-bridge.test-{role}.service"), text)
                            r = subprocess.run(["systemd-analyze", "--user", "verify", f], capture_output=True, text=True)
                            self.assertNotIn("Unknown", r.stderr)

    def test_odd_characters_are_escaped(self):
        d = self.w.session("watch", WATCH, name="a&b <c> d")
        rc, out, err = self.w.main("print", self.w.role_file("watch", d))
        self.assertEqual(rc, 0, err)
        plist = self.files_in(out)[os.path.join(self.w.agents, "local.lez-bridge.test-watch.plist")]
        self.assertIn("a&amp;b &lt;c&gt; d", plist)
        self.assertEqual(plistlib.loads(plist.encode())["WorkingDirectory"], d)
        rc, out, err = self.w.main("print", self.w.role_file("watch", d), kind="systemd")
        unit = self.files_in(out)[os.path.join(self.w.agents, "local.lez-bridge.test-watch.service")]
        self.assertIn(f'ExecStart=/bin/bash "{d}/service/service-run.sh"', unit)
        ctl = self.files_in(out)[os.path.join(d, "service", "ctl")]
        self.assertIn("'" + d + "'", ctl)

    def test_settings_and_throttle_reach_both_templates(self):
        d, out = self.rendered("watch", "launchd", WATCH, THROTTLE="45", STOP_TIMEOUT="20", STEP_RETRY="60")
        p = plistlib.loads(self.files_in(out)[os.path.join(self.w.agents, "local.lez-bridge.test-watch.plist")].encode())
        self.assertEqual((p["ThrottleInterval"], p["ExitTimeOut"]), (45, 20))
        self.assertIn("STEP_RETRY=60", self.files_in(out)[os.path.join(d, "service", "service.conf")])

    def test_print_writes_nothing(self):
        d, _ = self.rendered("watch", "launchd", WATCH)
        self.assertFalse(os.path.exists(self.w.agents))
        self.assertFalse(os.path.exists(os.path.join(d, "service")))
        self.assertEqual(self.w.calls(), ["print gui/%d/local.lez-bridge.test-watch" % UID])


class RoleFileRefusals(Base):
    def setUp(self):
        super().setUp()
        self.d = self.w.session("watch", WATCH)

    def test_keys_and_values(self):
        rf = self.w.role_file("watch", self.d)
        with open(rf, "a") as f:
            f.write("PASSWORD=not-a-real-one\n")
        self.refused(rf, "a password is never a setting")
        self.refused(write(os.path.join(self.t, "x.conf"), read(self.w.role_file("watch", self.d)) + "COLOR=red\n"),
                     "unknown key COLOR")
        self.refused(write(os.path.join(self.t, "y.conf"), read(self.w.role_file("watch", self.d)) + "ROLE=relay\n"),
                     "ROLE is given twice")
        self.refused(write(os.path.join(self.t, "z.conf"), "ROLE=watch\n"), "has no LABEL")
        self.refused(write(os.path.join(self.t, "n.conf"), "just a line\n"), "not KEY=VALUE")
        self.refused(self.w.role_file("watcher", self.d), "ROLE=watcher: one of")
        self.refused(self.w.role_file("watch", self.d, SERVICE_HOME=os.path.join(self.t, "my-password-dir")), "looks like a secret")

    def test_labels(self):
        for bad in ("", "watch", "local..x", "local.lez/x.y", "local.lez bridge.x", "-local.x.y", "a." * 60 + "b"):
            with self.subTest(label=bad):
                rf = self.w.role_file("watch", self.d, label=bad or " ")
                self.refused(rf, "LABEL=|has no LABEL")

    def test_paths_and_numbers(self):
        self.refused(self.w.role_file("watch", "relative/dir"), "give an absolute path")
        for ch in ("$", "%", '"', "\\", "`"):
            with self.subTest(ch=ch):
                self.refused(self.w.role_file("watch", self.d + ch + "x"), "a path with a quote")
        for k, v in (("THROTTLE", "5"), ("THROTTLE", "abc"), ("STOP_TIMEOUT", "301"), ("STEP_TIMEOUT", "9"),
                     ("STEP_RETRY", "29"), ("THROTTLE", "-1")):
            with self.subTest(k=k, v=v):
                self.refused(self.w.role_file("watch", self.d, **{k: v}), f"{k}={v}: give whole seconds")


class InstallRefusals(Base):
    def test_external_volumes_and_protected_folders_after_realpath(self):
        d = self.w.session("watch", WATCH)
        link = os.path.join(self.t, "looks-internal")
        os.symlink("/Volumes/ext/session", link)
        err = self.refused(self.w.role_file("watch", link), "CONFIG_DIR .* is on an external volume")
        self.assertIn("(= /Volumes/ext/session)", err)
        self.refused(self.w.role_file("watch", "/Volumes/ext/s"), "external volume")
        docs = os.path.join(self.t, "docs-link")
        os.symlink(os.path.join(svc.account_home(), "Documents", "no-such-session"), docs)
        self.refused(self.w.role_file("watch", docs), r"is in ~/Documents: launchd jobs cannot read it")
        # a path in the stored config (a step binary, a wallet file): the same
        cfg = {"chain_id": 1, "jobs": {"noop": {"interval_s": 5, "autostart": True},
                                       "outbound_prep": {"interval_s": 60, "l1sig": "/Volumes/ext/bin/l1sig"}}}
        d2 = self.w.session("watch", cfg, name="w2")
        self.refused(self.w.role_file("watch", d2), r"config.json jobs.outbound_prep.l1sig /Volumes/ext/bin/l1sig is on an external volume")
        # systemd (Linux) has no such rule
        rc, out, err = self.w.main("print", self.w.role_file("watch", d2), kind="systemd")
        self.assertEqual(rc, 0, err)

    def test_logosctl_folders_modules_daemon_and_socket(self):
        d = self.w.session("watch", WATCH)
        rf = self.w.role_file("watch", d)
        os.chmod(self.w.logosctl, 0o644)
        self.refused(rf, "LOGOSCTL=.*: not an executable file")
        os.chmod(self.w.logosctl, 0o755)
        self.refused(self.w.role_file("watch", os.path.join(self.t, "nope")), "CONFIG_DIR=.*: no such folder")
        d2 = self.w.session("watch", WATCH, modules=["lez_bridge_operator"], name="nomods")
        self.refused(self.w.role_file("watch", d2), "eth_rpc_module is not installed in .*the service installs nothing")
        d3 = self.w.session("follower", follower_cfg(), modules=["lez_core", "lez_light_client"], name="nobeacon")
        self.refused(self.w.role_file("follower", d3), "beacon_api_module is not installed")
        write(os.path.join(d, "daemon", "state.json"), json.dumps({"pid": os.getpid()}))
        self.refused(rf, rf"a daemon runs in .* now \(pid {os.getpid()}\)")
        write(os.path.join(d, "daemon", "state.json"), json.dumps({"pid": 999999}))  # a stale state file is fine
        self.assertEqual(self.w.main("print", rf)[0], 0)
        long_tmp = os.path.join(self.t, "t" * 70)
        os.makedirs(long_tmp)
        self.refused(self.w.role_file("watch", d, TMPDIR=long_tmp), r"TMPDIR=.* is too long: .* shorter than 104 bytes")
        self.refused(self.w.role_file("watch", d, TMPDIR=long_tmp), r"shorter than 108 bytes", kind="systemd")
        ok_tmp = os.path.join("/tmp", "t" * 20)  # 25 + 39 bytes: fits
        os.makedirs(ok_tmp, exist_ok=True)
        try:
            self.assertEqual(self.w.main("print", self.w.role_file("watch", d, TMPDIR=ok_tmp))[0], 0)
        finally:
            os.rmdir(ok_tmp)

    def test_stored_config_must_fit_the_role(self):
        pw = self.w.pw()
        cases = [
            ("watch", None, "no stored config.json in .*configure the module"),
            ("watch", {"chain_id": 1, "jobs": {"noop": {"interval_s": 5}}}, "no job is marked autostart"),
            ("watch", {"chain_id": 1, "jobs": {"noop": {"interval_s": 5, "autostart": True}}, "password_file": pw},
             "names a password_file: the watch role holds no key"),
            ("watch", relay_cfg(pw), "claim_relay is set up here .*: the watch role holds no key"),
            ("watch", {"chain_id": 1, "jobs": {"mystery": {"interval_s": 5, "autostart": True}}}, "jobs this installer does not know: mystery"),
            ("relay", relay_cfg(pw, noop={"interval_s": 5, "autostart": True}), "noop set up here .*: the relay role runs claim_relay alone"),
            ("relay", {"chain_id": 1, "jobs": {"claim_relay": {"interval_s": 15, "relay": {}}}, "password_file": pw},
             "claim_relay is not marked autostart"),
            ("relay", {"chain_id": 1, "jobs": {"claim_relay": {"interval_s": 15, "autostart": True}}}, "no password_file"),
            ("follower", follower_cfg(dry_run=True), "dry_run is on, and lc_start refuses it"),
            ("follower", {k: v for k, v in follower_cfg().items() if k != "dry_run"}, "dry_run is on"),
        ]
        for i, (role, cfg, pat) in enumerate(cases):
            with self.subTest(i=i, pat=pat):
                d = self.w.session(role, cfg, name=f"s{i}")
                self.refused(self.w.role_file(role, d), pat)
        d = self.w.session("watch", WATCH, name="two")
        write(os.path.join(d, "data", "lez_bridge_operator", "ba9876543210", "config.json"), json.dumps(WATCH))
        self.refused(self.w.role_file("watch", d), "2 stored configs")
        d = self.w.session("watch", None, name="badjson")
        write(os.path.join(d, "data", "lez_bridge_operator", "0123456789ab", "config.json"), "{not json")
        self.refused(self.w.role_file("watch", d), "not readable JSON")

    def test_password_file_rules_of_each_module(self):
        # the operator's (secret.rs): regular, not a link, ours, no group/other read or write
        for mode in (0o644, 0o640, 0o604, 0o620, 0o602, 0o666):
            with self.subTest(mode=oct(mode)):
                pw = self.w.pw(f"op{mode:o}", mode)
                d = self.w.session("relay", relay_cfg(pw), name=f"r{mode:o}")
                self.refused(self.w.role_file("relay", d), rf"password_file {pw} has mode {mode:04o}: its group or others can read or write it; chmod 600 {pw}")
        for mode in (0o600, 0o400, 0o700, 0o610):  # 0610: group execute only, which secret.rs allows
            with self.subTest(ok=oct(mode)):
                pw = self.w.pw(f"ok{mode:o}", mode)
                d = self.w.session("relay", relay_cfg(pw), name=f"ok{mode:o}")
                rc, out, err = self.w.main("print", self.w.role_file("relay", d))
                self.assertEqual(rc, 0, err)
                self.assertIn(f"password file: {pw}", out)
                self.assertNotIn(PW_MARKER, out)
        target = self.w.pw("target")
        link = os.path.join(self.t, "secrets", "link")
        os.symlink(target, link)
        self.refused(self.w.role_file("relay", self.w.session("relay", relay_cfg(link), name="rl")), "is a symbolic link: name the file itself")
        sub = os.path.join(self.t, "secrets", "a-dir")
        os.makedirs(sub, mode=0o700)
        self.refused(self.w.role_file("relay", self.w.session("relay", relay_cfg(sub), name="rd")), "is not a regular file")
        missing = os.path.join(self.t, "secrets", "missing")
        self.refused(self.w.role_file("relay", self.w.session("relay", relay_cfg(missing), name="rm")), "create it as a regular file of yours")
        with self.assertRaisesRegex(svc.Refused, f"is owned by uid {UID}, not by uid {UID + 1} that runs the service"):
            svc.check_pw(target, svc.OPERATOR_PW_MASK, UID + 1)
        # the follower's (job.rs): no group or other bits at all, so 0610 is refused there
        pw = self.w.pw("f610", 0o610)
        d = self.w.session("follower", follower_cfg(pw), name="f610")
        self.refused(self.w.role_file("follower", d), "wallet.password_file .* has mode 0610: lez_light_client allows its group and others no access")
        d = self.w.session("follower", follower_cfg(None), name="fnone")
        rc, out, err = self.w.main("print", self.w.role_file("follower", d))
        self.assertEqual(rc, 0, err)
        self.assertIn("an empty password", out)

    def test_an_agent_not_ours_is_left_alone(self):
        d = self.w.session("watch", WATCH)
        foreign = write(os.path.join(self.w.agents, "local.lez-04-stack.plist"), "<plist>someone else's</plist>\n")
        rf = self.w.role_file("watch", d, label="local.lez-04-stack")
        self.refused(rf, "was not written by install-service.sh: left alone", "--yes", cmd="install")
        self.refused(rf, "was not written by install-service.sh", "--yes", cmd="uninstall")
        self.assertEqual(read(foreign), "<plist>someone else's</plist>\n")
        self.assertFalse(any(c.startswith(("bootout", "bootstrap")) for c in self.w.calls()), self.w.calls())
        # loaded under this label, with no plist of ours: install and uninstall both leave it
        os.makedirs(os.path.join(self.t, "launchd-state"), exist_ok=True)
        open(os.path.join(self.t, "launchd-state", "loaded-local.lez-bridge.other"), "w").close()
        rf = self.w.role_file("watch", d, label="local.lez-bridge.other")
        self.refused(rf, "is loaded in gui/.* not written by install-service.sh", "--yes", cmd="install")
        self.refused(rf, "is loaded but not written by install-service.sh", "--yes", cmd="uninstall")
        self.assertFalse(any(c.startswith(("bootout", "bootstrap")) for c in self.w.calls()), self.w.calls())
        # a service folder that is not ours
        write(os.path.join(d, "service", "notes.txt"), "mine\n")
        self.refused(self.w.role_file("watch", d), "holds files install-service.sh did not write")


TESTDATA = os.path.join(HERE, "testdata")


def fixture(name, **changes):
    """A stored config from testdata/: the operator's written by the module itself (config.rs
    the_service_fixtures_are_what_the_module_writes, every job kept with its default); the follower's mirrors
    lez_light_client job.rs JobConfig as lc_configure stores it (every field, password_file null)."""
    with open(os.path.join(TESTDATA, name)) as f:
        cfg = json.load(f)
    for k, v in changes.items():
        if k == "wallet_password_file":
            cfg["wallet"]["password_file"] = v
        else:
            cfg[k] = v
    return cfg


class RealStoredConfigs(Base):
    """The roles against stored configs as the modules write them (the test machine's run: claim_relay and the other jobs are
    stored with their default interval even when never configured)."""

    def print_ok(self, role, cfg, name):
        d = self.w.session(role, cfg, name=name)
        rc, out, err = self.w.main("print", self.w.role_file(role, d))
        self.assertEqual(rc, 0, err)
        return out

    def test_the_fixtures_hold_every_job_with_its_default(self):
        cfg = fixture("watch-noop.config.json")
        self.assertEqual(sorted(cfg["jobs"]), sorted(svc.KNOWN_JOBS))
        self.assertEqual(cfg["jobs"]["claim_relay"], {"interval_s": 15})
        self.assertEqual([n for n, j in cfg["jobs"].items() if svc.set_up(j)], ["noop"])

    def test_watch_with_noop_by_autostart_as_on_the_mini(self):
        out = self.print_ok("watch", fixture("watch-noop.config.json"), "wnoop")
        self.assertIn("jobs by autostart: noop; set up and not autostart: none; at their defaults only: claim_relay, "
                      "outbound_prep, outbound_watch, probe", out)
        out = self.print_ok("watch", fixture("watch-outbound.config.json"), "wout")
        self.assertIn("jobs by autostart: outbound_watch;", out)

    def test_watch_refuses_a_claim_relay_that_is_set_up(self):
        d = self.w.session("watch", fixture("watch-and-relay.config.json"), name="wr")
        self.refused(self.w.role_file("watch", d), "claim_relay is set up here")
        d = self.w.session("watch", fixture("watch-noop.config.json", password_file=self.w.pw()), name="wpw")
        self.refused(self.w.role_file("watch", d), "names a password_file: the watch role holds no key")

    def test_relay_alone_and_not_alone(self):
        pw = self.w.pw()
        out = self.print_ok("relay", fixture("relay.config.json", password_file=pw), "r")
        self.assertIn("jobs by autostart: claim_relay; at their defaults only: noop, outbound_prep, outbound_watch, "
                      "probe", out)
        self.assertIn(f"password file: {pw}", out)
        d = self.w.session("relay", fixture("relay-and-watch.config.json", password_file=pw), name="rw")
        self.refused(self.w.role_file("relay", d), "outbound_watch set up here .*the relay role runs claim_relay alone")
        d = self.w.session("relay", fixture("watch-noop.config.json"), name="rn")
        self.refused(self.w.role_file("relay", d), "claim_relay is not marked autostart")
        d = self.w.session("relay", fixture("relay.config.json", password_file=self.w.pw("loose", 0o644)), name="rl")
        self.refused(self.w.role_file("relay", d), "has mode 0644: its group or others can read or write it")

    def test_follower_as_lc_configure_stores_it(self):
        out = self.print_ok("follower", fixture("follower.job-config.json"), "f")
        self.assertIn("an empty password", out)
        pw = self.w.pw("fpw")
        out = self.print_ok("follower", fixture("follower.job-config.json", wallet_password_file=pw), "fp")
        self.assertIn(f"password file: {pw}", out)
        d = self.w.session("follower", fixture("follower.job-config.json", dry_run=True), name="fd")
        self.refused(self.w.role_file("follower", d), "dry_run is on")
        d = self.w.session("follower", fixture("follower.job-config.json", wallet_password_file=self.w.pw("f640", 0o640)),
                           name="fl")
        self.refused(self.w.role_file("follower", d), "has mode 0640: lez_light_client allows")


class InstallUninstall(Base):
    def test_launchd_install_status_uninstall_through_the_fake(self):
        d = self.w.session("watch", WATCH)
        rf = self.w.role_file("watch", d)
        label = "local.lez-bridge.test-watch"
        rc, out, err = self.w.main("install", rf)  # no terminal, no --yes
        self.assertEqual(rc, 1)
        self.assertIn("give --yes", err)
        self.assertFalse(os.path.exists(os.path.join(d, "service")))
        rc, out, err = self.w.main("install", rf, "--yes")
        self.assertEqual(rc, 0, err)
        plist = os.path.join(self.w.agents, label + ".plist")
        svcd = os.path.join(d, "service")
        modes = {p: stat.S_IMODE(os.stat(p).st_mode) for p in (plist, svcd, os.path.join(svcd, "logs"),
                 os.path.join(svcd, "service-run.sh"), os.path.join(svcd, "service.conf"), os.path.join(svcd, "ctl"))}
        self.assertEqual(list(modes.values()), [0o644, 0o700, 0o700, 0o700, 0o600, 0o700])
        self.assertEqual(read(os.path.join(HERE, "service-run.sh")), read(os.path.join(svcd, "service-run.sh")))
        dom = f"gui/{UID}"
        self.assertIn(f"bootstrap {dom} {plist}", self.w.calls())
        for c in self.w.calls():  # every call names exactly this label (or its plist)
            verb, target = c.split(" ", 1)
            self.assertIn(target, (f"{dom}/{label}", f"{dom} {plist}"), c)
        rc, out, err = self.w.main("status", rf)
        self.assertIn(f"{label}: loaded; state = running", out)
        self.refused(rf, "is installed already", "--yes", cmd="install")
        write(os.path.join(svcd, "logs", "service.log"), "old run\n", 0o600)  # as if it had run
        rc, out, err = self.w.main("uninstall", rf, "--yes")
        self.assertEqual(rc, 0, err)
        self.assertIn(f"bootout {dom}/{label}", self.w.calls())
        self.assertFalse(os.path.exists(plist))
        self.assertEqual(os.listdir(svcd), ["logs"])  # the logs are kept
        self.assertEqual(os.listdir(os.path.join(svcd, "logs")), ["service.log"])
        n = len(self.w.calls())
        rc, out, err = self.w.main("uninstall", rf, "--yes", "--logs")  # the kept logs only; no launchctl call
        self.assertEqual(rc, 0, err)
        self.assertFalse(os.path.exists(svcd))
        self.assertEqual(self.w.calls()[n:], [f"print {dom}/{label}"])
        write(os.path.join(svcd, "logs", "service.log"), "old run\n", 0o600)
        # again with the kept logs, then uninstall --logs leaves nothing
        self.assertEqual(self.w.main("install", rf, "--yes")[0], 0)
        self.assertEqual(read(os.path.join(svcd, "logs", "service.log")), "old run\n")
        rc, out, err = self.w.main("uninstall", rf, "--yes", "--logs")
        self.assertEqual(rc, 0, err)
        self.assertFalse(os.path.exists(svcd))
        self.assertEqual(os.listdir(self.w.agents), [])
        self.assertIn("nothing installed", self.w.main("uninstall", rf, "--yes")[1])

    def test_a_failed_bootstrap_leaves_nothing(self):
        d = self.w.session("watch", WATCH)
        write(os.path.join(self.w.bin, "launchctl"), FAKE_LAUNCHCTL.replace("bootstrap) ", "bootstrap) exit 5; "), 0o755)
        rc, out, err = self.w.main("install", self.w.role_file("watch", d), "--yes")
        self.assertEqual(rc, 1)
        self.assertIn("bootstrap", err)
        self.assertFalse(os.path.exists(os.path.join(d, "service")))
        self.assertEqual(os.listdir(self.w.agents), [])

    def test_systemd_install_and_uninstall_through_the_fake(self):
        d = self.w.session("relay", relay_cfg(self.w.pw()))
        rf = self.w.role_file("relay", d)
        rc, out, err = self.w.main("install", rf, "--yes", kind="systemd")
        self.assertEqual(rc, 0, err)
        unit = os.path.join(self.w.agents, "local.lez-bridge.test-relay.service")
        self.assertTrue(os.path.isfile(unit))
        self.assertEqual(self.w.calls("systemd"), ["--user daemon-reload", "--user enable --now local.lez-bridge.test-relay.service"])
        rc, out, err = self.w.main("uninstall", rf, "--yes", "--logs", kind="systemd")
        self.assertEqual(rc, 0, err)
        self.assertEqual(self.w.calls("systemd")[2:], ["--user disable --now local.lez-bridge.test-relay.service", "--user daemon-reload"])
        self.assertFalse(os.path.exists(unit))
        self.assertFalse(os.path.exists(os.path.join(d, "service")))

    def test_one_service_per_session(self):
        d = self.w.session("watch", WATCH)
        self.assertEqual(self.w.main("install", self.w.role_file("watch", d), "--yes")[0], 0)
        self.refused(self.w.role_file("watch", d, label="local.lez-bridge.second"), "already runs the service local.lez-bridge.test-watch")
        self.refused(self.w.role_file("watch", d, label="local.lez-bridge.second"), "belongs to the service local.lez-bridge.test-watch",
                     "--yes", cmd="uninstall")


class ServiceRun(Base):
    """service-run.sh against the fake logosctl."""

    def start(self, steps, switches=(), **conf):
        self.f = os.path.join(self.t, "fake")
        os.makedirs(self.f)
        for sw in switches:
            open(os.path.join(self.f, sw), "w").close()
        self.log = os.path.join(self.t, "svc", "logs", "service.log")
        c = {"LABEL": "local.lez-bridge.t", "LOGOSCTL": self.w.logosctl, "CONFIG_DIR": os.path.join(self.t, "sess"),
             "LOG": self.log, "STOP_TIMEOUT": 20, "STEP_TIMEOUT": 20, "STEP_RETRY": 1}
        c.update(conf)
        text = "".join(f"{k}={v}\n" for k, v in c.items()) + "".join(f"STEP={s}\n" for s in steps)
        conf_path = write(os.path.join(self.t, "svc", "service.conf"), text, 0o600)
        env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": self.w.home, "TMPDIR": self.w.tmp, "FAKE_DIR": self.f}
        self.p = subprocess.Popen(["/bin/bash", os.path.join(HERE, "service-run.sh"), conf_path], env=env,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def tearDown(self):
        if getattr(self, "p", None) and self.p.poll() is None:
            self.p.kill()
            self.p.wait()
        pid = self.daemon_pid()
        if pid:
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGKILL)
        super().tearDown()

    def daemon_pid(self):
        try:
            return int(read(os.path.join(self.f, "daemon.pid")))
        except (OSError, ValueError, AttributeError):
            return None

    def text(self):
        return read(self.log) if os.path.exists(self.log) else ""

    def until(self, what, timeout=15):
        t0 = time.time()
        while time.time() - t0 < timeout:
            if what in self.text():
                return
            if self.p.poll() is not None and what not in self.text():
                break
            time.sleep(0.1)
        self.fail(f"no {what!r} in the log:\n{self.text()}")

    def calls(self):
        p = os.path.join(self.f, "calls.log")
        return [c for c in read(p).splitlines() if c != "daemon status"] if os.path.exists(p) else []

    def gone(self, pid, timeout=5):
        t0 = time.time()
        while time.time() - t0 < timeout:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return True
            time.sleep(0.05)
        return False

    def test_ready_steps_in_order_then_sigterm_stops_cleanly(self):
        self.start(["load eth_rpc_module", "call eth_rpc_module set_network_scope both", "load lez_bridge_operator"])
        self.until("ready: 3 steps done")
        self.assertEqual(self.calls(), ["daemon start", "module load eth_rpc_module",
                                        "call eth_rpc_module set_network_scope both", "module load lez_bridge_operator"])
        pid = self.daemon_pid()
        t0 = time.time()
        self.p.send_signal(signal.SIGTERM)
        self.assertEqual(self.p.wait(10), 0)
        self.assertLess(time.time() - t0, 5)
        self.assertIn("daemon stop", self.calls())
        self.assertNotIn("TERM", self.calls())  # daemon stop did it
        self.assertIn("stopped in", self.text())
        self.assertTrue(self.gone(pid))

    def test_a_refused_step_is_retried_with_the_daemon_kept_up(self):
        self.start(["load lez_core", "load lez_light_client", "call lez_light_client lc_start"],
                   switches=("refuse-lc_start", "fail-load-lez_core"))
        self.until("ready: 3 steps done")
        t = self.text()
        self.assertIn("STEP FAILED 1: load lez_core (exit 3)", t)
        self.assertIn("STEP FAILED 3: call lez_light_client lc_start (exit 0)", t)
        self.assertIn("dry_run is on", t)
        self.assertEqual(self.calls().count("daemon start"), 1)
        self.assertEqual(self.calls().count("call lez_light_client lc_start"), 2)
        self.assertEqual(self.calls().count("module load lez_core"), 2)
        self.p.send_signal(signal.SIGTERM)
        self.assertEqual(self.p.wait(10), 0)

    def test_sigterm_during_a_long_step(self):
        self.start(["load lez_core", "load lez_bridge_operator"], switches=("slow-lez_core",))
        self.until("daemon ready")
        time.sleep(0.5)
        t0 = time.time()
        self.p.send_signal(signal.SIGTERM)
        self.assertEqual(self.p.wait(10), 0)
        self.assertLess(time.time() - t0, 5, self.text())
        self.assertIn("daemon stop", self.calls())
        self.assertNotIn("module load lez_bridge_operator", self.calls())

    def test_the_daemon_killed_exits_1_for_a_restart(self):
        self.start(["load lez_bridge_operator"])
        self.until("ready: 1 steps done")
        os.kill(self.daemon_pid(), signal.SIGKILL)
        self.assertEqual(self.p.wait(10), 1)
        self.assertIn("the daemon ended with 137 (>128: killed by signal 9)", self.text())

    def test_a_clean_daemon_exit_leaves_the_service_stopped(self):
        self.start(["load lez_bridge_operator"])
        self.until("ready: 1 steps done")
        open(os.path.join(self.f, "stop-request"), "w").close()  # a `daemon stop` by hand
        self.assertEqual(self.p.wait(10), 0)
        self.assertIn("the daemon exited cleanly", self.text())

    def test_a_daemon_that_dies_before_ready_exits_1(self):
        self.start(["load lez_bridge_operator"], switches=("die-before-ready",))
        self.assertEqual(self.p.wait(15), 1)
        self.assertNotIn("daemon ready", self.text())
        self.assertIn("the daemon ended before it was ready", self.text())

    def test_a_bad_conf_exits_2_before_any_daemon(self):
        conf = write(os.path.join(self.t, "bad.conf"), "LABEL=x\nSURPRISE=1\n")
        r = subprocess.run(["/bin/bash", os.path.join(HERE, "service-run.sh"), conf], capture_output=True, text=True)
        self.assertEqual(r.returncode, 2)
        self.assertIn("unknown key 'SURPRISE'", r.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=1)
