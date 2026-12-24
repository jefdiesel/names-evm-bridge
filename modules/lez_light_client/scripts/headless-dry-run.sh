#!/bin/bash
# headless-dry-run.sh: lez_light_client's follower job under a headless Logos Core daemon
# (logosctl), in dry-run mode. It installs lez_core, beacon_api_module and lez_light_client and
# loads lez_light_client only (the host brings up the other two with it), has the job open a
# wallet, calls lc_plan and lc_run_once (simulation only: nothing is sent), checks that lc_start
# refuses while dry_run is on, looks for the wallet password in every log, status and
# answer, and stops the daemon.
#
# Everything comes from the environment (no defaults for the paths, so nothing runs by accident):
#   LOGOSCTL        logosctl binary (Logos Core 0.4.x headless)
#   LEZ_CORE_LGX    lez_core .lgx with logos-execution-zone-module PR #90 (e.g. 5abb440364, LEZ
#                   v0.4.1; 55c5bda9 cannot send: the program sees no signer)
#   BEACON_LGX      beacon_api_module (5914fdbb) .lgx
#   LC_LGX          this module's .lgx (nix build .#lgx in modules/lez_light_client)
#   WALLET_CONFIG   the wallet's wallet_config.json (its sequencer address is the LEZ endpoint)
#   WALLET_STORAGE  the wallet's storage.json
#   PASSWORD_FILE   a file holding the wallet password, mode 600; it is never read by this script
#                   except as a grep pattern on a file descriptor (never in argv or output)
#   LC_PROGRAM      the attestation program (base58)
#   LC_INSTANCE     the instance id (0x + 64 hex)
#   LC_OPERATOR     the opened wallet's public account that would sign and pay (Public/<id>)
# Optional:
#   RUN_DIR         scratch folder for the daemon's config dir and HOME (default $HOME/lc-headless;
#                   wiped at the start)
#   WAIT_S          how long to wait for lc_plan / lc_run_once (default 180)
#   LC_EXTRA_JSON   a JSON object merged into lc_configure's object (its top-level keys replace
#                   the script's), e.g. '{"finality_interval_s":60}'. A key named like a password
#                   (password, pass, passphrase, …), at any depth, is refused: the password only
#                   ever comes from PASSWORD_FILE.
#
# Example (on the machine that built the .lgx):
#   LOGOSCTL=… LEZ_CORE_LGX=… BEACON_LGX=… LC_LGX=$(ls result/*.lgx) WALLET_CONFIG=… WALLET_STORAGE=… \
#   PASSWORD_FILE=… LC_PROGRAM=… LC_INSTANCE=0x… LC_OPERATOR=Public/… ./scripts/headless-dry-run.sh
set -u
log() { echo "$(date -u +%H:%M:%S) $*"; }
die() { log "STOP: $*"; exit 1; }

for v in LOGOSCTL LEZ_CORE_LGX BEACON_LGX LC_LGX WALLET_CONFIG WALLET_STORAGE PASSWORD_FILE LC_PROGRAM LC_INSTANCE LC_OPERATOR; do
  [ -n "${!v:-}" ] || die "set $v (see the top of this script)"
done
for f in "$LOGOSCTL" "$LEZ_CORE_LGX" "$BEACON_LGX" "$LC_LGX" "$WALLET_CONFIG" "$WALLET_STORAGE" "$PASSWORD_FILE"; do
  [ -e "$f" ] || die "missing: $f"
done
mode=$(stat -f %Lp "$PASSWORD_FILE" 2>/dev/null || stat -c %a "$PASSWORD_FILE")
case "$mode" in 600|400) ;; *) die "PASSWORD_FILE is mode $mode; chmod 600 it" ;; esac
command -v python3 >/dev/null || die "python3 is needed to read the answers"

RUN_DIR=${RUN_DIR:-$HOME/lc-headless}
WAIT_S=${WAIT_S:-180}
CONF=$RUN_DIR/config
OUT=$RUN_DIR/answers
rm -rf "$RUN_DIR"; mkdir -p "$RUN_DIR/home" "$OUT"
C=("$LOGOSCTL" --config-dir "$CONF")
n=0
# run ARGS…: one logosctl call (60 s alarm); its answer is kept in $OUT/<n>.txt and shown cut.
run() {
  n=$((n + 1)); log "\$ logosctl $*"
  /usr/bin/perl -e 'alarm 60; exec @ARGV' "${C[@]}" "$@" > "$OUT/$n.txt" 2>&1
  local rc=$?
  cut -c1-400 "$OUT/$n.txt" | sed -n '1,8p'; log "rc $rc"
  LAST=$OUT/$n.txt
}
# pick FILE KEY.PATH: the value at KEY.PATH in the first JSON object of FILE that has it
# (answers may wrap the module's JSON text in another JSON or in plain text).
pick() {
  python3 - "$1" "$2" <<'PY'
import json, sys
text, path = open(sys.argv[1], errors="replace").read(), sys.argv[2].split(".")
def objs(t):
    d = json.JSONDecoder()
    for i, ch in enumerate(t):
        if ch in "{[\"":
            try:
                v, _ = d.raw_decode(t[i:])
                yield v
            except ValueError:
                pass
def walk(v):
    if isinstance(v, str) and v.lstrip()[:1] in ("{", "["):
        yield from (w for o in objs(v) for w in walk(o))
    elif isinstance(v, dict):
        yield v
        for x in v.values():
            yield from walk(x)
    elif isinstance(v, list):
        for x in v:
            yield from walk(x)
for o in (w for top in objs(text) for w in walk(top)):
    cur = o
    for k in path:
        if isinstance(cur, dict) and k in cur:
            cur = cur[k]
        else:
            break
    else:
        print(cur if isinstance(cur, str) else json.dumps(cur))
        sys.exit(0)
print("null")
PY
}
# wait_for KEY: poll lc_status until its KEY (last_plan / last_run) is set.
wait_for() {
  local t0=$(date +%s)
  while :; do
    run call lez_light_client lc_status > /dev/null
    [ "$(pick "$LAST" "value.$1")" != "null" ] && return 0
    [ $(( $(date +%s) - t0 )) -ge "$WAIT_S" ] && { log "no $1 after $WAIT_S s"; return 1; }
    sleep 3
  done
}

log "daemon start (config $CONF)"
HOME="$RUN_DIR/home" "${C[@]}" daemon start --detach 2>&1 | tail -1
for f in "$LEZ_CORE_LGX" "$BEACON_LGX" "$LC_LGX"; do run install "$f" -y > /dev/null; done
# Only lez_light_client is loaded by hand: the host brings up beacon_api_module (a dependency) and
# lez_core (an optional dependency, installed above) with it. If lez_core does not come up, the
# job's first call answers "lez_core is not loaded: run `logosctl module load lez_core` first".
run module load lez_light_client
run call lez_light_client config
run call lez_light_client lc_status

CFG=$(python3 - <<'PY'
import json, os, sys
cfg = {
    "program": os.environ["LC_PROGRAM"],
    "instance": os.environ["LC_INSTANCE"],
    "operator": os.environ["LC_OPERATOR"],
    "wallet": {"config_path": os.environ["WALLET_CONFIG"], "storage_path": os.environ["WALLET_STORAGE"], "password_file": os.environ["PASSWORD_FILE"]},
    "dry_run": True,
}
try:
    extra = json.loads(os.environ.get("LC_EXTRA_JSON") or "{}")
except ValueError as e:
    sys.exit(f"LC_EXTRA_JSON is not JSON ({e.msg})")
if not isinstance(extra, dict):
    sys.exit("LC_EXTRA_JSON must be a JSON object")
def password_keys(v, path=""):
    if isinstance(v, dict):
        for k, x in v.items():
            if k.lower() != "password_file" and any(w in k.lower() for w in ("password", "passwd", "passphrase", "pass", "pwd")):
                yield path + k
            yield from password_keys(x, path + k + ".")
    elif isinstance(v, list):
        for x in v:
            yield from password_keys(x, path)
bad = list(password_keys(extra))
if bad:
    sys.exit("LC_EXTRA_JSON names a password (" + ", ".join(bad) + "): the password comes only from PASSWORD_FILE")
cfg.update(extra)
print(json.dumps(cfg, separators=(",", ":")))
PY
)
[ -n "$CFG" ] || die "no lc_configure settings (see the line above)"
run call lez_light_client lc_configure "$CFG"
[ "$(pick "$LAST" success)" = "True" ] || [ "$(pick "$LAST" success)" = "true" ] || log "lc_configure did not answer success: see $LAST"

run call lez_light_client lc_plan
if wait_for last_plan; then
  log "plan decision: $(pick "$LAST" value.last_plan.result.decision)"
  log "plan alarm:    $(pick "$LAST" value.last_plan.result.alarm)"
  log "plan gate:     $(pick "$LAST" value.last_plan.result.period_gate)"
  log "plan error:    $(pick "$LAST" value.last_plan.error)"
fi
run call lez_light_client lc_run_once
if wait_for last_run; then
  log "dry run:       $(pick "$LAST" value.last_run.result.simulation)"
  log "dry run error: $(pick "$LAST" value.last_run.error)"
fi
run call lez_light_client lc_start
log "lc_start with dry_run on (must refuse): $(pick "$LAST" error)"
run call lez_light_client lc_status
log "job state: $(pick "$LAST" value.state) / $(pick "$LAST" value.detail)"

# The password must be nowhere: the daemon's logs, the job's files, every answer above.
log "password check (counts only; the password itself is never printed):"
if [ -s "$PASSWORD_FILE" ]; then
  files=$( { find "$CONF" "$RUN_DIR/home" -type f \( -name "*.log" -o -name "*.json" -o -name "*.txt" \) 2>/dev/null; find "$OUT" -type f; } | sort -u)
  hits=0
  while IFS= read -r f; do
    c=$(grep -c -F -f <(head -n 1 "$PASSWORD_FILE" | tr -d '\r\n') "$f" 2>/dev/null) || c=0
    [ "$c" -gt 0 ] && { log "  FOUND in $f ($c lines)"; hits=$((hits + c)); }
  done <<< "$files"
  log "  files checked: $(echo "$files" | grep -c .), lines with the password: $hits"
else
  log "  PASSWORD_FILE is empty: nothing to look for"
fi
log "job files:"; find "$CONF" "$RUN_DIR/home" \( -name follower.log -o -name status.json -o -name job-config.json \) 2>/dev/null | sed -n '1,10p'

T0=$(date +%s); run daemon stop; log "stop took $(( $(date +%s) - T0 )) s"
sleep 3
log "processes left:"; pgrep -fl "$CONF" | sed -n '1,10p'
log "daemon log tail:"; find "$CONF" -name daemon.log -exec tail -15 {} \; 2>/dev/null | cut -c1-260
log END
