#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# deploy.sh: deploy the bridge (RFP-022) and its RFP-021 attestation program on a LEZ chain plus the
# Ethereum vault, in order, for milestone M7 (RUNBOOK.md). Not tied to a LEZ release or a network:
# the LEZ side comes from a network profile (NETWORK=networks/<name>.json: LEZ protocol, endpoint,
# channel id, signing zone), and the binaries must be built for that profile's LEZ release
# (scripts/set-lez-version.sh; image ids change with every LEZ tag, so they are pinned at deploy time).
# DRY RUN BY DEFAULT: without --send it checks what it can read and prints every command, sending nothing.
#
#   deploy/deploy.sh [--send] [--env FILE] [--state DIR] PHASE|all
#
# Phases, in order (all = every phase; each records its public results in STATE/ids.env, and a
# later run skips what is recorded):
#   preflight  tools, the network profile, the LEZ endpoint, its LEZ release, channel id and signing zone,
#              the operator wallet, binaries (built for that release), image ids; ROUTE=l1sig also the
#              channel's accredited committee and the L1 fork digest from a Logos Blockchain node (L1_NODE_URL)
#   attest     (ROOT_SOURCE=attest only) deploy eth_attest and eth_attest_probe, immutable
#   programs   G2 start block, then the token and bridge programs (immutable; from ELF_DIR if set)
#   genesis    the G2 genesis state at that start block (outbound_host genesis)
#   vault      Ethereum: anvil = RoundTripDeploy.s.sol here (MockVerifier, local rehearsal only);
#              sepolia = PRINTS the forge command for the owner (his key, his shell) and stops until
#              VAULT and USDC are set in the env file
#   init       LEZ: the two wrapped tokens, Initialize (or InitializeAttested), register both tokens
#              with exactly the vault's denominations; checks the bridge's cfg_id equals the vault's
#   check      read-only: show the bridge, the vault's cfgId/g2State/image ids, print the records
#
# Inputs: the env file (default deploy/deploy.env; template deploy/example.env). Secrets never
# pass through this script: LEE_WALLET_PASSWORD comes from the caller's environment and stays there
# (the CLI reads it), and the Sepolia key is exported by the owner in his own shell for the forge command.
# --send with TARGET=testnet needs CONFIRMED_BY_OWNER=yes in the env file (every immutable answered).
# With NETWORK set, every lez-bridge call carries --network (LEZ_BRIDGE_NETWORK): the CLI itself refuses
# another LEZ release and a chain whose channel id or zone is not the profile's pinned one.
set -uo pipefail
export LC_ALL=C
HERE=$(cd "$(dirname "$0")" && pwd); REPO=$(cd "$HERE/.." && pwd)
SEND=0; ENV_FILE=$HERE/deploy.env; STATE=""; PHASE=""
usage() { sed -n '3,33p' "$0" | sed 's/^# \{0,1\}//'; }
while [ $# -gt 0 ]; do
  case $1 in
    --send) SEND=1; shift ;;
    --env) ENV_FILE=${2:?}; shift 2 ;;
    --state) STATE=${2:?}; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    preflight|attest|programs|genesis|vault|init|check|all) PHASE=$1; shift ;;
    *) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
  esac
done
[ -n "$PHASE" ] || { usage; exit 2; }
[ -f "$ENV_FILE" ] || { echo "no env file $ENV_FILE (copy deploy/example.env)" >&2; exit 2; }
# The env file holds public values only; refuse one that looks like it holds a secret.
if grep -qiE '^[[:space:]]*(export[[:space:]]+)?[A-Z_]*(PRIVATE|SECRET|SEED|MNEMONIC|PASSWORD|_PK)[A-Z_]*[[:space:]]*=' "$ENV_FILE"; then
  echo "$ENV_FILE sets a key, seed or password variable: secrets never go in this file" >&2; exit 2
fi
set -a; . "$ENV_FILE"; set +a
# The network profile fills what the env file leaves empty: the CLI's endpoint (the loopback forwarder,
# else the published one), the channel id and the signing zone to refuse a mismatch with, the LEZ release.
LEZ_PROTOCOL=""; EXPECTED_ZONE_ID=${EXPECTED_ZONE_ID:-}
if [ -n "${NETWORK:-}" ]; then
  case $NETWORK in /*) ;; *) NETWORK=$REPO/$NETWORK ;; esac
  [ -f "$NETWORK" ] || { echo "no network profile $NETWORK" >&2; exit 2; }
  eval "$(python3 -I - "$NETWORK" <<'PY'
import json, shlex, sys
p = json.load(open(sys.argv[1]))
fwd = p.get("lez_rpc_forward") or ""
print("LEZ_PROTOCOL=%s" % shlex.quote(p.get("lez_protocol") or ""))
print("PROFILE_RPC=%s" % shlex.quote(fwd or p.get("lez_rpc") or ""))
print("PROFILE_UPSTREAM=%s" % shlex.quote(p.get("lez_rpc") or "" if fwd else ""))
print("PROFILE_CHANNEL=%s" % shlex.quote(p.get("channel_id") or ""))
print("PROFILE_ZONE=%s" % shlex.quote(p.get("lez_zone_id") or ""))
PY
)"
  [ -n "$LEZ_PROTOCOL" ] || { echo "network profile $NETWORK names no LEZ release yet (lez_protocol is empty): fill it and its other values from what the network publishes" >&2; exit 2; }
  LEZ_RPC=${LEZ_RPC:-$PROFILE_RPC}; EXPECTED_CHANNEL_ID=${EXPECTED_CHANNEL_ID:-$PROFILE_CHANNEL}; EXPECTED_ZONE_ID=${EXPECTED_ZONE_ID:-$PROFILE_ZONE}
  export LEZ_BRIDGE_NETWORK=$NETWORK
fi
: "${TARGET:=testnet}" "${ETH_NETWORK:=sepolia}" "${ROUTE:=trusted-tip}" "${ROOT_SOURCE:=stand-in}"
LEZ_ADMIN=${LEZ_ADMIN:-${OP:-}}; LEZ_FREEZER=${LEZ_FREEZER:-${OP:-}}; LEZ_ATTESTOR=${LEZ_ATTESTOR:-${OP:-}}
STATE=${STATE:-$HERE/state-$TARGET}
mkdir -p "$STATE"; chmod 700 "$STATE"; IDS=$STATE/ids.env; touch "$IDS"; chmod 600 "$IDS"
# shellcheck disable=SC1090
. "$IDS"
SEQ=${LEZ_RPC%/}
ETH0=0x0000000000000000000000000000000000000000

say() { echo "== $*"; }
# tmo SECONDS CMD...: run CMD, kill it (TERM, then KILL) after SECONDS; 124 and a TIMEOUT line on stderr if it
# had to (portable: macOS has no timeout(1)). The watchdog holds no pipe open, so a caller's | tee ends on time.
tmo() {
  local s=$1 pid w rc mark; shift
  mark=$(mktemp "${TMPDIR:-/tmp}/tmo.XXXXXX")
  "$@" & pid=$!
  ( sp=""; trap 'kill $sp 2>/dev/null; exit 0' TERM
    sleep "$s" & sp=$!; wait "$sp"
    echo "TIMEOUT after ${s}s: $(printf '%s ' "$@" | sed -E 's/(--private-key|--secret)[ =][^ ]+/\1 <redacted>/g')" >&2; echo 1 > "$mark"  # never a key in a log
    pkill -TERM -P "$pid" 2>/dev/null; kill -TERM "$pid" 2>/dev/null; sleep 5; kill -KILL "$pid" 2>/dev/null ) < /dev/null > /dev/null 2>> "${TMO_LOG:-/dev/stderr}" &
  w=$!
  wait "$pid"; rc=$?
  kill "$w" 2>/dev/null; wait "$w" 2>/dev/null
  [ -s "$mark" ] && rc=124
  rm -f "$mark"
  return "$rc"
}
die() { echo "FAILED: $*" >&2; exit 1; }
save() { grep -v "^$1=" "$IDS" > "$IDS.tmp"; echo "$1=$2" >> "$IDS.tmp"; mv "$IDS.tmp" "$IDS"; chmod 600 "$IDS"; eval "$1=\$2"; }
lower() { tr '[:upper:]' '[:lower:]'; }
rpc() { curl -s -m 15 -X POST "$SEQ/" -H 'Content-Type: application/json' -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":${2:-[]}}"; }
native() { rpc getAccount "[\"$1\"]" | python3 -I -c '
import json, sys
r = json.load(sys.stdin).get("result")
raw = (((r or {}).get("data") or {}).get("actor_states") or {}).get("11111111111111111111111111111111") or []
print(int.from_bytes(bytes(raw), "little"))'; }
cli() { LEE_WALLET_HOME_DIR=$OPW LEZ_BRIDGE_SEQUENCER=$SEQ "$CLI" "$@"; }
# A command that sends something: printed always, run only with --send. $1 = output file.
send() {
  local out=$1; shift
  local shown=("$@")
  [ "$1" = cli ] && shown=("LEE_WALLET_HOME_DIR=$OPW" "LEZ_BRIDGE_SEQUENCER=$SEQ" "$CLI" "${@:2}")
  echo "+ $(printf '%q ' "${shown[@]}")"
  [ "$SEND" = 1 ] || return 0
  "$@" > "$out" 2>&1 || { tail -20 "$out" | grep -v '^Transaction data'; die "$1 ${2:-} (output $out)"; }
  grep -v '^Transaction data' "$out" | tail -4 | sed 's/^/  /'
}
need_var() { for v in "$@"; do [ -n "${!v:-}" ] || die "set $v in $ENV_FILE"; done; }
recorded() { [ -n "${!1:-}" ]; }

if [ "$SEND" = 1 ] && [ "$TARGET" = testnet ] && [ "${CONFIRMED_BY_OWNER:-no}" != yes ]; then
  die "--send on the testnet needs CONFIRMED_BY_OWNER=yes (the owner answers RUNBOOK.md §4 first)"
fi
if [ "$TARGET" = testnet ] && [ "$ETH_NETWORK" = anvil ]; then die "TARGET=testnet with ETH_NETWORK=anvil: a testnet bridge needs the Sepolia vault"; fi
case $ROUTE in trusted-tip|seqsig|failsafe|l1sig) ;; *) die "ROUTE: trusted-tip, seqsig, failsafe or l1sig" ;; esac
case $ROOT_SOURCE in stand-in|attest) ;; *) die "ROOT_SOURCE: stand-in or attest" ;; esac
[ "$SEND" = 1 ] && say "SENDING (target $TARGET, $SEQ, Ethereum $ETH_NETWORK)" || say "DRY RUN (nothing is sent; --send to send). Target $TARGET, $SEQ, Ethereum $ETH_NETWORK"

# ---------------------------------------------------------------------------------- preflight
# ROUTE=l1sig: the channel's accredited committee and the L1 fork digest, read (GET only) from a Logos
# Blockchain node; the vault phase hands that answer to L1SigDeploy.s.sol as COMMITTEE_JSON.
# ids_match IDS_FILE guest:KEY ...: every listed guest must be in EXPECTED_IDS with the id IDS_FILE gives (KEY=0x..);
# a pair ending in "?" is checked only when EXPECTED_IDS names that guest
ids_match() {
  local f=$1; shift
  python3 -I - "$EXPECTED_IDS" "$f" "$@" <<'PY'
import sys
want = {}
for l in open(sys.argv[1]):
    if "," in l:
        g, i = [x.strip() for x in l.split(",", 1)]
        want[g] = i.lower()
got = dict(l.strip().split("=", 1) for l in open(sys.argv[2]) if "=" in l)
bad = []
for pair in sys.argv[3:]:
    opt = pair.endswith("?")
    g, k = pair.rstrip("?").split(":")
    if g not in want:
        if opt:
            continue
        bad.append(g); print(f"  {g}: not in EXPECTED_IDS")
    elif got.get(k, "").lower() != want[g]:
        bad.append(g); print(f"  {g}: host {got.get(k)} want {want[g]}")
sys.exit(1 if bad else 0)
PY
}

l1sig_preflight() {
  need_var L1_NODE_URL L1SIG_HOST RECLAIM_HOST
  [ -x "$L1SIG_HOST" ] && [ -x "$RECLAIM_HOST" ] || die "L1SIG_HOST or RECLAIM_HOST is not an executable"
  local node=${L1_NODE_URL%/} ch out era
  ch=$(echo "${LEZ_CHAIN_ID#0x}" | lower)
  curl -sf -m 20 "$node/channel/$ch" > "$STATE/channel.json" || die "L1_NODE_URL $node does not answer GET /channel/$ch"
  curl -sf -m 20 "$node/chain/fork" > "$STATE/chain-fork.json" || die "L1_NODE_URL $node does not answer GET /chain/fork"
  out=$(python3 -I - "$STATE/channel.json" "$STATE/chain-fork.json" "${MIN_QUORUM:-}" <<'PY'
import json, re, sys
ch = json.load(open(sys.argv[1]))
fk = json.load(open(sys.argv[2]))
def hx(s):
    return isinstance(s, str) and re.fullmatch(r"(0x)?[0-9a-fA-F]{64}", s) is not None
def bare(s):
    s = s.lower()
    return s[2:] if s.startswith("0x") else s
keys = ch.get("accredited_keys") or []
t = ch.get("configuration_threshold")
tip = ch.get("config_tip_hash")
era = fk.get("fork_digest")
bad = []
if not keys or not all(hx(k) for k in keys):
    bad.append("accredited_keys missing or not 32-byte hex")
elif len({bare(k) for k in keys}) != len(keys):
    bad.append("a key repeats")
if not isinstance(t, int) or t < 1 or 2 * t <= len(keys):
    bad.append(f"configuration_threshold {t} is not a majority of {len(keys)} keys")
elif sys.argv[3] and t < int(sys.argv[3]):
    bad.append(f"threshold {t} is below MIN_QUORUM {sys.argv[3]}")
if not hx(tip):
    bad.append("config_tip_hash missing")
if not hx(era):
    bad.append("fork_digest missing")
if bad:
    print("; ".join(bad))
    sys.exit(1)
print(f"COMMITTEE={len(keys)} keys, threshold {t}, config tip {bare(tip)}")
print("ERA=0x" + bare(era))
PY
) || die "channel $ch committee from $node: $out"
  echo "  l1sig: committee $(sed -n 's/^COMMITTEE=//p' <<<"$out") ($STATE/channel.json)"
  era=$(sed -n 's/^ERA=//p' <<<"$out")
  if [ -n "${EXPECTED_ERA:-}" ]; then
    [ "${era#0x}" = "$(echo "${EXPECTED_ERA#0x}" | lower)" ] || die "the node's fork digest $era is not EXPECTED_ERA $EXPECTED_ERA"
  fi
  save L1SIG_ERA "$era"
  echo "  l1sig: L1 fork digest $era"
  "$L1SIG_HOST" ids > "$STATE/l1sig-ids.txt" 2>&1 || die "l1sig ids"
  "$RECLAIM_HOST" ids > "$STATE/reclaim-ids.txt" 2>&1 || die "reclaim_host ids"
  sed 's/^/  /' "$STATE/l1sig-ids.txt" "$STATE/reclaim-ids.txt"
  if [ -n "${EXPECTED_IDS:-}" ]; then
    ids_match "$STATE/l1sig-ids.txt" outbound_guest_l1sig:UPDATE_IMAGE_ID l1sig_aux_guest:AUX_IMAGE_ID \
      || die "the l1sig host's image ids differ from EXPECTED_IDS (build it from the reproducible ELFs)"
    ids_match "$STATE/reclaim-ids.txt" reclaim_guest:RECLAIM_IMAGE_ID \
      || die "reclaim_host's image id differs from EXPECTED_IDS (build it from the reproducible ELFs)"
    echo "  l1sig and reclaim ids match $EXPECTED_IDS"
  fi
}

preflight() {
  say "preflight"
  need_var LEZ_RPC OPW OP CLI HOST ETH_RPC
  [ -n "${NETWORK:-}" ] && echo "  network profile $NETWORK (LEZ $LEZ_PROTOCOL${PROFILE_UPSTREAM:+; published endpoint $PROFILE_UPSTREAM, served on $LEZ_RPC by deploy/lez-loopback-forward.py})"
  [ "$TARGET" != testnet ] || [ -n "${NETWORK:-}" ] || die "TARGET=testnet needs NETWORK=networks/<name>.json (its LEZ release, endpoint, channel id)"
  for t in curl python3 cast forge; do command -v $t >/dev/null || die "missing $t"; done
  [ -x "$CLI" ] && [ -x "$HOST" ] || die "CLI or HOST is not an executable"
  [ -z "${LEE_WALLET_PASSWORD+x}" ] && die "export LEE_WALLET_PASSWORD in your shell (empty for an unencrypted wallet); never put it in a file"
  local h; h=$(rpc getLastBlockId) ; grep -q '"result"' <<<"$h" || die "LEZ_RPC $SEQ does not answer getLastBlockId: $h"
  echo "  LEZ height $(python3 -c 'import json,sys;print(json.load(sys.stdin)["result"])' <<<"$h")"
  cli chain-id > "$STATE/chain-id.txt" 2>&1 || { tail -5 "$STATE/chain-id.txt"; die "lez-bridge chain-id (another LEZ release than the profile's, or the chain is not answering)"; }
  local chan zone proto; chan=$(sed -n 's/^LEZ_CHAIN_ID=//p' "$STATE/chain-id.txt"); zone=$(sed -n 's/^LEZ_ZONE_ID=//p' "$STATE/chain-id.txt")
  proto=$(sed -n 's/^LEZ_PROTOCOL=//p' "$STATE/chain-id.txt")
  [ -n "$chan" ] || die "could not read the chain's channel id (lez-bridge chain-id)"
  echo "  CLI built for LEZ ${proto:-?}; channel id $chan; signing zone ${zone:-none (this LEZ release signs no zone)}"
  [ -z "$LEZ_PROTOCOL" ] || [ "$proto" = "$LEZ_PROTOCOL" ] || die "the CLI is built for LEZ $proto, the profile is LEZ $LEZ_PROTOCOL (scripts/set-lez-version.sh $LEZ_PROTOCOL, then rebuild)"
  if [ -n "${EXPECTED_ZONE_ID:-}" ]; then
    [ "$(echo "${zone#0x}" | lower)" = "$(echo "${EXPECTED_ZONE_ID#0x}" | lower)" ] || die "signing zone ${zone:-none} is not the profile's $EXPECTED_ZONE_ID"
  fi
  [ -n "$zone" ] && save LEZ_SIGNING_ZONE "$zone"
  save LEZ_RELEASE_BUILT "${proto:-}"
  if [ -n "${EXPECTED_CHANNEL_ID:-}" ]; then
    [ "$(echo "${chan#0x}" | lower)" = "$(echo "${EXPECTED_CHANNEL_ID#0x}" | lower)" ] || die "channel id $chan is not EXPECTED_CHANNEL_ID $EXPECTED_CHANNEL_ID"
  elif [ "$TARGET" = testnet ]; then die "set EXPECTED_CHANNEL_ID (as Logos publishes it) for the testnet"; fi
  save LEZ_CHAIN_ID "0x${chan#0x}"
  local bal; bal=$(native "$OP")
  echo "  operator $OP native balance ${bal:-unknown}"
  [ "$TARGET" != testnet ] || [ "${bal:-0}" -gt 0 ] 2>/dev/null || die "the operator holds no native LEZ on the testnet"
  "$HOST" ids > "$STATE/host-ids.txt" 2>&1 || die "outbound_host ids"
  sed 's/^/  /' "$STATE/host-ids.txt"
  # The outbound host's guests pin the privacy circuit of ONE LEZ release: it must be the chain's.
  local circ want; circ=$(sed -n 's/^PRIVACY_CIRCUIT_ID=0x//p' "$STATE/host-ids.txt" | lower)
  want=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["protocols"].get(sys.argv[2], {}).get("privacy_circuit_id") or "")' "$REPO/networks/lez-protocols.json" "${proto:-}")
  [ -z "$want" ] || [ "$circ" = "$want" ] || die "outbound_host pins privacy circuit $circ, LEZ $proto's is $want (networks/lez-protocols.json): build it for LEZ $proto"
  echo "  outbound_host pins LEZ ${proto:-?}'s privacy circuit; its image ids are this LEZ release's (re-pinned per LEZ version)"
  if [ -n "${EXPECTED_IDS:-}" ]; then
    # release_guest is pinned by every route's vault; the trusted-tip update only by that route's. The failsafe
    # update guest is not in the reproducible build (no EXPECTED_IDS line): checked only if one is given.
    local need=(release_guest:RELEASE_IMAGE_ID "outbound_guest_trusted_tip:UPDATE_IMAGE_ID_TRUSTED_TIP?" "outbound_guest_failsafe:UPDATE_IMAGE_ID_FAILSAFE?")
    [ "$ROUTE" = trusted-tip ] && need[1]=outbound_guest_trusted_tip:UPDATE_IMAGE_ID_TRUSTED_TIP
    ids_match "$STATE/host-ids.txt" "${need[@]}" \
      || die "outbound_host's image ids differ from EXPECTED_IDS, or EXPECTED_IDS lacks a pinned guest (build from the repro build's ids.txt)"
    echo "  outbound_host ids match $EXPECTED_IDS"
  else
    echo "  NOTE: no EXPECTED_IDS: image ids are this build's, not the reproducible build's"
  fi
  if [ -n "${ELF_DIR:-}" ]; then
    (cd "$ELF_DIR" && shasum -a 256 -c SHA256SUMS >/dev/null 2>&1) || die "ELF_DIR SHA256SUMS does not verify"
    echo "  ELF_DIR $ELF_DIR verifies (SHA256SUMS)"
  fi
  if [ "$ROUTE" = l1sig ]; then l1sig_preflight; fi
  local cid; cid=$(cast chain-id --rpc-url "$ETH_RPC" 2>/dev/null) || die "ETH_RPC does not answer"
  case $ETH_NETWORK in sepolia) [ "$cid" = 11155111 ] || die "ETH_RPC chain id $cid is not Sepolia" ;; anvil) [ "$cid" = 31337 ] || die "ETH_RPC chain id $cid is not anvil's 31337" ;; esac
  save EVM_CHAIN_ID "$cid"
  echo "  Ethereum chain id $cid"
}

elf_arg() { [ -n "${ELF_DIR:-}" ] && [ -f "$ELF_DIR/$1.bin" ] && echo "--elf $ELF_DIR/$1.bin"; }
# With ELF_DIR set, every program comes from it: a missing ELF stops the deploy (the CLI's embedded guest is
# the native build, whose id depends on the build folder). Call before the `send` that uses elf_arg.
need_elf() { [ -z "${ELF_DIR:-}" ] || [ -f "$ELF_DIR/$1.bin" ] || die "ELF_DIR $ELF_DIR has no $1.bin: refusing to deploy the embedded (native) build"; }

# ---------------------------------------------------------------------------------- attest (RFP-021)
attest() {
  [ "$ROOT_SOURCE" = attest ] || { say "attest: skipped (ROOT_SOURCE=$ROOT_SOURCE)"; return 0; }
  say "attest: eth_attest and its reference consumer, immutable"
  if ! recorded ATTEST_PROGRAM; then
    # The light client WITH the public update path (DECISIONS.md D13): methods/attest_guest_public, from ELF_DIR (the
    # reproducible build, scripts/repro-attest-public) or ATTEST_ELF. methods/attest_guest, the one the CLI embeds, has
    # none: an instance of it refuses every public update (RFP021-E12), so each update would need a private proof.
    local aelf want got
    if [ -n "${ELF_DIR:-}" ]; then
      need_elf attest_guest_public; aelf=$ELF_DIR/attest_guest_public.bin
      if [ -n "${EXPECTED_IDS:-}" ]; then
        want=$(sed -n 's/^attest_guest_public, 0x//p' "$EXPECTED_IDS" | sed -n 1p)
        [ -n "$want" ] || die "EXPECTED_IDS $EXPECTED_IDS has no attest_guest_public line (the reproducible build's ids.txt)"
      fi
    elif [ -n "${ATTEST_ELF:-}" ]; then
      [ -f "$ATTEST_ELF" ] || die "ATTEST_ELF $ATTEST_ELF is not a file"; aelf=$ATTEST_ELF
    else
      die "ROOT_SOURCE=attest needs the light client with the public update path: set ELF_DIR (the reproducible build) or ATTEST_ELF (methods/attest_guest_public); the CLI's embedded attest guest has none"
    fi
    send "$STATE/deploy-attest.txt" cli deploy --which attest --payer "$OP" --elf "$aelf"
    if [ "$SEND" = 1 ]; then
      grep -qx immutable "$STATE/deploy-attest.txt" || die "eth_attest not immutable"
      got=$(sed -n 's/^image id //p' "$STATE/deploy-attest.txt" | sed -n 1p)
      [ -z "${want:-}" ] || [ "$got" = "$want" ] || die "eth_attest image id ${got:-?} is not EXPECTED_IDS's attest_guest_public $want"
      save ATTEST_PROGRAM "$(sed -n 's/^program //p' "$STATE/deploy-attest.txt" | sed -n 1p)"
      echo "  eth_attest: image $got (attest_guest_public: the public update path)"
    fi
  fi
  if ! recorded ATTEST_PROBE; then
    need_elf attest_probe_guest
    # shellcheck disable=SC2046
    send "$STATE/deploy-probe.txt" cli deploy --which attest-probe --payer "$OP" $(elf_arg attest_probe_guest)
    [ "$SEND" = 1 ] && save ATTEST_PROBE "$(sed -n 's/^program //p' "$STATE/deploy-probe.txt" | sed -n 1p)"
  fi
  echo "  next (RUNBOOK §6.2, not scripted): the instance, by public-demo/prove/lc-handoff.sh from its own folder L (AP=${ATTEST_PROGRAM:-<AP>}"
  echo "  in L/run/ids.env): \`newkey\`, fund that payer from $OP (--to-initial-key), then \`init\` (lez-bridge attest init at"
  echo "  Sepolia's finalized checkpoint); set ATTEST_INSTANCE in $ENV_FILE; after the deploy, \`L=L lc-handoff.sh start\`"
}

# ---------------------------------------------------------------------------------- programs
programs() {
  say "programs: G2 start block, then token and bridge (immutable)"
  if ! recorded G2_START; then
    if [ "$ROUTE" = l1sig ] && [ -z "${CHECKPOINT_MSG:-}" ] && [ -n "${L1_NODE_URL:-}" ]; then
      # ROUTE=l1sig: start at the newest LEZ block whose L1 post is already final, not at the tip: the vault phase
      # then finds its CHECKPOINT_MSG at once instead of about 8 h later (l1sig-checkpoint.py --newest-final)
      [ -n "${L1SIG_ERA:-}" ] && [ -n "${LEZ_CHAIN_ID:-}" ] || die "G2_START: run preflight first (it records the channel id and the L1 fork digest)"
      local nf=(python3 -I "$HERE/l1sig-checkpoint.py" --newest-final --node "$L1_NODE_URL" --channel "$LEZ_CHAIN_ID" --era "$L1SIG_ERA" --work "$STATE/checkpoint-start")
      if [ "$SEND" = 1 ]; then
        local out
        out=$("${nf[@]}" 2> "$STATE/checkpoint-start.err") || die "G2_START: no final post of the channel found: $(tail -1 "$STATE/checkpoint-start.err")"
        save G2_START "$(sed -n 's/^G2_START=//p' <<<"$out")"
        echo "  G2_START $G2_START: the newest LEZ block whose L1 post is final$(sed -n 's/^  post: LEZ block [0-9]*//p' <<<"$out")"
      else
        echo "+ ${nf[*]}   # G2_START: the newest LEZ block whose L1 post is final"
      fi
    elif [ "$SEND" = 1 ]; then save G2_START "$("$HOST" last --rpc "$SEQ")"; else echo "+ $HOST last --rpc $SEQ   # G2_START"; fi
  fi
  if ! recorded TP; then
    need_elf token_guest
    # shellcheck disable=SC2046
    send "$STATE/deploy-token.txt" cli deploy --which token --payer "$OP" $(elf_arg token_guest)
    [ "$SEND" = 1 ] && { grep -qx immutable "$STATE/deploy-token.txt" || die "token program not immutable"; save TP "$(sed -n 's/^program //p' "$STATE/deploy-token.txt" | sed -n 1p)"; }
  fi
  if ! recorded BP; then
    need_elf bridge_guest
    # shellcheck disable=SC2046
    send "$STATE/deploy-bridge.txt" cli deploy --which bridge --payer "$OP" $(elf_arg bridge_guest)
    [ "$SEND" = 1 ] && { grep -qx immutable "$STATE/deploy-bridge.txt" || die "bridge program not immutable"; save BP "$(sed -n 's/^program //p' "$STATE/deploy-bridge.txt" | sed -n 1p)"; }
  fi
  [ "$SEND" = 1 ] || return 0
  save PROGRAM_ID "$(cli program-id --bridge "$BP" | sed -n 's/^PROGRAM_ID=//p')"
  if [ "$ROOT_SOURCE" = attest ]; then
    need_var ATTEST_PROGRAM ATTEST_INSTANCE
    save ZONE_ID "$("$CLI" source-id --attest-program "$ATTEST_PROGRAM" --instance "$ATTEST_INSTANCE" | sed -n 's/^ZONE_ID=//p')"
  else
    save ZONE_ID "$("$CLI" source-id | sed -n 's/^ZONE_ID=//p')"
  fi
  echo "  token $TP, bridge $BP, PROGRAM_ID $PROGRAM_ID, ZONE_ID $ZONE_ID, G2 start $G2_START"
}

# ---------------------------------------------------------------------------------- genesis
genesis() {
  say "genesis: the G2 state at block ${G2_START:-<G2_START>} for bridge ${BP:-<BP>}"
  recorded G2_STATE && { echo "  recorded: $G2_STATE"; return 0; }
  mkdir -p "$STATE/blocks"
  send "$STATE/genesis.txt" "$HOST" genesis --rpc "$SEQ" --dir "$STATE/blocks" --block "${G2_START:-<G2_START>}" --bridge "${BP:-<BP>}" --out "$STATE/state0.bin"
  [ "$SEND" = 1 ] && save G2_STATE "$(sed -n 's/^G2_STATE=//p' "$STATE/genesis.txt")"
  return 0
}

update_image() {
  case $ROUTE in
    trusted-tip) sed -n 's/^UPDATE_IMAGE_ID_TRUSTED_TIP=//p' "$STATE/host-ids.txt" ;;
    failsafe) sed -n 's/^UPDATE_IMAGE_ID_FAILSAFE=//p' "$STATE/host-ids.txt" ;;
    seqsig) echo "${SEQSIG_UPDATE_IMAGE_ID:-<seqsig_host ids: outbound_guest_seqsig>}" ;;
    l1sig) sed -n 's/^UPDATE_IMAGE_ID=//p' "$STATE/l1sig-ids.txt" 2>/dev/null ;;
  esac
}

# ---------------------------------------------------------------------------------- vault
vault() {
  say "vault: Ethereum ($ETH_NETWORK, route $ROUTE)"
  [ -f "$STATE/host-ids.txt" ] || "$HOST" ids > "$STATE/host-ids.txt" 2>&1
  local UPD REL; UPD=$(update_image); REL=$(sed -n 's/^RELEASE_IMAGE_ID=//p' "$STATE/host-ids.txt")
  UPD=${UPD:-<UPDATE_IMAGE_ID: outbound_host ids>}; REL=${REL:-<RELEASE_IMAGE_ID: outbound_host ids>}
  local P=${PROGRAM_ID:-<PROGRAM_ID>} C=${LEZ_CHAIN_ID:-<LEZ_CHAIN_ID>} Z=${ZONE_ID:-<ZONE_ID>} G=${G2_STATE:-<G2_STATE>}
  if [ "$ETH_NETWORK" = anvil ]; then
    recorded VAULT && { echo "  recorded: $VAULT"; return 0; }
    [ "$ROUTE" = trusted-tip ] || die "the anvil rehearsal deploys RoundTripDeploy.s.sol (trusted-tip image, MockVerifier) only"
    local K; K=$("$REPO/lez-bridge/scripts/anvil-dev-key.sh" 3) || die "anvil-dev-key"
    echo "+ (cd vault && PROGRAM_ID=$P LEZ_CHAIN_ID=$C ZONE_ID=$Z UPDATE_IMAGE_ID=$UPD RELEASE_IMAGE_ID=$REL G2_STATE=$G RELEASE_DELAY=${RELEASE_DELAY_SECONDS:-20} ADMIN_DELAY_SECONDS=${ADMIN_DELAY_SECONDS:-3600} forge script script/RoundTripDeploy.s.sol --rpc-url $ETH_RPC --private-key <anvil dev key 3> --broadcast)"
    [ "$SEND" = 1 ] || return 0
    (cd "$REPO/vault" && PROGRAM_ID=$P LEZ_CHAIN_ID=$C ZONE_ID=$Z UPDATE_IMAGE_ID=$UPD RELEASE_IMAGE_ID=$REL G2_STATE=$G \
      RELEASE_DELAY=${RELEASE_DELAY_SECONDS:-20} ADMIN_DELAY_SECONDS=${ADMIN_DELAY_SECONDS:-3600} \
      tmo "${FORGE_TIMEOUT:-900}" forge script script/RoundTripDeploy.s.sol --rpc-url "$ETH_RPC" --private-key "$K" --broadcast \
        --non-interactive --timeout 120 < /dev/null) > "$STATE/vault.txt" 2>&1 \
      || { tail -20 "$STATE/vault.txt"; die "vault deploy (a forge that ran past FORGE_TIMEOUT=${FORGE_TIMEOUT:-900}s was killed)"; }
    save VAULT "$(sed -n 's/.*VAULT=\(0x[0-9a-fA-F]*\).*/\1/p' "$STATE/vault.txt" | sed -n 1p)"
    save USDC "$(sed -n 's/.*USDC=\(0x[0-9a-fA-F]*\).*/\1/p' "$STATE/vault.txt" | sed -n 1p)"
    save CFG_ID "$(sed -n 's/.*CFG_ID=\(0x[0-9a-fA-F]*\).*/\1/p' "$STATE/vault.txt" | sed -n 1p)"
    echo "  vault $VAULT usdc $USDC cfg_id $CFG_ID"
    return 0
  fi
  # Sepolia: the owner runs it, with his deployer key in HIS shell. This script never reads the key.
  case $ROUTE in
    trusted-tip)
      cat <<EOF
  The owner runs, in his own shell (SEPOLIA_PK exported there by him; never in a file, never pasted to an agent):
    cd vault
    SUBMITTER=${SUBMITTER:-<SUBMITTER>} UPDATE_IMAGE_ID=$UPD RELEASE_IMAGE_ID=$REL PROGRAM_ID=$P LEZ_CHAIN_ID=$C ZONE_ID=$Z \\
    INITIAL_G2_STATE=$G MIN_RELEASE_DELAY_SECONDS=${MIN_RELEASE_DELAY_SECONDS:-<ASK JEF>} RELEASE_DELAY_SECONDS=${RELEASE_DELAY_SECONDS:-<ASK JEF>} \\
    ADMIN_DELAY_SECONDS=${ADMIN_DELAY_SECONDS:-<ASK JEF>} \\
    forge script script/SepoliaV4.s.sol --rpc-url $ETH_RPC --broadcast
  It prints VAULT= and USDC= (and CFG_ID=, G2_STATE=). Then the token registry, caps and relay-fee menus, same shell:
    VAULT=<VAULT> USDC=<USDC> RELEASE_DELAY_SECONDS=${RELEASE_DELAY_SECONDS:-<ASK JEF>} \
    forge script script/SepoliaV4.s.sol --sig 'configure()' --rpc-url $ETH_RPC --broadcast
  (SepoliaV4.s.sol refuses the 3.0.0 verifier, zero ids, a zero G2 state, a SUBMITTER equal to the deployer, and
   an ADMIN_DELAY_SECONDS outside 1 hour .. 30 days; it checks every constructor value after the deploy.)
EOF
      ;;
    seqsig) cat <<EOF
  The owner runs (SeqSigDeploy.s.sol; the signer keys, threshold and contest window are IMMUTABLE: RUNBOOK §4):
    cd vault
    LEZ_CHAIN_ID=$C ZONE_ID=$Z PROGRAM_ID=$P UPDATE_IMAGE_ID=<outbound_guest_seqsig> EVIDENCE_IMAGE_ID=<seqsig_evidence_guest> \\
    RELEASE_IMAGE_ID=$REL SIGNER_KEYS=<ASK JEF> THRESHOLD=<ASK JEF> CONTEST_WINDOW=<ASK JEF> G2_STATE=$G \\
    ADMIN_DELAY_SECONDS=${ADMIN_DELAY_SECONDS:-<ASK JEF>} forge script script/SeqSigDeploy.s.sol --rpc-url $ETH_RPC --broadcast
EOF
      ;;
    l1sig)
      local AUX RCL GT_ID GT_HASH
      AUX=$(sed -n 's/^AUX_IMAGE_ID=//p' "$STATE/l1sig-ids.txt" 2>/dev/null)
      RCL=$(sed -n 's/^RECLAIM_IMAGE_ID=//p' "$STATE/reclaim-ids.txt" 2>/dev/null)
      # the gate's first checkpoint tip IS the G2 genesis tip (the update guest starts every run from the
      # state's tip, and submit requires it to equal the checkpoint): read both from genesis, never typed
      read -r GT_ID GT_HASH < <(sed -n 's/^tip \([0-9]*\) \(0x[0-9a-fA-F]*\)$/\1 \2/p' "$STATE/genesis.txt" 2>/dev/null | tail -1)
      if [ -n "${CHECKPOINT_TIP_ID:-}" ] && [ -n "$GT_ID" ] && [ "$CHECKPOINT_TIP_ID" != "$GT_ID" ]; then
        die "CHECKPOINT_TIP_ID $CHECKPOINT_TIP_ID is not the G2 genesis tip $GT_ID ($STATE/genesis.txt)"
      fi
      if [ -n "${CHECKPOINT_TIP_HASH:-}" ] && [ -n "$GT_HASH" ] && [ "$(echo "$CHECKPOINT_TIP_HASH" | lower)" != "$(echo "$GT_HASH" | lower)" ]; then
        die "CHECKPOINT_TIP_HASH is not the G2 genesis tip's hash $GT_HASH ($STATE/genesis.txt)"
      fi
      # CHECKPOINT_MSG: the L1 post that carries the genesis tip, looked up read-only (l1sig-checkpoint.py) once
      # that post is final; recorded with the tip it was found for (CHECKPOINT_FOR), so a later run keeps it and a
      # new genesis in the same state never reuses it. Not looked up when the env file sets one.
      if [ -n "${CHECKPOINT_MSG:-}" ] && [ -n "${CHECKPOINT_FOR:-}" ] && [ -n "$GT_ID" ] \
        && [ "$CHECKPOINT_FOR" != "$GT_ID:$(echo "$GT_HASH" | lower)" ]; then
        die "the recorded CHECKPOINT_MSG was found for tip ${CHECKPOINT_FOR}, the G2 genesis tip is now $GT_ID $GT_HASH: remove CHECKPOINT_MSG and CHECKPOINT_FOR from $IDS and run this phase again"
      fi
      [ -n "${CHECKPOINT_MSG:-}" ] && [ -z "${CHECKPOINT_FOR:-}" ] && echo "  CHECKPOINT_MSG set in $ENV_FILE: used as given (not looked up, not checked against the genesis tip)"
      if [ -z "${CHECKPOINT_MSG:-}" ] && [ -n "$GT_ID" ] && [ -n "${L1_NODE_URL:-}" ]; then
        if [ -z "${L1SIG_ERA:-}" ] || [ -z "${LEZ_CHAIN_ID:-}" ]; then
          echo "  CHECKPOINT_MSG: run preflight first (it records the channel id and the L1 fork digest)"
        else
          local cp
          if cp=$(python3 -I "$HERE/l1sig-checkpoint.py" --node "$L1_NODE_URL" --channel "$LEZ_CHAIN_ID" --era "$L1SIG_ERA" \
                --tip-id "$GT_ID" --tip-hash "$GT_HASH" --work "$STATE/checkpoint" 2> "$STATE/checkpoint.err"); then
            save CHECKPOINT_MSG "$(sed -n 's/^CHECKPOINT_MSG=//p' <<<"$cp")"
            save CHECKPOINT_FOR "$GT_ID:$(echo "$GT_HASH" | lower)"
            echo "  CHECKPOINT_MSG $CHECKPOINT_MSG (recorded):"; sed -n '2,$p' <<<"$cp"
          else
            echo "  CHECKPOINT_MSG not found: $(tail -1 "$STATE/checkpoint.err")"
            echo "  Re-run this phase once the L1 LIB has passed the post (on the public testnet about 8 h after it; an unset G2_START starts at a final one)."
          fi
        fi
      fi
      cat <<EOF
  The owner runs, in his own shell (SEPOLIA_PK exported there by him; never in a file, never pasted to an agent).
  L1SigDeploy.s.sol: the committee, MIN_QUORUM, both windows and the four image ids are IMMUTABLE (RUNBOOK §4):
    cd vault
    COMMITTEE_JSON="\$(cat $STATE/channel.json)" CHANNEL_ID=$C ZONE_ID=$Z PROGRAM_ID=$P ERA=${L1SIG_ERA:-<ERA: preflight>} \\
    CHECKPOINT_MSG=${CHECKPOINT_MSG:-<CHECKPOINT_MSG>} CHECKPOINT_TIP_ID=${GT_ID:-<genesis tip: run genesis>} CHECKPOINT_TIP_HASH=${GT_HASH:-<genesis tip hash: run genesis>} \\
    UPDATE_IMAGE_ID=$UPD AUX_IMAGE_ID=${AUX:-<l1sig ids>} RELEASE_IMAGE_ID=$REL RECLAIM_IMAGE_ID=${RCL:-<reclaim_host ids>} INITIAL_G2_STATE=$G \\
    MIN_QUORUM=${MIN_QUORUM:-<MIN_QUORUM>} L1_FINALITY_BOUND_SECONDS=${L1_FINALITY_BOUND_SECONDS:-<L1_FINALITY_BOUND_SECONDS>} CONTEST_WINDOW_SECONDS=${CONTEST_WINDOW_SECONDS:-<CONTEST_WINDOW_SECONDS>} \\
    MIN_RELEASE_DELAY_SECONDS=${MIN_RELEASE_DELAY_SECONDS:-<ASK JEF>} RELEASE_DELAY_SECONDS=${RELEASE_DELAY_SECONDS:-<ASK JEF>} \\
    forge script script/L1SigDeploy.s.sol --rpc-url $ETH_RPC --broadcast
  It prints GATE=, VAULT=, USDC=, CFG_ID= and COMMITTEE_HASH=. Then the token registry, caps and relay-fee menus, same shell:
    VAULT=<VAULT> USDC=<USDC> RELEASE_DELAY_SECONDS=${RELEASE_DELAY_SECONDS:-<ASK JEF>} \\
    forge script script/L1SigDeploy.s.sol --sig 'configure()' --rpc-url $ETH_RPC --broadcast
  (L1SigDeploy.s.sol refuses, before deploying anything, a gate and a vault that disagree on an image id, the
   channel, zone or program; zero ids, the pre-V2 update image, a zero era or checkpoint, a committee threshold
   below MIN_QUORUM or not a majority, windows under the gate's floors. It checks every stored value after.)
EOF
      ;;
    failsafe) cat <<EOF
  Local anvil demo only (FailsafeDeploy.s.sol: the merged vault, M4 timelock + M6 wind-down, with the TEST
  MockVerifier; never broadcast it to a public network; RUNBOOK §4):
    cd vault
    UPDATE_IMAGE_ID=$UPD RELEASE_IMAGE_ID=$REL RECLAIM_IMAGE_ID=<reclaim_host ids> LEZ_CHAIN_ID=$C ZONE_ID=$Z PROGRAM_ID=$P G2_STATE=$G \\
    forge script script/FailsafeDeploy.s.sol --rpc-url $ETH_RPC --broadcast
EOF
      ;;
  esac
  echo "  then set VAULT= and USDC= in $ENV_FILE and run: deploy/deploy.sh --send init"
  if [ -n "${VAULT:-}" ]; then
    save VAULT "$VAULT"; [ -n "${USDC:-}" ] && save USDC "$USDC"
    save CFG_ID "$(cast call "$VAULT" 'cfgId()(bytes32)' --rpc-url "$ETH_RPC")"
    echo "  VAULT $VAULT (cfgId $CFG_ID)"
  fi
  return 0
}

denoms_of() { # token -> comma-separated denominations as the vault holds them
  cast call "$VAULT" "tokenConfig(address)(bool,bool,bool,uint8,uint64,uint256[],uint256[],uint256[],uint256)" "$1" --rpc-url "$ETH_RPC" \
    | sed -n 6p | python3 -I -c 'import re,sys; print(",".join(re.findall(r"\d+", re.sub(r"\s*\[[0-9.e+]+\]", "", sys.stdin.read()))))'
}

# Every read the LEZ side depends on, BEFORE anything is sent: the vault at VAULT is this bridge's
# (cfgId as the bridge will derive it, programId, lezChainId via cfgId, G2 genesis, both image ids)
# and both tokens are registered there with their denominations.
vault_checks() {
  local bad=0 got want
  [ -n "$(cast code "$VAULT" --rpc-url "$ETH_RPC" 2>/dev/null | sed 's/^0x$//')" ] || { echo "  no contract at VAULT $VAULT"; return 1; }
  want=$(cli cfg-id --vault "$VAULT" --chain-id "$EVM_CHAIN_ID" --lez-chain-id "$LEZ_CHAIN_ID" --zone-id "$ZONE_ID" --bridge "$BP" | sed -n 's/^CFG_ID=//p')
  got=$(cast call "$VAULT" 'cfgId()(bytes32)' --rpc-url "$ETH_RPC" 2>/dev/null)
  [ -n "$want" ] && [ "$(echo "$got" | lower)" = "$(echo "$want" | lower)" ] || { echo "  vault cfgId $got, this bridge would derive $want"; bad=1; }
  got=$(cast call "$VAULT" 'programId()(bytes32)' --rpc-url "$ETH_RPC" 2>/dev/null)
  [ "$(echo "$got" | lower)" = "$(echo "$PROGRAM_ID" | lower)" ] || { echo "  vault programId $got, bridge $PROGRAM_ID"; bad=1; }
  got=$(cast call "$VAULT" 'g2State()(bytes32)' --rpc-url "$ETH_RPC" 2>/dev/null)
  [ "$(echo "$got" | lower)" = "$(echo "$G2_STATE" | lower)" ] || { echo "  vault g2State $got, recorded genesis $G2_STATE"; bad=1; }
  [ -f "$STATE/host-ids.txt" ] || "$HOST" ids > "$STATE/host-ids.txt" 2>&1
  want=$(update_image); got=$(cast call "$VAULT" 'updateImageId()(bytes32)' --rpc-url "$ETH_RPC" 2>/dev/null)
  [ "$(echo "$got" | lower)" = "$(echo "$want" | lower)" ] || { echo "  vault updateImageId $got, this route's $want"; bad=1; }
  want=$(sed -n 's/^RELEASE_IMAGE_ID=//p' "$STATE/host-ids.txt"); got=$(cast call "$VAULT" 'releaseImageId()(bytes32)' --rpc-url "$ETH_RPC" 2>/dev/null)
  [ "$(echo "$got" | lower)" = "$(echo "$want" | lower)" ] || { echo "  vault releaseImageId $got, this build's $want"; bad=1; }
  for t in "$USDC" "$ETH0"; do
    [ -n "$(denoms_of "$t")" ] || { echo "  token $t has no denominations on the vault (run its configure step first)"; bad=1; }
  done
  if [ "$ROUTE" = l1sig ]; then l1sig_vault_checks || bad=1; fi
  [ "$bad" = 0 ] && { echo "  vault $VAULT matches: cfgId, programId, g2State, both image ids, both tokens registered"; save CFG_ID "$(cast call "$VAULT" 'cfgId()(bytes32)' --rpc-url "$ETH_RPC")"; }
  return "$bad"
}

# ROUTE=l1sig: the vault's verifier is an L1SigGate bound to it that asks for the same image ids, with this
# build's aux and reclaim ids, the node's fork digest and the committee the node answered in preflight.
l1sig_vault_checks() {
  local bad=0 gate got want pair
  c1() { cast call "$1" "$2" --rpc-url "$ETH_RPC" 2>/dev/null | lower; }
  gate=$(c1 "$VAULT" 'verifier()(address)')
  [ "$(c1 "$gate" 'VAULT()(address)')" = "$(echo "$VAULT" | lower)" ] || { echo "  the vault's verifier ${gate:-?} is not an L1SigGate bound to it"; return 1; }
  for pair in UPDATE_IMAGE_ID:updateImageId RELEASE_IMAGE_ID:releaseImageId RECLAIM_IMAGE_ID:reclaimImageId; do
    got=$(c1 "$gate" "${pair%%:*}()(bytes32)"); want=$(c1 "$VAULT" "${pair#*:}()(bytes32)")
    [ -n "$got" ] && [ "$got" = "$want" ] || { echo "  gate ${pair%%:*} $got, vault ${pair#*:} $want"; bad=1; }
  done
  want=$(sed -n 's/^AUX_IMAGE_ID=//p' "$STATE/l1sig-ids.txt" | lower); got=$(c1 "$gate" 'AUX_IMAGE_ID()(bytes32)')
  [ -n "$want" ] && [ "$got" = "$want" ] || { echo "  gate AUX_IMAGE_ID $got, this build's $want"; bad=1; }
  want=$(sed -n 's/^RECLAIM_IMAGE_ID=//p' "$STATE/reclaim-ids.txt" | lower); got=$(c1 "$VAULT" 'reclaimImageId()(bytes32)')
  [ -n "$want" ] && [ "$got" = "$want" ] || { echo "  vault reclaimImageId $got, this build's $want"; bad=1; }
  got=$(c1 "$gate" 'era()(bytes32)')
  [ "$got" = "$(echo "${L1SIG_ERA:-}" | lower)" ] || { echo "  gate era $got, the node's fork digest ${L1SIG_ERA:-?}"; bad=1; }
  got=$(c1 "$gate" 'committeeKeys()(bytes32[])')
  python3 -I - "$STATE/channel.json" "$got" "$(c1 "$gate" 'committeeThreshold()(uint16)')" <<'PY' || bad=1
import json, sys
ch = json.load(open(sys.argv[1]))
want = [k.lower()[2:] if k.lower().startswith("0x") else k.lower() for k in ch["accredited_keys"]]
got = [k.strip()[2:] for k in sys.argv[2].strip().strip("[]").split(",") if k.strip()]
if got != want or sys.argv[3] != str(ch["configuration_threshold"]):
    print(f"  gate committee {len(got)} keys threshold {sys.argv[3]}, the node's {len(want)} keys threshold {ch['configuration_threshold']} (rotated since preflight?)")
    sys.exit(1)
PY
  [ "$bad" = 0 ] && echo "  gate $gate: bound to the vault, same image ids, aux/reclaim this build's, era and committee the node's"
  return "$bad"
}

# ---------------------------------------------------------------------------------- init
init() {
  say "init: wrapped tokens, Initialize, register (LEZ)"
  if [ "$SEND" = 1 ]; then need_var VAULT USDC; recorded BP && recorded TP && recorded G2_STATE || die "run the programs and genesis phases first"; fi
  local B=${BP:-<BP>} T=${TP:-<TP>} V=${VAULT:-<VAULT>} U=${USDC:-<USDC>}
  if [ -n "${VAULT:-}" ] && ! recorded INITIALIZED; then vault_checks || die "the vault does not match this bridge: nothing sent"; fi
  if ! recorded DEF_USDC; then
    send "$STATE/wrapped-usdc.txt" cli create-wrapped --token-program "$T" --bridge "$B" --name "${WRAPPED_USDC_NAME:-Wrapped USDC}" --payer "$OP"
    [ "$SEND" = 1 ] && save DEF_USDC "$(sed -n 's/^token //p' "$STATE/wrapped-usdc.txt")"
  fi
  if ! recorded DEF_ETH; then
    send "$STATE/wrapped-eth.txt" cli create-wrapped --token-program "$T" --bridge "$B" --name "${WRAPPED_ETH_NAME:-Wrapped ETH}" --payer "$OP"
    [ "$SEND" = 1 ] && save DEF_ETH "$(sed -n 's/^token //p' "$STATE/wrapped-eth.txt")"
  fi
  if ! recorded INITIALIZED; then
    if [ "$ROOT_SOURCE" = attest ]; then
      send "$STATE/init.txt" cli init-attested --bridge "$B" --token-program "$T" --admin "$LEZ_ADMIN" --vault "$V" --chain-id "${EVM_CHAIN_ID:-11155111}" \
        --lez-chain-id "${LEZ_CHAIN_ID:-<LEZ_CHAIN_ID>}" --freezer "$LEZ_FREEZER" --payer "$OP" --attest-program "${ATTEST_PROGRAM:-<AP>}" --instance "${ATTEST_INSTANCE:-<INSTANCE>}"
    else
      send "$STATE/init.txt" cli init --bridge "$B" --token-program "$T" --admin "$LEZ_ADMIN" --vault "$V" --chain-id "${EVM_CHAIN_ID:-11155111}" \
        --lez-chain-id "${LEZ_CHAIN_ID:-<LEZ_CHAIN_ID>}" --freezer "$LEZ_FREEZER" --attestor "$LEZ_ATTESTOR" --payer "$OP"
    fi
    [ "$SEND" = 1 ] && save INITIALIZED 1
  fi
  local ud ed
  if [ "$SEND" = 1 ]; then
    ud=$(denoms_of "$USDC"); ed=$(denoms_of "$ETH0")
    [ -n "$ud" ] && [ -n "$ed" ] || die "could not read the vault's denominations"
  else ud="<the vault's USDC denominations>"; ed="<the vault's ETH denominations>"; fi
  if ! recorded REG_USDC; then
    send "$STATE/register-usdc.txt" cli register --bridge "$B" --admin "$LEZ_ADMIN" --eth-token "$U" --definition "${DEF_USDC:-<DEF_USDC>}" --decimals 6 --denoms "$ud"
    [ "$SEND" = 1 ] && save REG_USDC "$ud"
  fi
  if ! recorded REG_ETH; then
    send "$STATE/register-eth.txt" cli register --bridge "$B" --admin "$LEZ_ADMIN" --eth-token "$ETH0" --definition "${DEF_ETH:-<DEF_ETH>}" --decimals 18 --denoms "$ed"
    [ "$SEND" = 1 ] && save REG_ETH "$ed"
  fi
  [ "$SEND" = 1 ] || return 0
  local onchain; onchain=$(cli show --bridge "$BP" | sed -n 's/^cfg_id //p')
  [ "$(echo "$onchain" | lower)" = "$(echo "$CFG_ID" | lower)" ] || die "bridge cfg_id $onchain != vault cfgId $CFG_ID"
  echo "  bridge cfg_id = vault cfgId = $CFG_ID"
}

# ---------------------------------------------------------------------------------- check
check() {
  say "check (read-only)"
  recorded BP && cli show --bridge "$BP" 2>&1 | grep -v '^Transaction data' | sed 's/^/  /'
  if recorded VAULT; then
    for f in 'cfgId()(bytes32)' 'g2State()(bytes32)' 'updateImageId()(bytes32)' 'releaseImageId()(bytes32)' 'minReleaseDelay()(uint64)' 'adminDelay()(uint64)' 'verifier()(address)'; do
      echo "  vault ${f%%(*}: $(cast call "$VAULT" "$f" --rpc-url "$ETH_RPC" 2>&1)"
    done
  fi
  echo "  records ($IDS):"; sed 's/^/    /' "$IDS"
  [ -z "${NETWORK:-}" ] || echo "  the network profile's programs: {\"bridge\": \"${BP:-}\", \"token\": \"${TP:-}\", \"attest\": \"${ATTEST_PROGRAM:-}\", \"attest_probe\": \"${ATTEST_PROBE:-}\"} (put them in $NETWORK)"
}

case $PHASE in
  all) preflight && attest \
      && { [ "$SEND" = 0 ] || [ "$ROOT_SOURCE" != attest ] || [ -n "${ATTEST_INSTANCE:-}" ] \
           || { say "stopped: no ATTEST_INSTANCE yet: run attest init (above, RUNBOOK §6.2), set it, run again"; exit 0; }; } \
      && programs && genesis && vault && { [ "$SEND" = 0 ] || [ -n "${VAULT:-}" ] || { say "stopped: Sepolia vault not deployed yet (see above)"; exit 0; }; } && init && check ;;
  *) "$PHASE" ;;
esac
