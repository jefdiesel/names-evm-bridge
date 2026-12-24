#!/bin/bash
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# service-run.sh: the program a LaunchAgent or a systemd user unit runs for one role's headless Logos Core daemon
# (install-service.sh writes the agent and copies this file next to its service.conf; docs/OPERATOR.md "As a
# service"). bash 3.2 (macOS /bin/bash) and later.
#
#   service-run.sh <service.conf>
#
# 1. starts `logosctl --config-dir D daemon start` (the foreground daemon) as its child, in its own process group,
#    and waits for `daemon status` to answer 0;
# 2. runs the role's steps (`module load M`, `call M METHOD ARGS`) in order. logosctl 0.4.0 has no autoload, so a
#    module load is a client call on every start. A step that fails (an exit other than 0, or an answer with
#    "status":"error" or "success":false) is logged and tried again after STEP_RETRY s, the daemon kept up;
# 3. waits on the daemon. SIGTERM / SIGINT (launchd bootout, systemctl stop): `daemon stop` (the modules unload
#    their jobs; measured about 1 s), exit 0. The daemon exiting by itself: exit 1 when it failed or was killed (the
#    agent restarts after its throttle), exit 0 when it exited cleanly (a `daemon stop` by hand, a plain kill): the
#    service then stays stopped until it is started again.
#
# service.conf is KEY=VALUE lines, read literally (never sourced): LABEL, LOGOSCTL, CONFIG_DIR, LOG, STOP_TIMEOUT,
# STEP_TIMEOUT, STEP_RETRY, and one STEP= line per step. No password is in it, in argv or in the environment: each
# module reads the password file named in its own stored config.
set -u
CONF=${1:-}
[ -n "$CONF" ] && [ -f "$CONF" ] || { echo "service-run: usage: service-run.sh <service.conf>" >&2; exit 2; }

LABEL="" LOGOSCTL="" CONFIG_DIR="" LOG="" STOP_TIMEOUT=30 STEP_TIMEOUT=120 STEP_RETRY=300
NSTEPS=0
while IFS= read -r line || [ -n "$line" ]; do
  case $line in ''|'#'*) continue ;; esac
  k=${line%%=*} v=${line#*=}
  case $k in
    LABEL|LOGOSCTL|CONFIG_DIR|LOG|STOP_TIMEOUT|STEP_TIMEOUT|STEP_RETRY) printf -v "$k" '%s' "$v" ;;
    STEP) eval "STEP_$NSTEPS=\$v"; NSTEPS=$((NSTEPS + 1)) ;;
    *) echo "service-run: unknown key '$k' in $CONF" >&2; exit 2 ;;
  esac
done < "$CONF"
for k in LABEL LOGOSCTL CONFIG_DIR LOG; do
  [ -n "${!k}" ] || { echo "service-run: $CONF has no $k" >&2; exit 2; }
done
for k in STOP_TIMEOUT STEP_TIMEOUT STEP_RETRY; do
  case ${!k} in ''|*[!0-9]*) echo "service-run: $k=${!k} in $CONF: give whole seconds" >&2; exit 2 ;; esac
done

# the log: this run's own file descriptor (the agent's console file only sees what comes before this line)
mkdir -p "$(dirname "$LOG")"
if [ -f "$LOG" ] && [ $(( $(wc -c < "$LOG") )) -gt 1048576 ]; then mv -f "$LOG" "$LOG.1"; fi
exec >> "$LOG" 2>&1
log() { echo "$(date -u +%Y-%m-%dT%H:%M:%SZ) [$$] $*"; }

# to N: B becomes the prefix that ends a command after N s (perl's alarm, else coreutils timeout, else none). A
# prefix, not a function, so a command started with `&` is the process itself (a SIGTERM to $! reaches it).
if PERL=$(command -v perl); then to() { B=("$PERL" -e 'alarm shift; exec @ARGV or exit 127' "$1"); }
elif command -v timeout > /dev/null; then to() { B=(timeout "$1"); }
else to() { B=(env); }; fi
C=("$LOGOSCTL" --config-dir "$CONFIG_DIR")

STOP=0
trap 'STOP=1' TERM INT

# nap N: sleep N s; a SIGTERM ends it at once
nap() { sleep "$1" & local p=$!; wait "$p" 2>/dev/null; kill "$p" 2>/dev/null; wait "$p" 2>/dev/null; return 0; }

# in_bg OUT CMD...: CMD in the background (so a SIGTERM is seen while it runs), its output in OUT; returns its exit,
# or 143 when a stop came first (CMD is then ended)
in_bg() {
  local out=$1 p rc; shift
  "$@" > "$out" 2>&1 &
  p=$!
  while :; do
    wait "$p"; rc=$?
    if kill -0 "$p" 2>/dev/null; then
      [ "$STOP" = 1 ] || continue
      kill -TERM "$p" 2>/dev/null; wait "$p" 2>/dev/null
      return 143
    fi
    return "$rc"
  done
}

DPID="" DRC=""
alive() { [ -n "$DPID" ] && [ -z "$DRC" ] && kill -0 "$DPID" 2>/dev/null; }
# reap: the daemon's exit status into DRC (once)
reap() { [ -n "$DRC" ] && return 0; wait "$DPID" 2>/dev/null; DRC=$?; }

# finish CODE: stop the daemon if it still runs, wait for it, exit CODE
finish() {
  local code=$1 t0 rc
  t0=$(date +%s)
  if alive; then
    log "stop: daemon stop"
    to "$((STOP_TIMEOUT > 10 ? STOP_TIMEOUT - 5 : 5))"; "${B[@]}" "${C[@]}" daemon stop > /dev/null 2>&1; rc=$?
    if [ "$rc" != 0 ] && alive; then log "daemon stop answered $rc: SIGTERM to the daemon (pid $DPID)"; kill -TERM "$DPID" 2>/dev/null; fi
    while [ -z "$DRC" ]; do
      wait "$DPID" 2>/dev/null; rc=$?
      kill -0 "$DPID" 2>/dev/null || DRC=$rc
    done
    log "stopped in $(( $(date +%s) - t0 )) s (daemon exit $DRC)"
  fi
  exit "$code"
}

# after the daemon ended by itself: 0 when it exited cleanly, else 1 (the agent restarts it)
ended() {
  reap
  if [ "$DRC" = 0 ]; then
    log "the daemon exited cleanly (a daemon stop, or SIGTERM, not from this service): the service stays stopped until it is started again"
    exit 0
  fi
  log "the daemon ended with $DRC (>128: killed by signal $((DRC > 128 ? DRC - 128 : 0))): exit 1, the agent restarts it after its throttle"
  exit 1
}

# step_ok OUT RC: the step's exit and its answer
step_ok() {
  [ "$2" = 0 ] || return 1
  ! grep -Eq '"status" ?: ?"error"|success\\?" ?: ?false' "$1"
}

log "start $LABEL: $LOGOSCTL --config-dir $CONFIG_DIR daemon start ($NSTEPS steps)"
"${C[@]}" daemon start > /dev/null &
DPID=$!
OUT=$(mktemp "${TMPDIR:-/tmp}/lez-svc-step.XXXXXX") || finish 1
trap 'rm -f "$OUT"' EXIT
trap 'STOP=1' TERM INT

t0=$(date +%s)
while :; do
  [ "$STOP" = 1 ] && finish 0
  alive || { log "the daemon ended before it was ready"; ended; }
  to 10; if "${B[@]}" "${C[@]}" daemon status > /dev/null 2>&1; then break; fi
  if [ $(( $(date +%s) - t0 )) -ge "$STEP_TIMEOUT" ]; then log "the daemon was not ready in $STEP_TIMEOUT s"; finish 1; fi
  nap 1
done
log "daemon ready (pid $DPID) in $(( $(date +%s) - t0 )) s"

i=0 s=""
while [ "$i" -lt "$NSTEPS" ]; do
  eval "s=\$STEP_$i"
  read -r -a W <<< "$s"
  case ${W[0]:-} in
    load) cmd=(module load "${W[1]:-}") ;;
    call) cmd=(call "${W[@]:1}") ;;
    *) log "step $((i + 1)) '$s': neither load nor call; skipped"; i=$((i + 1)); continue ;;
  esac
  to "$STEP_TIMEOUT"; in_bg "$OUT" "${B[@]}" "${C[@]}" "${cmd[@]}"; rc=$?
  [ "$STOP" = 1 ] && finish 0
  alive || { log "the daemon ended during step $((i + 1)) ($s)"; ended; }
  if step_ok "$OUT" "$rc"; then
    log "step $((i + 1)) ok: $s: $(tr '\n' ' ' < "$OUT" | cut -c1-200)"
    i=$((i + 1))
  else
    log "STEP FAILED $((i + 1)): $s (exit $rc): $(tr '\n' ' ' < "$OUT" | cut -c1-400); again in $STEP_RETRY s, the daemon kept up"
    nap "$STEP_RETRY"
  fi
done
log "ready: $NSTEPS steps done; the jobs run by autostart or the role's start call"

while :; do
  wait "$DPID"; rc=$?
  [ "$STOP" = 1 ] && finish 0
  kill -0 "$DPID" 2>/dev/null && continue
  DRC=$rc
  ended
done
