#!/bin/bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# headless-read-check.sh: lez_light_client's read calls under a headless Logos Core daemon
# (logosctl), against a live instance. Read-only: no wallet, nothing is sent. It installs
# beacon_api_module, lez_core and lez_light_client, loads lez_light_client (the host brings up
# the other two with it), and checks:
#   - config(): answers, and names this build (`build.commit`);
#   - instance(): the instance id recomputed from its config equals the one asked for;
#   - head(): a verified head (slot, period, execution block hash, update count);
#   - is_recorded(<head's block hash>): `recorded`;
# then stops the daemon and checks that no process of its session is left.
#
# Everything but the instance comes from the environment (no defaults for the paths):
#   LOGOSCTL        logosctl binary (Logos Core 0.4.x headless; the dev build for nix-built -dev variants)
#   BEACON_LGX      beacon_api_module .lgx
#   LEZ_CORE_LGX    lez_core .lgx
#   LC_LGX          this module's .lgx
# Optional:
#   LEZ_RPC, LC_PROGRAM, LC_INSTANCE   read another instance (default: the module's own defaults,
#                   the instance on the public Logos testnet; set all three or none)
#   RUN_DIR         scratch folder for the daemon's config dir and HOME (default $HOME/lc-read-check;
#                   wiped at the start)
#   WAIT_S          how long to keep asking a read that answers "busy" (default 90)
# Prints one PASS or FAIL line per check, then READ CHECK OK or READ CHECK NOT OK; exits 0 or 1.
set -u
log() { echo "$(date -u +%H:%M:%S) $*"; }
die() { log "STOP: $*"; exit 1; }

for v in LOGOSCTL BEACON_LGX LEZ_CORE_LGX LC_LGX; do
  [ -n "${!v:-}" ] || die "set $v (see the top of this script)"
done
for f in "$LOGOSCTL" "$BEACON_LGX" "$LEZ_CORE_LGX" "$LC_LGX"; do
  [ -e "$f" ] || die "missing: $f"
done
set_some=0; for v in LEZ_RPC LC_PROGRAM LC_INSTANCE; do [ -n "${!v:-}" ] && set_some=$((set_some + 1)); done
case $set_some in 0|3) ;; *) die "set all of LEZ_RPC, LC_PROGRAM and LC_INSTANCE, or none" ;; esac
command -v python3 >/dev/null || die "python3 is needed to read the answers"

RUN_DIR=${RUN_DIR:-$HOME/lc-read-check}
WAIT_S=${WAIT_S:-90}
rm -rf "${RUN_DIR:?}"; mkdir -p "$RUN_DIR/home" "$RUN_DIR/session" || die "cannot make $RUN_DIR"
C=("$LOGOSCTL" --config-dir "$RUN_DIR/session")
OUT=$RUN_DIR/last.json
fails=0
pass() { echo "PASS $*"; }
fail() { echo "FAIL $*"; fails=$((fails + 1)); }

# One call; the module's answer (the `result` string, itself JSON) is written to $OUT.
call() {
  "${C[@]}" call lez_light_client "$@" > "$RUN_DIR/raw.json" 2>&1
  python3 -I -B - "$RUN_DIR/raw.json" "$OUT" <<'EOF'
import json, sys
raw = open(sys.argv[1]).read()
try:
    r = json.loads(raw)
    inner = json.loads(r["result"]) if isinstance(r.get("result"), str) else r.get("result", r)
except Exception:
    inner = {"success": False, "error": raw.strip()[:300]}
json.dump(inner, open(sys.argv[2], "w"))
EOF
}
# A read: asked again while it answers busy, or while the module's object is not yet published (a
# slow first load: the host can report "loaded" before the plugin answers), up to WAIT_S seconds.
read_call() {
  local end=$(( $(date +%s) + WAIT_S ))
  while :; do
    call "$@"
    python3 -I -B -c 'import json,sys; a=json.load(open(sys.argv[1])); e=a.get("error"); sys.exit(0 if a.get("busy") or (isinstance(e, dict) and e.get("code") == "object_unavailable") else 1)' "$OUT" || return 0
    [ "$(date +%s)" -ge "$end" ] && return 0
    sleep 2
  done
}
# field PATH: a value of the last answer's `value`, dotted path.
field() { python3 -I -B -c '
import json, sys
v = json.load(open(sys.argv[1])).get("value")
for k in sys.argv[2].split("."):
    v = v.get(k) if isinstance(v, dict) else None
print("" if v is None else (json.dumps(v) if isinstance(v, (dict, list, bool)) else v))' "$OUT" "$1"; }
ok_answer() { python3 -I -B -c 'import json,sys; a=json.load(open(sys.argv[1])); sys.exit(0 if a.get("success") else 1)' "$OUT"; }
err_text() { python3 -I -B -c 'import json,sys; print(str(json.load(open(sys.argv[1])).get("error"))[:200])' "$OUT"; }

log "daemon: $(HOME="$RUN_DIR/home" "${C[@]}" daemon start --detach 2>&1 | sed -n 1p)"
for i in $(seq 1 20); do [ -s "$RUN_DIR/session/client/auto.json" ] && break; sleep 1; done
[ -s "$RUN_DIR/session/client/auto.json" ] || die "the daemon wrote no client token"
for f in "$BEACON_LGX" "$LEZ_CORE_LGX" "$LC_LGX"; do
  "${C[@]}" install "$f" -y > "$RUN_DIR/install.json" 2>&1
  if grep -q '"status":"ok"' "$RUN_DIR/install.json"; then pass "install $(basename "$f")"; else fail "install $(basename "$f"): $(sed -n 1p "$RUN_DIR/install.json" | cut -c1-200)"; fi
done
"${C[@]}" module load lez_light_client > "$RUN_DIR/load.json" 2>&1
if grep -q '"status":"ok"' "$RUN_DIR/load.json"; then pass "module load lez_light_client"; else fail "module load: $(sed -n 1p "$RUN_DIR/load.json" | cut -c1-200)"; fi

read_call config
if ok_answer; then pass "config: build $(field build.commit) $(field build.built), version $(field module_version)"; else fail "config: $(err_text)"; fi
if [ -n "${LEZ_RPC:-}" ]; then
  call set_sequencer "$LEZ_RPC"; ok_answer || fail "set_sequencer: $(err_text)"
  call set_instance "$LC_PROGRAM" "$LC_INSTANCE"; ok_answer || fail "set_instance: $(err_text)"
fi
call config; want=$(field instance); log "reading instance $want on $(field sequencer)"

read_call instance
if ok_answer && [ "$(field instance)" = "$want" ] && [ "$(field instance_id_checked)" = true ]; then
  pass "instance: chain $(field chain_id), instance id recomputed from its config, store $(field store_pda)"
else
  fail "instance: $(err_text) (instance $(field instance), checked $(field instance_id_checked))"
fi
read_call head
hash=""
if ok_answer && [ -n "$(field slot)" ] && [ -n "$(field block_hash)" ]; then
  hash=$(field block_hash)
  # Ethereum's finality is read in the background: the first answer says the lag is unknown (pending);
  # ask again, up to WAIT_S seconds, then name the module's reason if it is still missing.
  end=$(( $(date +%s) + WAIT_S ))
  while [ -z "$(field ethereum.finalized_slot)" ] && [ "$(date +%s)" -lt "$end" ]; do sleep 3; read_call head; done
  eth="Ethereum finality not read ($(field ethereum.error))"
  [ -n "$(field ethereum.finalized_slot)" ] && eth="Ethereum finalized $(field ethereum.finalized_slot) via $(field ethereum.source) (lag $(field ethereum.lag_slots) slots)"
  pass "head: slot $(field slot), period $(field period), block $hash, $(field updates) updates; $eth"
else
  fail "head: $(err_text)"
fi
if [ -n "$hash" ]; then
  read_call is_recorded "$hash" block_hash
  if ok_answer && [ "$(field answer)" = recorded ]; then pass "is_recorded $hash: recorded"; else fail "is_recorded: $(err_text) ($(field answer))"; fi
fi

"${C[@]}" daemon stop > /dev/null 2>&1
sleep 3
left=$(pgrep -f "$RUN_DIR/session" | wc -l | tr -d ' ')
if [ "$left" = 0 ]; then pass "daemon stopped, no process left"; else fail "$left processes of this session left"; fi
if [ "$fails" = 0 ]; then echo "READ CHECK OK"; exit 0; fi
echo "READ CHECK NOT OK ($fails)"; exit 1
