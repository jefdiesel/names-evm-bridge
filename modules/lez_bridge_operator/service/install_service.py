#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""install-service.sh: one role's headless Logos Core daemon as a LaunchAgent (macOS) or a systemd user unit
(Linux), from a small role file (roles/*.conf.example; docs/OPERATOR.md "As a service"; SERVICE-PLAN.md).

  install-service.sh [print] ROLE_FILE              everything install would write, and the commands it would run;
                                                    writes nothing (the default)
  install-service.sh install ROLE_FILE [--yes]      the same, then does it (asks for "yes" unless --yes)
  install-service.sh uninstall ROLE_FILE [--yes] [--logs]
  install-service.sh status ROLE_FILE

Options (tests, odd machines): --kind launchd|systemd (default: this system's), --agents DIR (where the plist or
unit goes), --domain gui/UID|user/UID (launchd), --launchctl, --systemctl, --plutil (the programs to call).

Roles, one daemon each (lez_core holds one wallet per daemon): watch (no key), relay (claim_relay alone, the payer's
wallet), follower (lez_light_client's follower job, the operator's wallet). No password is read here: the password
file named in the module's own stored config is checked by that module's rules, on its metadata only, and its path
goes into no file this writes. Every refusal says what to fix; a refused install writes nothing.
"""
import argparse
import glob
import hashlib
import json
import os
import plistlib
import pwd
import re
import shlex
import shutil
import stat
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
RUN_SRC = os.path.join(HERE, "service-run.sh")
MARK = "written by install-service.sh"
MARKER_FILE = ".install-service"

# lez_bridge_operator's jobs (config.rs KNOWN_JOBS) and those that hold no key (the watch role's)
KNOWN_JOBS = ("noop", "probe", "outbound_watch", "outbound_prep", "claim_relay")
NO_KEY_JOBS = ("noop", "probe", "outbound_watch", "outbound_prep")
# secret.rs GROUP_OTHER_RW: the operator's password file, neither readable nor writable by its group or others
OPERATOR_PW_MASK = 0o066
# lez_light_client job.rs password_file_mode: no group or other bits at all
FOLLOWER_PW_MASK = 0o077

# the steps service-run.sh runs on every start (logosctl 0.4.0 has no autoload), the module whose stored config
# says what comes up, and that config's file name
ROLES = {
    "watch": {"steps": ("load eth_rpc_module", "call eth_rpc_module set_network_scope both", "load lez_bridge_operator"),
              "module": "lez_bridge_operator", "stored": "config.json"},
    "relay": {"steps": ("load lez_core", "load lez_bridge_operator"),
              "module": "lez_bridge_operator", "stored": "config.json"},
    "follower": {"steps": ("load lez_core", "load lez_light_client", "call lez_light_client lc_start"),
                 "module": "lez_light_client", "stored": "job-config.json"},
}
# required dependencies a load brings up with it (the session must have them installed too)
DEPENDS = {"lez_bridge_operator": ("eth_rpc_module",), "lez_light_client": ("beacon_api_module",)}
# socket names besides the role's modules ($TMPDIR/logos_<name>_<12 hex>; logosctl's own modules)
SOCKET_NAMES = ("core_service", "capability_module", "package_manager", "package_downloader")
INSTANCE_ID_LEN = 12
SUN_PATH = {"launchd": 104, "systemd": 108}  # sockaddr_un.sun_path on macOS and Linux

KEYS = ("ROLE", "LABEL", "LOGOSCTL", "CONFIG_DIR", "SERVICE_HOME", "TMPDIR", "THROTTLE", "STOP_TIMEOUT",
        "STEP_TIMEOUT", "STEP_RETRY")
RANGES = {"THROTTLE": (10, 3600, 30), "STOP_TIMEOUT": (10, 300, 30), "STEP_TIMEOUT": (10, 600, 120),
          "STEP_RETRY": (30, 3600, 300)}
LABEL_RE = re.compile(r"^[A-Za-z][A-Za-z0-9-]*(\.[A-Za-z0-9-]+)+$")
SECRETISH = re.compile(r"-----BEGIN|private[_-]?key|mnemonic|passphrase|password", re.I)
BAD_PATH_CHARS = re.compile(r'[\x00-\x1f\x7f"\\$%`]')
LOG_NAMES = ("service.log", "service.log.1", "console.log")
PROTECTED = ("Desktop", "Documents", "Downloads")  # privacy-protected: launchd jobs get "Operation not permitted"


class Refused(Exception):
    pass


def refuse(msg):
    raise Refused(msg)


def account_home():
    return pwd.getpwuid(os.geteuid()).pw_dir


# --- the role file ------------------------------------------------------------------------------------------------

def parse_role_file(path):
    try:
        with open(path, encoding="utf-8") as f:
            text = f.read()
    except (OSError, UnicodeDecodeError) as e:
        refuse(f"role file {path}: {getattr(e, 'strerror', None) or e}")
    vals = {}
    for n, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if "=" not in line:
            refuse(f"{path}:{n}: not KEY=VALUE: {line[:60]!r}")
        k, v = (p.strip() for p in line.split("=", 1))
        if k not in KEYS:
            if SECRETISH.search(k):
                refuse(f"{path}:{n}: {k}: a password is never a setting here: each module reads it from the password "
                       f"file named in its own stored config (configure / lc_configure)")
            refuse(f"{path}:{n}: unknown key {k} (known: {', '.join(KEYS)})")
        if k in vals:
            refuse(f"{path}:{n}: {k} is given twice")
        if SECRETISH.search(v):
            refuse(f"{path}:{n}: {k} looks like a secret: the service's files must hold none")
        vals[k] = v
    return vals


def default_tmpdir(environ, kind):
    t = environ.get("TMPDIR", "")
    if t and os.path.isabs(t):
        return t
    if kind == "launchd":  # the per-user folder a Terminal's TMPDIR names (an ssh session may have none)
        try:
            r = subprocess.run(["getconf", "DARWIN_USER_TEMP_DIR"], capture_output=True, text=True, timeout=5)
            if r.returncode == 0 and os.path.isabs(r.stdout.strip()):
                return r.stdout.strip()
        except (OSError, subprocess.SubprocessError):
            pass
    return "/tmp"


def settings(vals, kind, environ):
    """The role file's values, checked and completed with the defaults."""
    for k in ("ROLE", "LABEL", "LOGOSCTL", "CONFIG_DIR"):
        if not vals.get(k):
            refuse(f"the role file has no {k}")
    s = dict(vals)
    if s["ROLE"] not in ROLES:
        refuse(f"ROLE={s['ROLE']}: one of {', '.join(ROLES)}")
    label = s["LABEL"]
    if len(label) > 100 or not LABEL_RE.match(label):
        refuse(f"LABEL={label!r}: give a reverse-DNS label such as local.lez-bridge.watch (letters, digits and '-', "
               f"at least two parts, at most 100 characters)")
    s.setdefault("SERVICE_HOME", account_home())
    if not s.get("TMPDIR"):
        s["TMPDIR"] = default_tmpdir(environ, kind)
    for k, (lo, hi, d) in RANGES.items():
        v = s.get(k) or str(d)
        if not re.fullmatch(r"[0-9]{1,5}", v) or not lo <= int(v) <= hi:
            refuse(f"{k}={v}: give whole seconds from {lo} to {hi}")
        s[k] = int(v)
    for k in ("LOGOSCTL", "CONFIG_DIR", "SERVICE_HOME", "TMPDIR"):
        p = s[k]
        if not os.path.isabs(p):
            refuse(f"{k}={p}: give an absolute path")
        if BAD_PATH_CHARS.search(p):
            refuse(f"{k}={p!r}: a path with a quote, a backslash, $, %, ` or a control character; use another folder")
        s[k] = os.path.normpath(p)
    s["SVC"] = os.path.join(s["CONFIG_DIR"], "service")
    s["LOG"] = os.path.join(s["SVC"], "logs", "service.log")
    s["CONSOLE"] = os.path.join(s["SVC"], "logs", "console.log")
    s["STEPS"] = ROLES[s["ROLE"]]["steps"]
    return s


def loaded_modules(s):
    return [st.split()[1] for st in s["STEPS"] if st.startswith("load ")]


# --- the checks before install ------------------------------------------------------------------------------------

def external(name, p):
    """launchd jobs cannot read external volumes or the privacy-protected home folders (checked after realpath)."""
    r = os.path.realpath(p)
    shown = p if r == p else f"{p} (= {r})"
    if r == "/Volumes" or r.startswith("/Volumes/"):
        refuse(f"{name} {shown} is on an external volume: launchd jobs cannot read it (macOS privacy rules); move it "
               f"to the internal disk")
    for d in PROTECTED:
        base = os.path.realpath(os.path.join(account_home(), d))
        if r == base or r.startswith(base + "/"):
            refuse(f"{name} {shown} is in ~/{d}: launchd jobs cannot read it (macOS privacy rules); move it")


def check_pw(p, mask, uid, what="password_file"):
    """The module's own rules (secret.rs; lez_light_client job.rs), on the file's metadata only."""
    if not isinstance(p, str) or not os.path.isabs(p):
        refuse(f"{what} {p!r}: not an absolute path")
    fix = f"chmod 600 {p}"
    try:
        st = os.lstat(p)
    except OSError as e:
        refuse(f"{what} {p}: {e.strerror} (create it as a regular file of yours, then {fix})")
    if stat.S_ISLNK(st.st_mode):
        refuse(f"{what} {p} is a symbolic link: name the file itself (a regular file of yours: {fix})")
    if not stat.S_ISREG(st.st_mode):
        refuse(f"{what} {p} is not a regular file: name a regular file of yours ({fix})")
    if st.st_uid != uid:
        refuse(f"{what} {p} is owned by uid {st.st_uid}, not by uid {uid} that runs the service: give it to that "
               f"user (chown), then {fix}")
    mode = st.st_mode & 0o7777
    if mode & mask:
        if mask == OPERATOR_PW_MASK:
            refuse(f"{what} {p} has mode {mode:04o}: its group or others can read or write it; {fix}")
        refuse(f"{what} {p} has mode {mode:04o}: lez_light_client allows its group and others no access at all; "
               f"{fix}")
    return mode


def abs_paths(v, key=""):
    """Every absolute path (a string starting with one '/') in a stored config, with its key."""
    if isinstance(v, dict):
        for k, x in v.items():
            yield from abs_paths(x, f"{key}.{k}" if key else k)
    elif isinstance(v, list):
        for i, x in enumerate(v):
            yield from abs_paths(x, f"{key}[{i}]")
    elif isinstance(v, str) and v.startswith("/") and not v.startswith("//"):
        yield key, v


def set_up(job):
    """Whether a stored job entry is set up: config.rs stores every known job, the ones never configured with only
    their default `interval_s` (`autostart` and each job's own settings are written only when given)."""
    return isinstance(job, dict) and (job.get("autostart") is True
                                      or any(k not in ("interval_s", "autostart") for k in job))


def check_stored(s, kind, uid):
    """The stored module config must fit the role; returns (its path, the password file or None, notes)."""
    role = ROLES[s["ROLE"]]
    where = os.path.join(s["CONFIG_DIR"], "data", role["module"])
    found = sorted(glob.glob(os.path.join(glob.escape(where), "*", role["stored"])))
    configure = "configure" if role["module"] == "lez_bridge_operator" else "lc_configure"
    if not found:
        refuse(f"no stored {role['stored']} in {where}/<instance>/: start the daemon once, {configure} the module, "
               f"then daemon stop (the service starts only what the stored config starts)")
    if len(found) > 1:
        refuse(f"{len(found)} stored configs ({', '.join(found)}): one session per role, with one instance")
    path = found[0]
    try:
        with open(path, encoding="utf-8") as f:
            cfg = json.load(f)
    except (OSError, ValueError) as e:
        refuse(f"{path}: not readable JSON ({e})")
    if not isinstance(cfg, dict):
        refuse(f"{path}: not a JSON object")
    notes, pw = [], None
    if s["ROLE"] in ("watch", "relay"):
        jobs = cfg.get("jobs") if isinstance(cfg.get("jobs"), dict) else {}
        unknown = sorted(n for n in jobs if n not in KNOWN_JOBS)
        if unknown:
            refuse(f"{path}: jobs this installer does not know: {', '.join(unknown)} (known: {', '.join(KNOWN_JOBS)})")
        auto = sorted(n for n, j in jobs.items() if isinstance(j, dict) and j.get("autostart") is True)
        ready = sorted(n for n, j in jobs.items() if set_up(j))
        idle = sorted(n for n in jobs if n not in ready)
    if s["ROLE"] == "watch":
        if "claim_relay" in ready:
            refuse(f"{path}: claim_relay is set up here (autostart or its relay settings): the watch role holds no "
                   f"key; run the relay in its own session (role relay)")
        if cfg.get("password_file"):
            refuse(f"{path} names a password_file: the watch role holds no key; configure it without one")
        if not auto:
            refuse(f"{path}: no job is marked autostart, so nothing would come up; configure the jobs with "
                   f"\"autostart\": true")
        notes.append(f"jobs by autostart: {', '.join(auto)}; set up and not autostart: "
                     f"{', '.join(n for n in ready if n not in auto) or 'none'}; at their defaults only: "
                     f"{', '.join(idle) or 'none'}")
    elif s["ROLE"] == "relay":
        if "claim_relay" not in auto:
            refuse(f"{path}: claim_relay is not marked autostart; configure it with \"autostart\": true")
        other = [n for n in ready if n != "claim_relay"]
        if other:
            refuse(f"{path}: {', '.join(other)} set up here (autostart or settings of its own): the relay role runs "
                   f"claim_relay alone (lez_core holds the payer's wallet for the whole daemon); move them to the "
                   f"watch role")
        pw = cfg.get("password_file")
        if not pw:
            refuse(f"{path}: no password_file: claim_relay needs the payer wallet's (top-level password_file)")
        mode = check_pw(pw, OPERATOR_PW_MASK, uid)
        notes += [f"jobs by autostart: claim_relay; at their defaults only: {', '.join(idle) or 'none'}",
                  f"password file: {pw} (named in the stored config; a regular file of uid {uid}, mode {mode:04o})"]
    else:
        if cfg.get("dry_run", True) is not False:
            refuse(f"{path}: dry_run is on, and lc_start refuses it; lc_configure with \"dry_run\": false first")
        wallet = cfg.get("wallet") if isinstance(cfg.get("wallet"), dict) else {}
        pw = wallet.get("password_file")
        if pw:
            mode = check_pw(pw, FOLLOWER_PW_MASK, uid, "wallet.password_file")
            notes.append(f"password file: {pw} (named in the stored config; a regular file of uid {uid}, mode "
                         f"{mode:04o})")
        else:
            notes.append("no wallet.password_file: the wallet opens with an empty password")
        notes.append("the follower job comes up by the lc_start step")
    if kind == "launchd":
        for key, p in abs_paths(cfg):
            external(f"{os.path.basename(path)} {key}", p)
    return path, pw, notes


def daemon_running(config_dir):
    """The pid of a live daemon holding config_dir (daemon/state.json), or None."""
    try:
        with open(os.path.join(config_dir, "daemon", "state.json"), encoding="utf-8") as f:
            pid = int(json.load(f).get("pid", -1))
    except (OSError, ValueError, TypeError, AttributeError):
        return None
    if pid <= 0:
        return None
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return None
    except PermissionError:
        return pid
    return pid


def socket_check(s, kind):
    names = list(SOCKET_NAMES) + loaded_modules(s) + [d for m in loaded_modules(s) for d in DEPENDS.get(m, ())]
    longest = max(names, key=len)
    path = f"{s['TMPDIR'].rstrip('/')}/logos_{longest}_{'0' * INSTANCE_ID_LEN}"
    if len(path) >= SUN_PATH[kind]:
        refuse(f"TMPDIR={s['TMPDIR']} is too long: the daemon's sockets ({path}, {len(path)} bytes) must be shorter "
               f"than {SUN_PATH[kind]} bytes here; give a shorter TMPDIR")


def check_install(s, kind, uid, a):
    """Everything install needs; returns the notes print shows."""
    if kind == "launchd":
        for k in ("LOGOSCTL", "CONFIG_DIR", "SERVICE_HOME", "TMPDIR"):
            external(k, s[k])
    lc = os.path.realpath(s["LOGOSCTL"])
    if not os.path.isfile(lc) or not os.access(lc, os.X_OK):
        refuse(f"LOGOSCTL={s['LOGOSCTL']}: not an executable file")
    for k in ("CONFIG_DIR", "SERVICE_HOME", "TMPDIR"):
        if not os.path.isdir(s[k]):
            refuse(f"{k}={s[k]}: no such folder")
    for m in loaded_modules(s) + [d for m in loaded_modules(s) for d in DEPENDS.get(m, ())]:
        d = os.path.join(s["CONFIG_DIR"], "modules", m)
        if not os.path.isdir(d):
            refuse(f"{m} is not installed in {s['CONFIG_DIR']}: `{s['LOGOSCTL']} --config-dir {s['CONFIG_DIR']} "
                   f"install <its .lgx> -y` first (the service installs nothing)")
        if kind == "launchd":
            external(f"module {m}", d)
    pid = daemon_running(s["CONFIG_DIR"])
    if pid:
        refuse(f"a daemon runs in {s['CONFIG_DIR']} now (pid {pid}): `{s['LOGOSCTL']} --config-dir {s['CONFIG_DIR']} "
               f"daemon stop` first (the service's own daemon would exit with \"already running\")")
    socket_check(s, kind)
    marker = os.path.join(s["SVC"], MARKER_FILE)
    if os.path.lexists(marker):
        m = read_marker(marker)
        if m.get("label") == s["LABEL"]:
            refuse(f"{s['LABEL']} is installed already: uninstall it first")
        refuse(f"{s['CONFIG_DIR']} already runs the service {m.get('label', '?')}: one service per session")
    if os.path.lexists(s["SVC"]):  # only the logs an uninstall kept may be there
        logs = os.path.dirname(s["LOG"])
        extra = set(os.listdir(s["SVC"])) - {"logs"} if os.path.isdir(s["SVC"]) else {"?"}
        if not extra and os.path.isdir(logs):
            extra = set(os.listdir(logs)) - set(LOG_NAMES)
        if extra:
            refuse(f"{s['SVC']} exists and holds files install-service.sh did not write ({', '.join(sorted(extra))}): "
                   f"move it away first")
    agent = agent_path(s, kind, a)
    if os.path.lexists(agent):
        if is_ours(agent, s["LABEL"]):
            refuse(f"{s['LABEL']} is installed already ({agent}): uninstall it first")
        refuse(f"{agent} exists and was not written by install-service.sh: left alone; give another LABEL")
    if kind == "launchd" and launchctl_loaded(a, s["LABEL"]):
        refuse(f"a job named {s['LABEL']} is loaded in {a.domain} and not written by install-service.sh: left alone; "
               f"give another LABEL")
    _, _, notes = check_stored(s, kind, uid)
    return notes


# --- the files --------------------------------------------------------------------------------------------------

def agent_path(s, kind, a):
    return os.path.join(a.agents, s["LABEL"] + (".plist" if kind == "launchd" else ".service"))


def is_ours(path, label):
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            text = f.read(65536)
    except OSError:
        return False
    return MARK in text and (f"<string>{xml(label)}</string>" in text or f"({label})" in text)


def read_marker(path):
    out = {}
    try:
        with open(path, encoding="utf-8") as f:
            for line in f:
                if "=" in line:
                    k, v = line.rstrip("\n").split("=", 1)
                    out[k] = v
    except OSError:
        pass
    return out


def xml(v):
    return str(v).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def unit_q(v):
    # paths never hold a quote, backslash, $ or % (refused); % stays doubled for safety (systemd specifiers)
    return '"' + str(v).replace("%", "%%") + '"'


def fill(template, values):
    with open(os.path.join(HERE, template), encoding="utf-8") as f:
        text = f.read()
    return re.sub(r"@([A-Z_]+)@", lambda m: values[m.group(1)], text)


def render(s, kind, a):
    """[(path, text or None for the copy of service-run.sh, mode)] in the order install writes them."""
    svc = s["SVC"]
    run, conf, ctl = (os.path.join(svc, n) for n in ("service-run.sh", "service.conf", "ctl"))
    conf_text = "".join([
        f"# {MARK} for {s['LABEL']} (role {s['ROLE']}): read by service-run.sh line by line, never sourced\n",
        *(f"{k}={s[k]}\n" for k in ("LABEL", "LOGOSCTL", "CONFIG_DIR", "LOG", "STOP_TIMEOUT", "STEP_TIMEOUT",
                                     "STEP_RETRY")),
        *(f"STEP={st}\n" for st in s["STEPS"]),
    ])
    ctl_text = (
        "#!/bin/bash\n"
        f"# {MARK}: logosctl for the daemon of {s['LABEL']},\n"
        "# with its config dir, HOME and TMPDIR (a client with another TMPDIR cannot reach the daemon).\n"
        "# E.g. ctl daemon status; ctl call lez_bridge_operator status\n"
        f"export HOME={shlex.quote(s['SERVICE_HOME'])} TMPDIR={shlex.quote(s['TMPDIR'])}\n"
        f"exec {shlex.quote(s['LOGOSCTL'])} --config-dir {shlex.quote(s['CONFIG_DIR'])} \"$@\"\n"
    )
    agent = agent_path(s, kind, a)
    marker_text = f"{MARK}\nlabel={s['LABEL']}\nrole={s['ROLE']}\nkind={kind}\nagent={agent}\n"
    if kind == "launchd":
        v = {k: xml(s[k]) for k in ("ROLE", "LABEL", "CONFIG_DIR", "TMPDIR", "THROTTLE", "STOP_TIMEOUT", "CONSOLE")}
        v.update(RUN=xml(run), CONF=xml(conf), HOME=xml(s["SERVICE_HOME"]))
        agent_text = fill("launchd.plist.in", v)
    else:
        v = {"ROLE": s["ROLE"], "LABEL": s["LABEL"], "RUN": unit_q(run), "CONF": unit_q(conf),
             "ENV_HOME": unit_q(f"HOME={s['SERVICE_HOME']}"), "ENV_TMPDIR": unit_q(f"TMPDIR={s['TMPDIR']}"),
             "CONFIG_DIR": s["CONFIG_DIR"].replace("%", "%%"), "CONSOLE": s["CONSOLE"].replace("%", "%%"),
             "THROTTLE": str(s["THROTTLE"]), "STOP_TIMEOUT": str(s["STOP_TIMEOUT"])}
        agent_text = fill("systemd.service.in", v)
    files = [(run, None, 0o700), (conf, conf_text, 0o600), (ctl, ctl_text, 0o700),
             (os.path.join(svc, MARKER_FILE), marker_text, 0o600), (agent, agent_text, 0o644)]
    for path, text, _ in files:
        if text is not None and SECRETISH.search(text):
            refuse(f"{path} would hold something that looks like a secret: refused")
    if kind == "launchd":
        try:
            plistlib.loads(agent_text.encode())
        except Exception as e:  # noqa: BLE001 - any parse error is a bad plist
            refuse(f"the rendered plist does not parse: {e}")
    return files


def commands(s, kind, a, cmd):
    agent = agent_path(s, kind, a)
    unit = s["LABEL"] + ".service"
    if kind == "launchd":
        if cmd == "install":  # plutil where there is one (the plist is parsed with plistlib in any case)
            lint = [[a.plutil, "-lint", "-s", agent]] if shutil.which(a.plutil) else []
            return lint + [[a.launchctl, "bootstrap", a.domain, agent]]
        return [[a.launchctl, "bootout", f"{a.domain}/{s['LABEL']}"]]
    if cmd == "install":
        return [[a.systemctl, "--user", "daemon-reload"], [a.systemctl, "--user", "enable", "--now", unit]]
    return [[a.systemctl, "--user", "disable", "--now", unit], [a.systemctl, "--user", "daemon-reload"]]


def sha256(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def show(s, kind, a, notes, files):
    print(f"# role {s['ROLE']}, label {s['LABEL']}, {kind}; config dir {s['CONFIG_DIR']}")
    for n in notes:
        print(f"# checked: {n}")
    print(f"# steps on every start: {'; '.join(s['STEPS'])}")
    print(f"# restarts after a failure: {s['THROTTLE']} s apart; stop: SIGTERM, daemon stop, SIGKILL after "
          f"{s['STOP_TIMEOUT']} s; log {s['LOG']}")
    for path, text, mode in files:
        if text is None:
            print(f"# ---- {path} (mode {mode:04o}): a copy of {RUN_SRC}, sha256 {sha256(RUN_SRC)}")
            continue
        print(f"# ---- {path} (mode {mode:04o})")
        print(text, end="" if text.endswith("\n") else "\n")
    print("# ---- then:")
    print(f"#   mkdir -m 700 {s['SVC']} {os.path.dirname(s['LOG'])}")
    for c in commands(s, kind, a, "install"):
        print("#   " + " ".join(shlex.quote(x) for x in c))


# --- launchctl / systemctl -----------------------------------------------------------------------------------------

def run(c, check=True, quiet=False):
    r = subprocess.run(c, capture_output=True, text=True)
    if not quiet and (r.stdout.strip() or r.stderr.strip()):
        print((r.stdout + r.stderr).strip()[:2000])
    if check and r.returncode != 0:
        refuse(f"{' '.join(c)} failed (exit {r.returncode})")
    return r


def launchctl_loaded(a, label):
    return subprocess.run([a.launchctl, "print", f"{a.domain}/{label}"], capture_output=True).returncode == 0


def confirm(a, what):
    if a.yes:
        return
    if not sys.stdin.isatty():
        refuse(f"not a terminal: give --yes to {what}")
    if input(f"{what}? type yes: ").strip() != "yes":
        refuse("not confirmed: nothing done")


def write_file(path, text, mode):
    tmp = f"{path}.tmp-{os.getpid()}"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(text)
        os.chmod(tmp, mode)
        os.replace(tmp, path)
    except BaseException:
        if os.path.lexists(tmp):
            os.remove(tmp)
        raise


def remove_written(s, files):
    for path, _, _ in reversed(files):
        if os.path.lexists(path):
            os.remove(path)
    for d in (os.path.dirname(s["LOG"]), s["SVC"]):
        try:
            os.rmdir(d)
        except OSError:
            pass


# --- the commands -----------------------------------------------------------------------------------------------

def cmd_print(s, kind, a, uid):
    notes = check_install(s, kind, uid, a)
    show(s, kind, a, notes, render(s, kind, a))
    return 0


def cmd_install(s, kind, a, uid):
    notes = check_install(s, kind, uid, a)
    files = render(s, kind, a)
    show(s, kind, a, notes, files)
    confirm(a, f"install {s['LABEL']}")
    os.makedirs(a.agents, exist_ok=True)
    try:
        for d in (s["SVC"], os.path.dirname(s["LOG"])):
            os.makedirs(d, exist_ok=True)
            os.chmod(d, 0o700)
        for path, text, mode in files:
            if text is None:
                with open(RUN_SRC, encoding="utf-8") as f:
                    text = f.read()
            write_file(path, text, mode)
        for c in commands(s, kind, a, "install"):
            run(c)
    except BaseException:
        if kind == "launchd":
            subprocess.run([a.launchctl, "bootout", f"{a.domain}/{s['LABEL']}"], capture_output=True)
        else:
            subprocess.run([a.systemctl, "--user", "disable", "--now", s["LABEL"] + ".service"], capture_output=True)
        remove_written(s, files)
        raise
    print(f"installed {s['LABEL']}: the daemon starts now and at every login; status: install-service.sh status "
          f"<role file>; log {s['LOG']}; client {os.path.join(s['SVC'], 'ctl')}")
    return 0


def uninstall_plan(s, kind, a):
    agent = agent_path(s, kind, a)
    marker = os.path.join(s["SVC"], MARKER_FILE)
    have_agent = os.path.lexists(agent)
    have_marker = os.path.lexists(marker)
    if have_agent and not is_ours(agent, s["LABEL"]):
        refuse(f"{agent} was not written by install-service.sh for {s['LABEL']}: left alone")
    if have_marker and read_marker(marker).get("label") != s["LABEL"]:
        refuse(f"{s['SVC']} belongs to the service {read_marker(marker).get('label', '?')}, not {s['LABEL']}: "
               f"left alone")
    logs = [os.path.join(os.path.dirname(s["LOG"]), n) for n in LOG_NAMES]
    if not have_agent and not have_marker:
        if kind == "launchd" and launchctl_loaded(a, s["LABEL"]):
            refuse(f"a job named {s['LABEL']} is loaded but not written by install-service.sh: left alone")
        # what an uninstall without --logs kept: only our log files in an otherwise empty service folder
        kept = [f for f in logs if os.path.lexists(f)]
        if not (a.logs and kept) or set(os.listdir(s["SVC"])) != {"logs"} or \
                set(os.listdir(os.path.dirname(s["LOG"]))) - set(LOG_NAMES):
            return None
        return None, [], logs, False
    names = ["service-run.sh", "service.conf", "ctl", MARKER_FILE]
    files = [os.path.join(s["SVC"], n) for n in names]
    return agent if have_agent else None, files, logs, True


def cmd_uninstall(s, kind, a, uid):
    p = uninstall_plan(s, kind, a)
    if p is None:
        print(f"nothing installed for {s['LABEL']}")
        return 0
    agent, files, logs, stop = p
    print(f"# uninstall {s['LABEL']} ({kind}):" if stop else f"# remove the logs {s['LABEL']} left:")
    for c in commands(s, kind, a, "uninstall") if stop else []:
        print("#   " + " ".join(shlex.quote(x) for x in c))
    for f in ([agent] if agent else []) + files + (logs if a.logs else []):
        print(f"#   remove {f}")
    if not a.logs:
        print(f"#   keep the logs in {os.path.dirname(s['LOG'])} (--logs removes them)")
    confirm(a, f"uninstall {s['LABEL']}")
    t0 = time.time()
    if not stop:
        pass
    elif kind == "launchd":
        run([a.launchctl, "bootout", f"{a.domain}/{s['LABEL']}"], check=False)
        while launchctl_loaded(a, s["LABEL"]) and time.time() - t0 < s["STOP_TIMEOUT"] + 15:
            time.sleep(0.5)
        if launchctl_loaded(a, s["LABEL"]):
            refuse(f"{s['LABEL']} is still loaded after {s['STOP_TIMEOUT'] + 15} s: nothing removed; look at "
                   f"`launchctl print {a.domain}/{s['LABEL']}`")
    else:
        run([a.systemctl, "--user", "disable", "--now", s["LABEL"] + ".service"], check=False)
    if stop:
        print(f"stopped in {time.time() - t0:.1f} s")
    for f in ([agent] if agent else []) + files + (logs if a.logs else []):
        if os.path.lexists(f):
            os.remove(f)
            print(f"removed {f}")
    if kind == "systemd" and stop:
        run([a.systemctl, "--user", "daemon-reload"], check=False)
    for d in (os.path.dirname(s["LOG"]), s["SVC"]):
        try:
            os.rmdir(d)
            print(f"removed {d}/")
        except OSError:
            pass
    return 0


def cmd_status(s, kind, a, uid):
    if kind == "launchd":
        r = subprocess.run([a.launchctl, "print", f"{a.domain}/{s['LABEL']}"], capture_output=True, text=True)
        if r.returncode != 0:
            print(f"{s['LABEL']}: not loaded")
        else:
            keep = [ln.strip() for ln in r.stdout.splitlines()
                    if re.match(r"^\s+(state|pid|runs|last exit code|last terminating signal) = ", ln)]
            print(f"{s['LABEL']}: loaded; {'; '.join(keep)}")
    else:
        r = subprocess.run([a.systemctl, "--user", "show", s["LABEL"] + ".service", "-p", "ActiveState",
                            "-p", "SubState", "-p", "MainPID", "-p", "NRestarts", "-p", "ExecMainStatus"],
                           capture_output=True, text=True)
        print(f"{s['LABEL']}: " + "; ".join(r.stdout.split()))
    try:
        with open(s["LOG"], encoding="utf-8", errors="replace") as f:
            tail = f.readlines()[-5:]
        print("".join(tail), end="")
    except OSError:
        print(f"(no {s['LOG']})")
    ctl = os.path.join(s["SVC"], "ctl")
    if os.path.isfile(ctl):
        try:
            r = subprocess.run([ctl, "daemon", "status"], capture_output=True, text=True, timeout=15)
            print(f"daemon status (exit {r.returncode}): {(r.stdout + r.stderr).strip()[:600]}")
        except subprocess.TimeoutExpired:
            print("daemon status: no answer in 15 s")
    return 0


def main(argv=None, environ=None):
    environ = os.environ if environ is None else environ
    ap = argparse.ArgumentParser(prog="install-service.sh", description=__doc__.split("\n\n")[0])
    ap.add_argument("cmd", nargs="?", default="print", choices=("print", "install", "uninstall", "status"))
    ap.add_argument("role_file")
    ap.add_argument("--yes", action="store_true")
    ap.add_argument("--logs", action="store_true", help="uninstall: remove the service's logs too")
    ap.add_argument("--kind", choices=("launchd", "systemd"), default="launchd" if sys.platform == "darwin" else "systemd")
    ap.add_argument("--agents")
    ap.add_argument("--domain", default=f"gui/{os.getuid()}")
    ap.add_argument("--launchctl", default="launchctl")
    ap.add_argument("--systemctl", default="systemctl")
    ap.add_argument("--plutil", default="plutil")
    argv = sys.argv[1:] if argv is None else argv
    if argv and argv[0] not in ("print", "install", "uninstall", "status") and not argv[0].startswith("-"):
        argv = ["print"] + list(argv)
    a = ap.parse_args(argv)
    if not re.fullmatch(r"(gui|user)/[0-9]+", a.domain):
        print(f"install-service: --domain {a.domain}: gui/UID or user/UID", file=sys.stderr)
        return 2
    if not a.agents:
        a.agents = (os.path.join(account_home(), "Library", "LaunchAgents") if a.kind == "launchd" else
                    os.path.join(environ.get("XDG_CONFIG_HOME") or os.path.join(account_home(), ".config"),
                                 "systemd", "user"))
    try:
        s = settings(parse_role_file(a.role_file), a.kind, environ)
        return {"print": cmd_print, "install": cmd_install, "uninstall": cmd_uninstall,
                "status": cmd_status}[a.cmd](s, a.kind, a, os.geteuid())
    except Refused as e:
        print(f"install-service: refused: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
