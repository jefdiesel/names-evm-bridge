#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# e2e-ci.sh: end-to-end integration test driver for CI (.github/workflows/e2e.yml, RFP-021 Sup2).
#
#   bash scripts/e2e-ci.sh [--keep] [--purge] [--work DIR] [--build-only kit|bridge|outbound] [--help]
#
# What it runs, with no secrets and no network beyond GitHub/crates/apt (for initial builds):
#   1. Local LEZ standalone sequencer (stock LEZ of the tree's release, at the commit pinned in VERSIONS.toml
#      [judge_demo], built with --features standalone,prove, running with RISC0_DEV_MODE=1 so no real zkVM proving happens) + local Ethereum (anvil).
#   2. Deploy the RFP-021 attestation program (eth_attest) and its reference consumer
#      (eth_attest_probe), immutable, then exercise the light-client path from recorded Sepolia
#      fixtures (lez-bridge/attest/fixtures/sepolia/, served over a local loopback HTTP mock beacon):
#        - same-period finality update (period 1411 -> slot 11563424);
#        - committee handoff across period 1410 -> 1411 (period update + rotating finality update);
#        - storage-slot statement verified on chain through eth_attest_probe (public tx);
#        - wrong-chain update refused + stale weak-subjectivity checkpoint refused (B1.3).
#      Note: on main, eth_attest uses unmodified Helios (37-46M cycles, over LEZ's 10M public cap),
#      so `attest init` and `attest prove-slot` run as ordinary public transactions while `attest
#      update` runs from a private account under RISC0_DEV_MODE=1 (dev receipts, real execution).
#   2b. Deploy `attest_guest_public` (blst + key witnesses) as a second immutable attestation program
#      and exercise the public update path end to end on the same recorded Sepolia fixtures:
#        - public `attest init`, public `attest update-public` (same-period finality, 1 tx),
#          period-1410 -> 1411 handoff via `PeriodBegin` / `PeriodFinish`, rotating finality update,
#          asserting store advancement and metered execution gas < 10,000,000 on every public tx;
#        - private `attest update --fee-payer <public>` on the main attestation program, asserting
#          the public payer's balance drops while the private account's balance is unchanged;
#        - refusal of a stale (past weak-subjectivity) update on `update-public` with RFP021-E04.
#   3. Deploy the wrapped-token and bridge programs on LEZ and the BridgeVault (RoundTripDeploy.s.sol)
#      + DepositDesk (DepositDesk.sol) on anvil.
#   4. Complete round trip reusing lez-bridge/scripts/e2e-roundtrip.sh and
#      public-demo/relayer/relayer.py: deposits on anvil (direct + through DepositDesk) -> claims
#      on LEZ (direct + relayed into a never-used zero-LEZ account) -> burns on LEZ -> G2-lite
#      outbound updates -> G3 releases on anvil, asserting balances at every step and reconciling
#      solvency and privacy checks at the end.
#   5. Local security e2e cases reusing lez-bridge/scripts/e2e-security-enc.py:
#        - double-claim refused (CLI pre-check + on-chain revert, supply unchanged);
#        - wrong-chain refused (wrong LEZ channel id on init + wrong EVM chain id / cfg_id on claim,
#          CLI pre-check and on-chain revert);
#        - frozen token refused (LEZ per-token mint freeze, unfreeze + recovery proving nullifier
#          not spent, LEZ per-token burn freeze, Ethereum vault deposit freeze);
#        - fixed security regressions from e2e-security.sh (C1 header-key mint, H1 re-init, M2
#          sponsor cap).
#   6. A private burn (LEZ privacy-preserving transactions, dev receipts): a private claim into a
#      new private account V (fees from `shield`; leaves rebuilt by the CLI from the vault's logs up
#      to anvil's finalized block), then a private BurnWithNotice from V; the raw getBlockRange
#      bytes of the blocks it landed in must carry the config account and E (what the Bridge
#      app's exit scan searches for) and must never carry V's account id.
#
# Options:
#   --keep      leave anvil, the LEZ chain, the relay and the run directory after finishing
#   --purge     delete the build cache directory (WORK/build) at the end
#   --work DIR  where builds and run state go (default: run/e2e-ci in this checkout)
#   --build-only kit|bridge|outbound
#               only build that part (LEZ's sequencer and wallet, the bridge CLI, or the
#               outbound host) and stop: e2e.yml builds the three in parallel jobs, then runs the
#               test with the binaries given as SEQ_BIN/WALLET_BIN/LEZ_BRIDGE_BIN/OUTBOUND_HOST_BIN
#
# Environment (all optional):
#   LEZ_PORT (6460; metrics on +1), ANVIL_PORT (6470), RELAY_PORT (6472),
#   BEACON_PORT (6474), BLOCK_TIME (5 s), RELEASE_DELAY (20 s), CARGO_BUILD_JOBS (4),
#   BUILD_WRAP (default "nice -n 10"), RUN_WRAP (default "env"),
#   KIT_URL, KIT_COMMIT (pinned to match VERSIONS.toml [judge_demo]),
#   SEQ_BIN, WALLET_BIN, LEZ_BRIDGE_BIN, ATTEST_PUBLIC_ELF, OUTBOUND_HOST_BIN (prebuilt overrides).
set -uo pipefail
export LC_ALL=C

REPO=$(cd "$(dirname "$0")/.." && pwd)
KEEP=0; PURGE=0; WORK=${WORK:-}; BUILD_ONLY=""
usage() { sed -n '3,64p' "$0" | sed 's/^# \{0,1\}//'; }
while [ $# -gt 0 ]; do
  case $1 in
    --keep) KEEP=1; shift ;;
    --purge) PURGE=1; shift ;;
    --work) WORK=${2:?--work needs a directory}; shift 2 ;;
    --build-only) BUILD_ONLY=${2:?--build-only needs kit, bridge or outbound}; shift 2
      case $BUILD_ONLY in kit|bridge|outbound) ;; *) echo "--build-only: kit, bridge or outbound" >&2; exit 2 ;; esac ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
  esac
done
WORK=${WORK:-$REPO/run/e2e-ci}
mkdir -p "$WORK"; WORK=$(cd "$WORK" && pwd)

# The LEZ release the tree builds (the tag of its LEZ dependencies; scripts/set-lez-version.sh moves it and
# the KIT_COMMIT default below together, VERSIONS.toml [judge_demo]); "kit" names the LEZ checkout. The local
# chain is that same release: a client and a sequencer of different LEZ releases do not interoperate.
LEZ_TAG=$(sed -n 's/^lee = .*logos-execution-zone.git", tag = "\([^"]*\)".*/\1/p' "$REPO/lez-bridge/cli/Cargo.toml")
KIT_URL=${KIT_URL:-https://github.com/logos-blockchain/logos-execution-zone.git}
KIT_COMMIT=${KIT_COMMIT:-347821138182b9daf09b5a8472ef003d959f51b2}
LEZ_PORT=${LEZ_PORT:-6460}; ANVIL_PORT=${ANVIL_PORT:-6470}
RELAY_PORT=${RELAY_PORT:-6472}; BEACON_PORT=${BEACON_PORT:-6474}
BLOCK_TIME=${BLOCK_TIME:-5}
RELEASE_DELAY=${RELEASE_DELAY:-20}
JOBS=${CARGO_BUILD_JOBS:-4}
BUILD_WRAP=${BUILD_WRAP:-nice -n 10}
RUN_WRAP=${RUN_WRAP:-env}
STAMP=$(date +%Y%m%d-%H%M%S)
B=$WORK/build
RUN=$WORK/run-$STAMP
R=$RUN/roundtrip
TRANSCRIPT=$WORK/e2e-ci-$STAMP.log

export PATH="$HOME/.foundry/bin:$HOME/.risc0/bin:$HOME/.cargo/bin:$PATH"
export LEE_WALLET_PASSWORD=
# Dev mode for private LEZ transactions: never allow RISC0_PROVER=local to override it here.
unset RISC0_PROVER RISC0_SERVER_PATH BONSAI_API_URL BONSAI_API_KEY
export RISC0_DEV_MODE=1

SEQ_URL=http://127.0.0.1:$LEZ_PORT
ETH_RPC=http://127.0.0.1:$ANVIL_PORT
BEACON_URL=http://127.0.0.1:$BEACON_PORT
ETH=0x0000000000000000000000000000000000000000
D_ETH=10000000000000000         # 0.01 ETH (RoundTripDeploy.s.sol denom 0)
DF_ETH=100000000000000          # 1% vault deposit fee
WF_ETH=50000000000000           # 0.5% vault withdraw fee
XMAX_ETH=100000000000000        # max relay fee in X's exit commitment
D_USDC=100000000                # 100 USDC (RoundTripDeploy.s.sol denom 0)
DESK_FEE_BPS=30                 # 0.3% demo desk fee
FX=$REPO/lez-bridge/attest/fixtures/sepolia
FX_MAIN=$REPO/lez-bridge/attest/fixtures/mainnet
T_START=$(date +%s)

mkdir -p "$RUN" "$B"
chmod 700 "$RUN"

# Mirror output to the full transcript and truncate overlong lines on stdout (CI log limit).
exec > >(python3 -I -c '
import os, signal, sys
for s in (signal.SIGINT, signal.SIGTERM):
    signal.signal(s, signal.SIG_IGN)
log, out, lim = open(sys.argv[1], "ab", buffering=0), sys.stdout.buffer, 2000
for line in iter(sys.stdin.buffer.readline, b""):
    log.write(line)
    if out is None:
        continue
    if len(line) > lim:
        line = line[:lim] + b" ... (%d more characters in the transcript)\n" % (len(line) - lim)
    try:
        out.write(line); out.flush()
    except OSError:
        out = None
        os.dup2(os.open(os.devnull, os.O_WRONLY), 1)
' "$TRANSCRIPT") 2>&1

# ------------------------------------------------------------------------------------- labels
L_CHAIN="local LEZ $LEZ_TAG standalone sequencer (RISC0_DEV_MODE=1: dev receipts, no real proving)"
L_ETH="local Ethereum node (anvil) with BridgeVault (MockVerifier) + DepositDesk"
L_LC="recorded Sepolia fixtures via local loopback mock beacon; Init & prove-slot are public txs, Update runs via private account under RISC0_DEV_MODE=1 (main eth_attest is 37-46M cycles)"
L_LC_PUB="recorded Sepolia fixtures via local loopback mock beacon; attest_guest_public deployed immutable; Init, UpdatePublic, PeriodBegin/PeriodFinish and rotation all run as public txs (< 10M gas), plus private Update with public --fee-payer and E04 refusal"
L_RT="e2e-roundtrip.sh + DepositDesk + relayer.py: proofs executed, not proved; LEZ finality trusted; MockVerifier"
L_SEC="local security checks: double-claim, wrong-chain, frozen token (LEZ + vault), C1/H1/M2 regressions"
L_PRIV="a private claim and burn under RISC0_DEV_MODE=1 (dev receipts, real execution); the raw block bytes searched as the Bridge app does"

# ------------------------------------------------------------------------------------- steps
N=0; CUR=""; CURLABEL=""; T0=0; FAILED=0; LAST_OUT=""
S_NAME=(); S_RES=(); S_LABEL=(); S_SECS=()
hr() { echo "------------------------------------------------------------------------------------------"; }
step() { N=$((N + 1)); CUR=$1; CURLABEL=${2:-}; T0=$(date +%s); LAST_OUT=""; echo; hr; echo "STEP $N. $CUR"; [ -z "$CURLABEL" ] || echo "  label: $CURLABEL"; hr; }
record() { S_NAME+=("$N. $CUR"); S_RES+=("$1"); S_LABEL+=("${CURLABEL:--}"); S_SECS+=("$(( $(date +%s) - T0 ))"); }
pass() { echo "PASS: step $N. $CUR ($(( $(date +%s) - T0 ))s)"; record PASS; }
fail() {
  echo "FAIL: step $N. $CUR: $*"
  if [ -n "$LAST_OUT" ] && [ -s "$LAST_OUT" ]; then
    echo "  last lines of $LAST_OUT:"; tail -n 25 "$LAST_OUT" | cut -c1-300 | sed 's/^/    /'
  fi
  record FAIL; FAILED=1; finish
}
show() { echo "\$ $*"; }
run() { show "$@"; "$@"; }
note() { echo "  $*"; }

summary() {
  echo; hr; echo "SUMMARY ($(date '+%F %T'), wall clock $(( ($(date +%s) - T_START) / 60 )) min $(( ($(date +%s) - T_START) % 60 )) s)"; hr
  local i
  for i in "${!S_NAME[@]}"; do
    printf '%-4s  %5ss  %s\n' "${S_RES[$i]}" "${S_SECS[$i]}" "${S_NAME[$i]}"
    printf '               label: %s\n' "${S_LABEL[$i]}"
  done
  [ "$FAILED" = 0 ] && echo "ALL STEPS PASSED" || echo "A STEP FAILED (see FAIL above); later steps did not run"
  echo "Transcript: $TRANSCRIPT"
}

SEQ_PID=""; ANVIL_PID=""; RELAY_PID=""; BEACON_PID=""
cleanup() {
  if [ "$KEEP" = 1 ]; then
    echo; echo "--keep: still running: sequencer ${SEQ_PID:+pid $SEQ_PID }(home $RUN/lez-home), anvil ${ANVIL_PID:+pid $ANVIL_PID}, relay ${RELAY_PID:+pid $RELAY_PID}, mock beacon ${BEACON_PID:+pid $BEACON_PID}"
    return
  fi
  echo; echo "cleanup: stopping mock beacon, relay, anvil and the chain, deleting $RUN"
  [ -n "$BEACON_PID" ] && kill "$BEACON_PID" 2>/dev/null || true
  [ -n "$RELAY_PID" ] && kill "$RELAY_PID" 2>/dev/null || true
  [ -n "$ANVIL_PID" ] && kill "$ANVIL_PID" 2>/dev/null || true
  if [ -n "${SEQ_PID:-}" ]; then
    kill -INT "$SEQ_PID" 2>/dev/null
    for _ in $(seq 1 30); do kill -0 "$SEQ_PID" 2>/dev/null || break; sleep 1; done
    kill "$SEQ_PID" 2>/dev/null || true
  fi
  sleep 1
  rm -rf "$RUN"
  [ "$PURGE" = 1 ] && { echo "cleanup: --purge, deleting $B"; rm -rf "$B"; }
}
DONE_FINISH=0
finish() {
  [ "$DONE_FINISH" = 1 ] && return; DONE_FINISH=1
  summary; cleanup; scrub_transcript
  exit "$FAILED"
}
on_signal() {
  echo "interrupted"
  if [ "$N" -gt "${#S_NAME[@]}" ]; then fail "interrupted (INT or TERM)"; else FAILED=1; finish; fi
}
trap on_signal INT TERM
on_exit() {
  local rc=$?
  [ "$DONE_FINISH" = 1 ] && return
  [ "$N" -gt "${#S_NAME[@]}" ] || { N=$((N + 1)); CUR="(after the last step)"; }
  fail "the script stopped unexpectedly (exit status $rc)"
}
trap on_exit EXIT

scrub_transcript() {
  sleep 1
  JD_BUILD_WRAP=$BUILD_WRAP JD_RUN_WRAP=$RUN_WRAP python3 -I - "$TRANSCRIPT" "${TRANSCRIPT%.log}.public.log" "$REPO" "$WORK" "$HOME" "$(id -un)" "$(hostname -s 2>/dev/null || hostname)" <<'PY'
import os, re, sys
src, dst, repo, work, home, user, host = sys.argv[1:]
t = open(src, errors="replace").read()
for w in (os.environ.get("JD_BUILD_WRAP", ""), os.environ.get("JD_RUN_WRAP", "")):
    if "/" in w:
        t = t.replace(w, "<build wrapper>")
for a, b in ((work, "<work>"), (repo, "<repo>"), (home, "~")):
    if a and len(a) > 1:
        t = t.replace(a, b)
for w, b in ((host, "<host>"), (user, "<user>")):
    if w and len(w) > 2:
        t = re.sub(r"\b%s\b" % re.escape(w), b, t)
t = re.sub(r"\b(initial key|With initial key) [0-9a-fA-F]{66}\b", r"\1 <initial key>", t)
t = re.sub(r"\b(pk|With pk) [0-9a-fA-F]{64}\b", r"\1 <public key>", t)
keyword = re.compile(r"priv(?:ate)?.?key|secret|seed|mnemonic|signing.?key|\bsk\b|\bpk\b", re.I)
t = "\n".join(re.sub(r"(?:0x)?[0-9a-fA-F]{64}(?![0-9a-fA-F])", "<hex>", l) if keyword.search(l) else l for l in t.split("\n"))
t = re.sub(r"\x1b\[[0-9;]*m", "", t)
t = re.sub(r"(?m)^(Transaction data is .{0,160}).*$", r"\1 ...", t)
open(dst, "w").write(t)
PY
  echo "public copy of the transcript: ${TRANSCRIPT%.log}.public.log"
}

port_free() { python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(0.5); sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) else 1)' "$1"; }
idof() { grep -oE "$1/[1-9A-HJ-NP-Za-km-z]{32,44}" | sed -n 1p | cut -d/ -f2; }
pkof() { sed -n -e 's/^With initial key \([0-9a-fA-F]\{66\}\).*/\1/p' -e 's/^With pk \([0-9a-fA-F]\{64\}\).*/\1/p' | sed -n 1p; }
lower() { tr 'A-F' 'a-f'; }
# `timeout` (GNU coreutils) where present (CI's Linux), else gtimeout, else a Perl fallback (macOS has
# neither by default): same contract, exit 124 when the limit hits.
tmo() {
  if command -v timeout >/dev/null 2>&1; then timeout "$@"
  elif command -v gtimeout >/dev/null 2>&1; then gtimeout "$@"
  else perl -e '$t = shift; $p = fork; die "fork: $!" unless defined $p; if (!$p) { exec @ARGV or exit 127 }
    $SIG{ALRM} = sub { kill "TERM", $p; sleep 2; kill "KILL", $p; exit 124 }; alarm $t; waitpid($p, 0);
    exit($? & 127 ? 128 + ($? & 127) : $? >> 8)' "$@"
  fi
}
rpc() { curl -s -m 10 -X POST "$SEQ_URL/" -H 'Content-Type: application/json' -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":$2}"; }
acct() { rpc getAccount "[\"$1\"]" | python3 -I -c '
import json,sys
r=json.load(sys.stdin).get("result")
if r is None: print("ABSENT (never used)")
else:
    raw=((r.get("data") or {}).get("actor_states") or {}).get("11111111111111111111111111111111") or []
    print("PRESENT nonce=%s native=%d" % (r.get("nonce"), int.from_bytes(bytes(raw),"little")))'; }
native() { acct "$1" | sed -n 's/.*native=\([0-9]*\).*/\1/p'; }
newsecret() { ( umask 077; python3 -I -c 'import secrets; print(secrets.token_hex(32))' > "$1" ); }
ebal() { cast balance "$1" --rpc-url "$ETH_RPC"; }
tbal() { cast call "$1" "balanceOf(address)(uint256)" "$2" --rpc-url "$ETH_RPC" | cut -d' ' -f1; }
supply_of() { "$@" 2>&1 | sed -n 's/^supply //p' | sed -n 1p; }
enc() { python3 -I "$REPO/lez-bridge/scripts/e2e-security-enc.py" "$@"; }

# Assert a public attest tx log reported metered execution gas in (0, 10_000_000) via FeeProbe, and print it.
assert_pub_gas() {
  local label=$1 logf=$2
  python3 -I - "$label" "$logf" <<'PY' || fail "$label: metered gas assertion failed"
import re, sys
label, path = sys.argv[1], sys.argv[2]
text = open(path).read()
# Two forms (lez-bridge/cli/src/attest.rs FeeProbe): the receipt's gas_exec ("... so execution gas = the
# receipt's gas_exec = <n> in block <b> (...)"), or without a receipt an estimate from the base fees
# ("... base fees exec E / stor S at height H (after: ...); so execution gas = (...) (estimated) = <n> in block <b>").
m = re.search(
    r"charged: fee (\d+) \(payer balance \d+ -> \d+\); wire bytes (\d+); (.*?)so execution gas = (.*?) = (\d+) in block (\d+)",
    text,
)
assert m, f"no FeeProbe 'charged:' line found in {path}"
fee, wire, gas, blk = int(m.group(1)), int(m.group(2)), int(m.group(5)), int(m.group(6))
src = "receipt" if "receipt" in m.group(4) else "estimated, " + m.group(3).strip().rstrip(";")
assert 0 < gas < 10_000_000, f"{label}: metered gas {gas} is not strictly under 10,000,000"
print(f"  metered gas ({label}): {gas:,} ({gas / 10_000_000 * 100:.2f}% of 10M cap; margin {10_000_000 - gas:,}; fee {fee:,}, wire {wire} B, {src}, block {blk})")
PY
}

# Assert a CLI call fails with expected substring $2 (output written to $1).
assert_cli_refuses() {
  local outf=$1 want=$2; shift 2
  LAST_OUT=$outf
  if "$@" > "$outf" 2>&1; then
    fail "expected refusal ($want), but command succeeded"
  fi
  grep -qiF "$want" "$outf" || fail "refused, but expected text '$want' not found"
  note "refused as expected ($want): $(tail -n 1 "$outf" | cut -c1-160)"
}

# Assert a CLI call sent with --allow-revert is included and reverted ON CHAIN.
assert_reverts_onchain() {
  local outf=$1; shift
  LAST_OUT=$outf
  if "$@" > "$outf" 2>&1; then
    fail "expected on-chain revert, but transaction applied"
  fi
  grep -q "but reverted" "$outf" || fail "failed before inclusion instead of reverting on chain"
  note "reverted on chain: $(grep -oE '[0-9a-f]{64} was included in block [0-9]+ but reverted' "$outf" | sed -n 1p)"
}

# Assert an Ethereum cast send reverts with Solidity custom error $1 (e.g. IsFrozen).
assert_eth_reverts() {
  local want=$1 key=$2; shift 2
  local outf=$RUN/sec/eth-revert-$want.out
  LAST_OUT=$outf
  if cast send "$@" --private-key "$key" --rpc-url "$ETH_RPC" > "$outf" 2>&1; then
    fail "expected Ethereum revert $want, but transaction succeeded"
  fi
  local sel; sel=$(cast sig "$want()")
  grep -qiE "${sel#0x}|$want" "$outf" || fail "expected Ethereum revert $want ($sel)"
  note "Ethereum reverted as expected: $want"
}

echo "e2e-ci $(date '+%F %T')  repo $(git -C "$REPO" rev-parse --short HEAD 2>/dev/null || echo '?')  $(uname -sm)"
echo "work $WORK  run $RUN"

# ===================================================================================== 1
# want PART: true when this run builds or uses PART (all of them, or only --build-only's).
want() { [ -z "$BUILD_ONLY" ] || [ "$BUILD_ONLY" = "$1" ]; }
step "Prerequisites${BUILD_ONLY:+ (build only: $BUILD_ONLY)}"
missing=0
need() { command -v "$1" >/dev/null 2>&1 || { echo "  missing: $1"; missing=1; }; }
OS=$(uname -s); ARCH=$(uname -m)
case "$OS/$ARCH" in Linux/x86_64|Linux/aarch64|Darwin/arm64) note "platform $OS/$ARCH" ;; *) echo "  unsupported platform $OS/$ARCH"; missing=1 ;; esac
if [ "$OS/$ARCH" = Linux/x86_64 ]; then
  for f in adx bmi2; do
    grep -qw "$f" /proc/cpuinfo 2>/dev/null || { echo "  CPU lacks $f (required by LEZ prebuilt rapidsnark)"; missing=1; }
  done
fi
for t in git curl python3 shasum; do need "$t"; done
[ -n "$BUILD_ONLY" ] || for t in forge cast anvil; do need "$t"; done
BUILDING=0
if [ -n "$BUILD_ONLY" ]; then BUILDING=1
else
  [ -n "${SEQ_BIN:-}" ] && [ -n "${WALLET_BIN:-}" ] && [ -n "${LEZ_BRIDGE_BIN:-}" ] && [ -n "${ATTEST_PUBLIC_ELF:-}" ] && [ -n "${OUTBOUND_HOST_BIN:-}" ] || BUILDING=1
fi
if [ "$BUILDING" = 1 ]; then
  for t in cargo rustup clang pkg-config rzup; do need "$t"; done
  if [ "$OS" = Linux ]; then
    pkg-config --exists libpcsclite 2>/dev/null || { echo "  missing libpcsclite-dev"; missing=1; }
    pkg-config --exists openssl 2>/dev/null || { echo "  missing libssl-dev"; missing=1; }
  fi
  ls -d "$HOME"/.risc0/toolchains/*rust* >/dev/null 2>&1 || { echo "  missing RISC Zero Rust toolchain"; missing=1; }
  ls -d "$HOME"/.risc0/extensions/v3.1.0-cargo-risczero* >/dev/null 2>&1 || { echo "  missing cargo-risczero 3.1.0"; missing=1; }
fi
if [ -z "$BUILD_ONLY" ]; then
  for p in $LEZ_PORT $((LEZ_PORT + 1)) $ANVIL_PORT $RELAY_PORT $BEACON_PORT; do
    port_free "$p" || { echo "  port $p is in use"; missing=1; }
  done
fi
for t in git cargo forge anvil python3 rzup; do command -v "$t" >/dev/null 2>&1 && note "$t: $($t --version 2>&1 | sed -n 1p)"; done
[ "$missing" = 0 ] || fail "missing prerequisites above"
# One LEZ release throughout: every LEZ tag and lock of the tree, the kit commit default (a half-switched tree
# built a v0.4.0 chain under a v0.4.1 label and failed --locked builds, 2026-11-30), and KIT_COMMIT = the
# table's commit for that tag (an override for another commit needs KIT_COMMIT_ANY=1).
LAST_OUT=$WORK/lez-version-check.txt
bash "$REPO/scripts/set-lez-version.sh" --verify > "$LAST_OUT" 2>&1 || fail "the tree is not on one LEZ release (scripts/set-lez-version.sh --verify)"
note "$(cat "$LAST_OUT")"
TABLE_COMMIT=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["protocols"][sys.argv[2]]["commit"])' "$REPO/networks/lez-protocols.json" "$LEZ_TAG") \
  || fail "LEZ $LEZ_TAG is not in networks/lez-protocols.json"
[ "$KIT_COMMIT" = "$TABLE_COMMIT" ] || [ "${KIT_COMMIT_ANY:-}" = 1 ] \
  || fail "KIT_COMMIT $KIT_COMMIT is not LEZ $LEZ_TAG's commit $TABLE_COMMIT (networks/lez-protocols.json)"
pass

# ===================================================================================== 2
if want kit || [ -z "$BUILD_ONLY" ]; then
step "Fetch the pinned LEZ $LEZ_TAG source (${KIT_COMMIT:0:8})"
mkdir -p "$B"
if [ ! -d "$B/kit/.git" ]; then
  run git init -q "$B/kit" && run git -C "$B/kit" remote add origin "$KIT_URL" || fail "git init"
fi
if [ "$(git -C "$B/kit" rev-parse HEAD 2>/dev/null)" != "$KIT_COMMIT" ]; then
  run git -C "$B/kit" fetch -q --depth 1 origin "$KIT_COMMIT" || fail "fetch $KIT_URL $KIT_COMMIT"
  run git -C "$B/kit" -c advice.detachedHead=false checkout -q FETCH_HEAD || fail "checkout"
fi
got=$(git -C "$B/kit" rev-parse HEAD)
[ "$got" = "$KIT_COMMIT" ] || fail "the LEZ checkout is at $got, want $KIT_COMMIT"
if [ -f "$B/kit/lez/testnet_initial_state/src/lib.rs" ]; then
  export LEZ_INITIAL_STATE_RS="$B/kit/lez/testnet_initial_state/src/lib.rs"
  note "LEZ_INITIAL_STATE_RS=$LEZ_INITIAL_STATE_RS (offline genesis test key read)"
fi
pass
fi

# On rc3, risc0-circuit-recursion 4.0.4 downloaded recursion_zkr.zip at build time from an S3 bucket that
# answers 403 since 2026-11, and this script fetched it from RISC Zero's repository instead. LEZ v0.4.0 and
# the bridge resolve 4.1.0, which has no build script (the file ships in the crate): nothing to fetch.
fetch_zkr() { :; }

# ===================================================================================== 3
if want kit; then
step "Build (or reuse cached) LEZ $LEZ_TAG sequencer (standalone + prove) and wallet"
if [ -n "${SEQ_BIN:-}" ] && [ -n "${WALLET_BIN:-}" ] && [ -z "$BUILD_ONLY" ]; then
  CURLABEL="prebuilt: $SEQ_BIN, $WALLET_BIN"
else
  fetch_zkr
  mkdir -p "$B/kit-bin/bin" "$B/kit-bin/logs"
  if [ "$(cat "$B/kit-bin/.build-key" 2>/dev/null)" = "$KIT_COMMIT" ] && [ -x "$B/kit-bin/bin/sequencer_service" ] && [ -x "$B/kit-bin/bin/wallet" ]; then
    note "reusing cached LEZ $LEZ_TAG binaries in $B/kit-bin/bin"
  else
    show "(cd $B/kit && CARGO_TARGET_DIR=$B/target-kit cargo build --release --locked --features standalone,prove -j $JOBS -p sequencer_service)"
    LAST_OUT=$B/kit-bin/logs/build-sequencer.log
    # shellcheck disable=SC2086  # BUILD_WRAP is a command prefix
    (cd "$B/kit" && CARGO_TARGET_DIR=$B/target-kit $BUILD_WRAP cargo build --release --locked --features standalone,prove -j "$JOBS" -p sequencer_service) \
      > "$LAST_OUT" 2>&1 || fail "sequencer_service build"
    show "(cd $B/kit && CARGO_TARGET_DIR=$B/target-kit cargo build --release --locked -j $JOBS -p wallet)"
    LAST_OUT=$B/kit-bin/logs/build-wallet.log
    # shellcheck disable=SC2086
    (cd "$B/kit" && CARGO_TARGET_DIR=$B/target-kit $BUILD_WRAP cargo build --release --locked -j "$JOBS" -p wallet) \
      > "$LAST_OUT" 2>&1 || fail "wallet build"
    cp "$B/target-kit/release/sequencer_service" "$B/target-kit/release/wallet" "$B/kit-bin/bin/" || fail "copy LEZ binaries"
    echo "$KIT_COMMIT" > "$B/kit-bin/.build-key"
  fi
  SEQ_BIN=$B/kit-bin/bin/sequencer_service
  WALLET_BIN=$B/kit-bin/bin/wallet
fi
[ -x "$SEQ_BIN" ] && [ -x "$WALLET_BIN" ] || fail "missing sequencer/wallet binary"
for b in "$SEQ_BIN" "$WALLET_BIN"; do
  "$b" --help >/dev/null 2>&1
  [ $? = 132 ] && fail "$b stopped with Illegal instruction"
done
pass
fi

# ===================================================================================== 4
if want bridge || want outbound; then
step "Build (or reuse cached) ${BUILD_ONLY:-bridge CLI (with token/bridge/attest guests), outbound host, and vault}"
if want bridge && { [ -z "${LEZ_BRIDGE_BIN:-}" ] || [ -n "$BUILD_ONLY" ]; }; then
  fetch_zkr
  show "(cd lez-bridge && CARGO_TARGET_DIR=$B/target-bridge $BUILD_WRAP cargo build --release --locked -j $JOBS -p lez_bridge_cli)"
  LAST_OUT=$B/build-cli.log
  # shellcheck disable=SC2086
  (cd "$REPO/lez-bridge" && CARGO_TARGET_DIR=$B/target-bridge $BUILD_WRAP cargo build --release --locked -j "$JOBS" -p lez_bridge_cli) > "$LAST_OUT" 2>&1 \
    || fail "CLI build"
  LEZ_BRIDGE_BIN=$B/target-bridge/release/lez-bridge
fi
if want bridge && { [ -z "${ATTEST_PUBLIC_ELF:-}" ] || [ -n "$BUILD_ONLY" ]; }; then
  show "(cd lez-bridge/attest/cycles && CARGO_TARGET_DIR=$B/target-attest-public $BUILD_WRAP cargo check --release --locked -j $JOBS)"
  LAST_OUT=$B/build-attest-public.log
  # attest_guest_public compiles C (blst for riscv32im): honor CC_/AR_/CFLAGS_riscv32im_risc0_zkvm_elf
  # and RISC0_FEATURE_bigint2 when already set in the environment, and leave risc0-build's own C setup
  # alone when unset (CI on Linux).
  # shellcheck disable=SC2086
  (cd "$REPO/lez-bridge/attest/cycles" && CARGO_TARGET_DIR=$B/target-attest-public $BUILD_WRAP cargo check --release --locked -j "$JOBS") > "$LAST_OUT" 2>&1 \
    || fail "attest_guest_public build"
  ATTEST_PUBLIC_ELF=$(find "$B/target-attest-public/riscv-guest" -name 'attest_guest_public.bin' 2>/dev/null | sed -n 1p)
  [ -f "${ATTEST_PUBLIC_ELF:-}" ] || fail "attest_guest_public.bin not found under $B/target-attest-public/riscv-guest"
fi
if want outbound && { [ -z "${OUTBOUND_HOST_BIN:-}" ] || [ -n "$BUILD_ONLY" ]; }; then
  show "(cd lez-bridge/outbound && CARGO_TARGET_DIR=$B/target-outbound $BUILD_WRAP cargo build --release --locked -j $JOBS -p outbound_host)"
  LAST_OUT=$B/build-outbound.log
  # shellcheck disable=SC2086
  (cd "$REPO/lez-bridge/outbound" && CARGO_TARGET_DIR=$B/target-outbound $BUILD_WRAP cargo build --release --locked -j "$JOBS" -p outbound_host) > "$LAST_OUT" 2>&1 \
    || fail "outbound_host build"
  OUTBOUND_HOST_BIN=$B/target-outbound/release/outbound_host
fi
VAULT_DIR=$REPO/vault
if [ -z "$BUILD_ONLY" ]; then
  if [ ! -f "$VAULT_DIR/lib/forge-std/src/Test.sol" ] || [ ! -d "$VAULT_DIR/lib/openzeppelin-contracts/contracts" ]; then
    run git -C "$REPO" submodule update --init --recursive vault/lib/forge-std vault/lib/openzeppelin-contracts || fail "vault submodules"
  fi
  LAST_OUT=$B/build-vault.log
  (cd "$VAULT_DIR" && forge build) > "$LAST_OUT" 2>&1 || fail "forge build"
fi
CLI=${LEZ_BRIDGE_BIN:-}; HOST=${OUTBOUND_HOST_BIN:-}
want bridge && { "$CLI" --help >/dev/null 2>&1 || fail "$CLI --help"; note "CLI $(shasum -a 256 "$CLI" | cut -c1-16)..."; [ -f "${ATTEST_PUBLIC_ELF:-}" ] || fail "missing ATTEST_PUBLIC_ELF"; note "attest_guest_public.bin $(shasum -a 256 "$ATTEST_PUBLIC_ELF" | cut -c1-16)..."; }
want outbound && { note "outbound_host $(shasum -a 256 "$HOST" | cut -c1-16)..."; run "$HOST" ids || fail "outbound_host ids"; }
pass
fi
[ -z "$BUILD_ONLY" ] || finish

# ===================================================================================== 5
step "Start local LEZ $LEZ_TAG standalone sequencer (RISC0_DEV_MODE=1) and anvil" "$L_CHAIN; $L_ETH"
LEZ_HOME=$RUN/lez-home
LEZ_NETCFG=${LEZ_NETCFG:-$B/kit/lez/sequencer/service/networks/local.json}
[ -f "$LEZ_NETCFG" ] || fail "missing LEZ $LEZ_TAG network config $LEZ_NETCFG (set LEZ_NETCFG with prebuilt binaries)"
show "$SEQ_BIN setup $LEZ_HOME --config $LEZ_NETCFG --funding-public-key 0101…0100 --create-channel"
LAST_OUT=$RUN/sequencer-setup.log
"$SEQ_BIN" setup "$LEZ_HOME" --config "$LEZ_NETCFG" \
  --funding-public-key "${BEDROCK_KEY:-0101010101010101010101010101010101010101010101010101010101010100}" \
  --create-channel > "$LAST_OUT" 2>&1 || fail "sequencer_service setup"
# LEZ's local.json genesis (its published test keys; lez-test-key.sh), a random channel id, no Bedrock node, no gossip.
python3 -I - "$LEZ_HOME/sequencer_config.json" "$LEZ_HOME" "$BLOCK_TIME" "127.0.0.1:$((LEZ_PORT + 1))" <<'PY' || fail "patch sequencer_config.json"
import json, os, sys
path, home, block_time, metrics = sys.argv[1:5]
c = json.load(open(path))
c["home"] = home
c["block_create_timeout"] = f"{block_time}s"
c["mempool_max_size"] = 200
c["bedrock_config"]["channel_id"] = os.urandom(32).hex()
if "salt" in (c.get("genesis") or {}):  # LEZ v0.4.1: a genesis salt of its own
    c["genesis"]["salt"] = os.urandom(32).hex()
c["bedrock_config"]["node_url"] = "http://127.0.0.1:9/"
c["metrics_listen_address"] = metrics
c["gossip"] = None
json.dump(c, open(path, "w"), indent=2)
PY
show "RISC0_DEV_MODE=1 $SEQ_BIN start $LEZ_HOME --rpc-listen-address 127.0.0.1:$LEZ_PORT --metrics-listen-address 127.0.0.1:$((LEZ_PORT + 1)) &"
( ulimit -n 4096 2>/dev/null; RISC0_DEV_MODE=1 RUST_LOG=${RUST_LOG:-warn} exec "$SEQ_BIN" start "$LEZ_HOME" \
    --rpc-listen-address "127.0.0.1:$LEZ_PORT" --metrics-listen-address "127.0.0.1:$((LEZ_PORT + 1))" ) \
  > "$RUN/sequencer.log" 2>&1 < /dev/null &
SEQ_PID=$!
res=""
for _ in $(seq 1 90); do
  res=$(curl -s -m 5 -X POST "$SEQ_URL/" -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"getLastBlockId","params":[]}')
  grep -q '"result"' <<<"$res" && break
  kill -0 "$SEQ_PID" 2>/dev/null || break
  sleep 1
done
grep -q '"result"' <<<"$res" || { LAST_OUT=$RUN/sequencer.log; fail "LEZ $LEZ_TAG sequencer did not answer"; }
note "sequencer pid $SEQ_PID, height $res"
if [ -r "/proc/$SEQ_PID/environ" ]; then
  if tr '\0' '\n' < "/proc/$SEQ_PID/environ" | grep -qx "RISC0_DEV_MODE=1"; then
    note "confirmed sequencer pid $SEQ_PID runs with RISC0_DEV_MODE=1"
  else
    fail "sequencer pid $SEQ_PID did NOT get RISC0_DEV_MODE=1"
  fi
else
  note "sequencer pid env check skipped (not readable on this host); it was started with RISC0_DEV_MODE=1"
fi

show "anvil --host 127.0.0.1 --port $ANVIL_PORT --silent &"
anvil --host 127.0.0.1 --port "$ANVIL_PORT" --silent > "$RUN/anvil.log" 2>&1 < /dev/null &
ANVIL_PID=$!
for _ in $(seq 1 30); do cast chain-id --rpc-url "$ETH_RPC" >/dev/null 2>&1 && break; sleep 1; done
EVM_CHAIN_ID=$(cast chain-id --rpc-url "$ETH_RPC" 2>/dev/null) || fail "anvil did not answer"
ANVIL0=$("$REPO/lez-bridge/scripts/anvil-dev-key.sh" 0) || fail "anvil-dev-key 0"
ANVIL3=$("$REPO/lez-bridge/scripts/anvil-dev-key.sh" 3) || fail "anvil-dev-key 3"
ANVIL0_ADDR=$(cast wallet address --private-key "$ANVIL0")
LOCAL_TEST_KEY=$("$REPO/lez-bridge/scripts/lez-test-key.sh") || fail "lez-test-key"
note "anvil pid $ANVIL_PID (chain id $EVM_CHAIN_ID), deployer0 $ANVIL0_ADDR"
pass

# ===================================================================================== 6
step "RFP-021: deploy eth_attest & eth_attest_probe (immutable) and start local mock beacon" "$L_LC"
LCW=$RUN/wallet-lc; mkdir -p "$LCW" "$RUN/lc"; chmod 700 "$LCW"
lccli() { LEE_WALLET_HOME_DIR=$LCW LEZ_BRIDGE_SEQUENCER=$SEQ_URL "$CLI" "$@"; }
LAST_OUT=$LCW/first-run.txt
lccli wallet check-health > "$LAST_OUT" 2>&1 || fail "lc wallet check-health"
chmod 600 "$LAST_OUT"
LAST_OUT=$RUN/lc/import-f.txt
lccli wallet account import public --secret "$LOCAL_TEST_KEY" > "$LAST_OUT" 2>&1 || fail "import genesis key"
LC_F=$(idof Public < "$LAST_OUT")
LAST_OUT=$RUN/lc/new-lp.txt
lccli wallet account new public > "$LAST_OUT" 2>&1 || fail "new public account LP"
LP=$(idof Public < "$LAST_OUT")
LAST_OUT=$RUN/lc/fund-lp.txt
lccli wallet auth-transfer send --from "Public/$LC_F" --to "Public/$LP" --amount 200000000000 > "$LAST_OUT" 2>&1 || fail "fund LP"
LAST_OUT=$RUN/lc/new-v.txt
lccli wallet account new private > "$LAST_OUT" 2>&1 || fail "new private account V"
LC_V=$(idof Private < "$LAST_OUT")
[ -n "$LP" ] && [ -n "$LC_V" ] || fail "could not create LP or LC_V"
note "LC public payer $LP, private updater $LC_V (RISC0_DEV_MODE=1)"

LAST_OUT=$RUN/lc/shield-v.txt
show "lez-bridge shield --from $LP --to $LC_V --amount 500000000   (RISC0_DEV_MODE=1)"
lccli shield --from "$LP" --to "$LC_V" --amount 500000000 > "$LAST_OUT" 2>&1 || fail "shield LC_V"

LAST_OUT=$RUN/lc/deploy-attest.txt
show "lez-bridge deploy --which attest --payer $LP"
lccli deploy --which attest --payer "$LP" > "$LAST_OUT" 2>&1 || fail "deploy attest"
AP=$(sed -n 's/^program //p' "$LAST_OUT" | sed -n 1p)
grep -qx "immutable" "$LAST_OUT" || fail "eth_attest was not deployed immutable"

LAST_OUT=$RUN/lc/deploy-probe.txt
show "lez-bridge deploy --which attest-probe --payer $LP"
lccli deploy --which attest-probe --payer "$LP" > "$LAST_OUT" 2>&1 || fail "deploy attest-probe"
PP=$(sed -n 's/^program //p' "$LAST_OUT" | sed -n 1p)
grep -qx "immutable" "$LAST_OUT" || fail "eth_attest_probe was not deployed immutable"
note "deployed eth_attest=$AP (immutable), eth_attest_probe=$PP (immutable)"

# Start loopback mock Beacon API serving ONLY local files from lez-bridge/attest/fixtures/sepolia.
python3 -I - "$FX" "$BEACON_PORT" > "$RUN/lc/beacon.log" 2>&1 <<'PY' &
import http.server, json, os, struct, sys, urllib.parse

fx, port = sys.argv[1], int(sys.argv[2])
meta = json.load(open(os.path.join(fx, "meta.json")))
fork_sched = open(os.path.join(fx, "fork_schedule.json"), "rb").read()
boots = {}
for name in ("bootstrap_same_period", "bootstrap_prev_period"):
    entry = meta[name]
    root = entry["block_root"].lower()
    boots[root] = (entry["slot"], open(os.path.join(fx, name + ".ssz"), "rb").read())
updates = {}
for u in meta["updates"]:
    p = int(u["period"])
    digest = bytes.fromhex(u["fork_digest"])
    payload = open(os.path.join(fx, f"update_period_{p}.ssz"), "rb").read()
    updates[p] = struct.pack("<Q", 4 + len(payload)) + digest + payload
fin_ssz = open(os.path.join(fx, "finality_update.ssz"), "rb").read()

class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *a):
        sys.stdout.write("%s - %s\n" % (self.address_string(), fmt % a)); sys.stdout.flush()
    def send_raw(self, code, ctype, body, extra=None):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        p = u.path
        if p == "/eth/v1/beacon/genesis":
            body = json.dumps({"data": {
                "genesis_validators_root": meta["genesis_validators_root"],
                "genesis_time": str(meta["genesis_time"]),
            }}).encode()
            return self.send_raw(200, "application/json", body)
        if p == "/eth/v1/config/fork_schedule":
            return self.send_raw(200, "application/json", fork_sched)
        if p.startswith("/eth/v1/beacon/headers/"):
            root = p.rsplit("/", 1)[-1].lower()
            if root in boots:
                slot = boots[root][0]
                body = json.dumps({"data": {"root": root, "header": {"message": {"slot": str(slot)}}}}).encode()
                return self.send_raw(200, "application/json", body)
            return self.send_raw(404, "application/json", b'{"message":"unknown header"}')
        if p.startswith("/eth/v1/beacon/light_client/bootstrap/"):
            root = p.rsplit("/", 1)[-1].lower()
            if root in boots:
                return self.send_raw(200, "application/octet-stream", boots[root][1], {"eth-consensus-version": "gloas"})
            return self.send_raw(404, "application/json", b'{"message":"unknown bootstrap"}')
        if p == "/eth/v1/beacon/light_client/finality_update":
            return self.send_raw(200, "application/octet-stream", fin_ssz, {"eth-consensus-version": "gloas"})
        if p == "/eth/v1/beacon/light_client/updates":
            qs = urllib.parse.parse_qs(u.query)
            sp = int(qs.get("start_period", ["-1"])[0])
            if sp in updates:
                return self.send_raw(200, "application/octet-stream", updates[sp], {"eth-consensus-version": "gloas"})
            return self.send_raw(404, "application/json", b'{"message":"unknown period"}')
        return self.send_raw(404, "application/json", b'{"message":"not found"}')

http.server.HTTPServer(("127.0.0.1", port), H).serve_forever()
PY
BEACON_PID=$!
for _ in $(seq 1 20); do curl -s -m 2 "$BEACON_URL/eth/v1/beacon/genesis" >/dev/null 2>&1 && break; sleep 0.5; done
curl -fsS -m 5 "$BEACON_URL/eth/v1/beacon/genesis" >/dev/null || fail "mock beacon did not start"
note "mock beacon listening on $BEACON_URL (pid $BEACON_PID)"
pass

# ===================================================================================== 7
step "RFP-021: Sepolia light-client fixtures (finality update, committee handoff, storage proof, refusals)" "$L_LC"
# Read fixture metadata from meta.json so no hex constants are duplicated here.
eval "$(python3 -I - "$FX/meta.json" <<'PY'
import json, sys
m = json.load(open(sys.argv[1]))
fu = m["finality_update"]
st = m["storage"]
print("CP_SAME=" + m["bootstrap_same_period"]["block_root"])
print("CP_PREV=" + m["bootstrap_prev_period"]["block_root"])
print("FIN_SLOT=" + str(fu["finalized_slot"]))
print("FIN_SIG_SLOT=" + str(fu["signature_slot"]))
print("FIN_ANCHOR=" + fu["finalized_execution_block_hash"])
print("ST_CONTRACT=" + st["contract"])
print("ST_MSLOT=" + str(st["mapping_slot_index"]))
print("ST_MKEY=" + st["mapping_key"])
PY
)"
# Shift genesis_time for historical fixture replay so signature_slot is ~1h ago and ws_deadline is ~4-5 days ahead.
NOW_S=$(date +%s)
TEST_GENESIS_TIME=$(( NOW_S - FIN_SIG_SLOT * 12 - 3600 ))
SALT1=0x0000000000000000000000000000000000000000000000000000000000000001
SALT2=0x0000000000000000000000000000000000000000000000000000000000000002
SALT3=0x0000000000000000000000000000000000000000000000000000000000000003

# 7a. Same-period finality update (period 1411 -> slot 11563424)
LAST_OUT=$RUN/lc/init-same.txt
show "lez-bridge attest init (same-period Sepolia bootstrap, public tx)"
lccli attest init --program "$AP" --from "$LP" --network sepolia --checkpoint "$CP_SAME" \
  --beacon "$BEACON_URL" --bootstrap-file "$FX/bootstrap_same_period.ssz" \
  --salt "$SALT1" --test-genesis-time "$TEST_GENESIS_TIME" > "$LAST_OUT" 2>&1 || fail "attest init (same period)"
INST_SAME=$(sed -n 's/^INSTANCE=//p' "$LAST_OUT" | sed -n 1p)
[ -n "$INST_SAME" ] || fail "no INSTANCE from attest init (same period)"

LAST_OUT=$RUN/lc/update-same.txt
show "lez-bridge attest update --kind finality (same period, RISC0_DEV_MODE=1)"
lccli attest update --program "$AP" --instance "$INST_SAME" --from "$LC_V" \
  --beacon "$BEACON_URL" --kind finality --update-file "$FX/finality_update.ssz" > "$LAST_OUT" 2>&1 \
  || fail "attest update (same-period finality)"

LAST_OUT=$RUN/lc/show-same.json
lccli --json attest show --program "$AP" --instance "$INST_SAME" --anchor-block-hash "$FIN_ANCHOR" > "$LAST_OUT" 2> "$RUN/lc/show-same.err" \
  || fail "attest show (same period)"
python3 -I - "$LAST_OUT" "$FIN_SLOT" "$FIN_ANCHOR" <<'PY' || fail "same-period finality assertions"
import json, sys
doc = json.load(open(sys.argv[1]))
want_slot, want_anchor = int(sys.argv[2]), sys.argv[3].lower()
assert doc["finalized_slot"] == want_slot, f"slot {doc['finalized_slot']} != {want_slot}"
assert doc["updates"] == 1, f"updates {doc['updates']} != 1"
assert doc["asked_anchor"]["recorded"] is True, "finalized anchor not recorded"
assert doc["asked_anchor"]["value"].lower() == want_anchor, "anchor value mismatch"
print(f"  same-period instance: slot={doc['finalized_slot']}, updates={doc['updates']}, anchor recorded=True")
PY

# 7b. Committee handoff (period 1410 -> period 1411 -> finalized slot 11563424)
LAST_OUT=$RUN/lc/init-prev.txt
show "lez-bridge attest init (prev-period Sepolia bootstrap, period 1410, public tx)"
lccli attest init --program "$AP" --from "$LP" --network sepolia --checkpoint "$CP_PREV" \
  --beacon "$BEACON_URL" --bootstrap-file "$FX/bootstrap_prev_period.ssz" \
  --salt "$SALT2" --test-genesis-time "$TEST_GENESIS_TIME" > "$LAST_OUT" 2>&1 || fail "attest init (prev period)"
INST_HO=$(sed -n 's/^INSTANCE=//p' "$LAST_OUT" | sed -n 1p)
[ -n "$INST_HO" ] || fail "no INSTANCE from attest init (prev period)"

LAST_OUT=$RUN/lc/show-ho-0.txt
lccli attest show --program "$AP" --instance "$INST_HO" > "$LAST_OUT" 2>&1 || fail "attest show (handoff 0)"
C_BEFORE=$(sed -n 's/.*current committee \(0x[0-9a-f]*\).*/\1/p' "$LAST_OUT" | sed -n 1p)
[ -n "$C_BEFORE" ] || fail "could not read initial current committee"
note "handoff instance $INST_HO initial committee $C_BEFORE (period 1410)"

# Before the period-1410 handoff, the period-1411 finality update must be refused.
assert_cli_refuses "$RUN/lc/refuse-early-fin.txt" "invalid sync committee period" \
  lccli attest update --program "$AP" --instance "$INST_HO" --from "$LC_V" \
  --beacon "$BEACON_URL" --kind finality --update-file "$FX/finality_update.ssz"

LAST_OUT=$RUN/lc/update-p1410.txt
show "lez-bridge attest update --kind period (period 1410 -> learns period 1411 committee, RISC0_DEV_MODE=1)"
lccli attest update --program "$AP" --instance "$INST_HO" --from "$LC_V" \
  --beacon "$BEACON_URL" --kind period --update-file "$FX/update_period_1410.ssz" > "$LAST_OUT" 2>&1 \
  || fail "attest update (period 1410)"

LAST_OUT=$RUN/lc/show-ho-1.txt
lccli attest show --program "$AP" --instance "$INST_HO" > "$LAST_OUT" 2>&1 || fail "attest show (handoff 1)"
C_NEXT=$(sed -n 's/.*next committee \(0x[0-9a-f]*\).*/\1/p' "$LAST_OUT" | sed -n 1p)
[ -n "$C_NEXT" ] || fail "next committee not learned after period-1410 update"
note "period-1410 update applied: next committee learned ($C_NEXT)"

LAST_OUT=$RUN/lc/update-ho-fin.txt
show "lez-bridge attest update --kind finality (period 1411 committee rotates in, RISC0_DEV_MODE=1)"
lccli attest update --program "$AP" --instance "$INST_HO" --from "$LC_V" \
  --beacon "$BEACON_URL" --kind finality --update-file "$FX/finality_update.ssz" > "$LAST_OUT" 2>&1 \
  || fail "attest update (handoff finality)"

LAST_OUT=$RUN/lc/show-ho-2.txt
lccli attest show --program "$AP" --instance "$INST_HO" --anchor-block-hash "$FIN_ANCHOR" > "$LAST_OUT" 2>&1 \
  || fail "attest show (handoff 2)"
C_AFTER=$(sed -n 's/.*current committee \(0x[0-9a-f]*\).*/\1/p' "$LAST_OUT" | sed -n 1p)
[ "$C_AFTER" = "$C_NEXT" ] && [ "$C_AFTER" != "$C_BEFORE" ] || fail "committee did not rotate ($C_BEFORE -> $C_AFTER, want $C_NEXT)"
grep -q "RECORDED by beacon slot $FIN_SLOT" "$LAST_OUT" || fail "handoff finalized anchor not recorded"
note "committee handoff confirmed on chain: $C_BEFORE -> $C_AFTER, finalized slot $FIN_SLOT"

# 7c. Reference consumer storage proof (ordinary public tx against the handoff anchor)
mkdir -p "$RUN/lc-slot"
cp "$FX/eth_getProof.json" "$RUN/lc-slot/eth_getProof.json"
cp "$FX/el_block_header.rlp.hex" "$RUN/lc-slot/header.rlp.hex"
LAST_OUT=$RUN/lc/prove-slot.txt
show "lez-bridge attest prove-slot (Sepolia fixture storage proof, public tx)"
lccli attest prove-slot --probe "$PP" --program "$AP" --instance "$INST_HO" --from "$LP" \
  --contract "$ST_CONTRACT" --mapping-slot "$ST_MSLOT" --key "$ST_MKEY" \
  --eq 1 --load-dir "$RUN/lc-slot" > "$LAST_OUT" 2>&1 || fail "attest prove-slot"
STMT_ID=$(sed -n 's/^STATEMENT_ID=//p' "$LAST_OUT" | sed -n 1p)
[ -n "$STMT_ID" ] || fail "no STATEMENT_ID from attest prove-slot"
note "storage statement verified on chain by eth_attest_probe: $STMT_ID"

# 7d. Negative light-client checks: wrong-chain update + stale weak-subjectivity checkpoint (B1.3)
if [ -f "$FX_MAIN/finality_update.ssz" ]; then
  # Refused natively before anything is sent. Its slots lie past this Sepolia store's bound, so the
  # first rule to refuse it is RFP021-E04; the chain mismatch itself is covered by the native tests.
  assert_cli_refuses "$RUN/lc/refuse-mainnet-on-sepolia.txt" "does not verify natively" \
    lccli attest update --program "$AP" --instance "$INST_HO" --from "$LC_V" \
    --beacon "$BEACON_URL" --kind finality --update-file "$FX_MAIN/finality_update.ssz"
fi
# The stale check is a differential test: the same finality update, from the same private account,
# that 7a applied to an instance whose genesis_time is shifted, sent to an instance with Sepolia's
# real genesis_time, whose window (it ends at the store's weak-subjectivity deadline, B1.3) closed
# on 2026-11-17. Natively the update verifies (slot rule passes); LEZ must refuse it on block time.
GENESIS_REAL=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["genesis_time"])' "$FX/meta.json")
SAME_SLOT=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["bootstrap_same_period"]["slot"])' "$FX/meta.json")
WS_DEADLINE=$(( GENESIS_REAL + (SAME_SLOT + 1348 * 32) * 12 ))   # ws_deadline_ms / 1000, ws_epochs(Sepolia) = 1348
[ "$(date +%s)" -gt "$WS_DEADLINE" ] || fail "precondition: the fixture's weak-subjectivity deadline ($WS_DEADLINE) has not passed yet"
note "unshifted instance: weak-subjectivity deadline $(date -u -d "@$WS_DEADLINE" '+%F %T' 2>/dev/null || echo "$WS_DEADLINE") UTC, passed"
LAST_OUT=$RUN/lc/init-stale.txt
lccli attest init --program "$AP" --from "$LP" --network sepolia --checkpoint "$CP_SAME" \
  --beacon "$BEACON_URL" --bootstrap-file "$FX/bootstrap_same_period.ssz" \
  --salt "$SALT3" > "$LAST_OUT" 2>&1 || fail "attest init (unshifted stale check)"
INST_STALE=$(sed -n 's/^INSTANCE=//p' "$LAST_OUT" | sed -n 1p)
[ -n "$INST_STALE" ] || fail "no INSTANCE from attest init (unshifted stale check)"
LAST_OUT=$RUN/lc/refuse-stale.txt
stale_rc=0
tmo 300 env LEE_WALLET_HOME_DIR="$LCW" LEZ_BRIDGE_SEQUENCER="$SEQ_URL" "$CLI" \
  attest update --program "$AP" --instance "$INST_STALE" --from "$LC_V" \
  --beacon "$BEACON_URL" --kind finality --update-file "$FX/finality_update.ssz" > "$LAST_OUT" 2>&1 || stale_rc=$?
echo "  stale update, exit $stale_rc; its last lines:"; grep -vE '^Transaction data|WARNING: [Pp]roving in dev mode' "$LAST_OUT" | tail -n 4 | cut -c1-300 | sed 's/^/    /'
[ "$stale_rc" != 0 ] || fail "stale 2026-11-12 fixture update unexpectedly applied past its weak-subjectivity deadline"
[ "$stale_rc" != 124 ] || fail "stale fixture update: the CLI did not return within 300 s"
grep -q "verified natively" "$LAST_OUT" || fail "stale update: expected it to verify natively and be refused by LEZ, not before"
# LEZ (rc3, v0.4.0) drops a private transaction whose window excludes the block time: the CLI reports it never
# included (seen 2026-11-28); a reverted inclusion or the window error text are accepted too.
grep -qiE "not included|outside of the validity window|but reverted" "$LAST_OUT" \
  || fail "stale update refused, but not by LEZ at inclusion (no 'not included' / validity window / revert)"
LAST_OUT=$RUN/lc/show-stale.json
lccli --json attest show --program "$AP" --instance "$INST_STALE" > "$LAST_OUT" 2> "$RUN/lc/show-stale.err" || fail "attest show (stale)"
python3 -I -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d["updates"] == 0, d["updates"]' "$LAST_OUT" \
  || fail "the stale instance's store advanced"
note "stale instance: the update 7a applied was dropped by LEZ (exit $stale_rc, past the weak-subjectivity deadline); its store has 0 updates"
pass

# ===================================================================================== 7b
step "RFP-021 public path (step 7b): attest_guest_public (init, finality, PeriodBegin/PeriodFinish, rotation, <10M gas), private --fee-payer, E04 refusal" "$L_LC_PUB"
PUB_CM=$RUN/lc/pub-committees
mkdir -p "$PUB_CM"
SALT4=0x0000000000000000000000000000000000000000000000000000000000000004

# 7b-a. Deploy attest_guest_public as a second immutable attestation program.
LAST_OUT=$RUN/lc/deploy-attest-pub.txt
show "lez-bridge deploy --which attest --elf $ATTEST_PUBLIC_ELF --payer $LP"
lccli deploy --which attest --elf "$ATTEST_PUBLIC_ELF" --payer "$LP" > "$LAST_OUT" 2>&1 || fail "deploy attest_guest_public"
AP_PUB=$(sed -n 's/^program //p' "$LAST_OUT" | sed -n 1p)
[ -n "$AP_PUB" ] || fail "no program id from deploy attest_guest_public"
grep -qx "immutable" "$LAST_OUT" || fail "attest_guest_public was not deployed immutable"
note "deployed attest_guest_public=$AP_PUB (immutable)"

# 7b-b1. Same-period instance on attest_guest_public: public Init + public finality UpdatePublic (1 tx).
LAST_OUT=$RUN/lc/pub-init-same.txt
show "lez-bridge attest init (attest_guest_public, same-period Sepolia bootstrap, public tx)"
lccli attest init --program "$AP_PUB" --from "$LP" --network sepolia --checkpoint "$CP_SAME" \
  --beacon "$BEACON_URL" --bootstrap-file "$FX/bootstrap_same_period.ssz" \
  --salt "$SALT1" --test-genesis-time "$TEST_GENESIS_TIME" --save-dir "$RUN/lc/pub-init-same-dir" > "$LAST_OUT" 2>&1 \
  || fail "public attest init (same period)"
INST_PUB_SAME=$(sed -n 's/^INSTANCE=//p' "$LAST_OUT" | sed -n 1p)
[ -n "$INST_PUB_SAME" ] || fail "no INSTANCE from public attest init (same period)"
assert_pub_gas "init (same-period)" "$LAST_OUT"
cp "$RUN"/lc/pub-init-same-dir/*.ssz "$PUB_CM/" && rm -f "$PUB_CM/bootstrap.ssz"

LAST_OUT=$RUN/lc/pub-show-same-0.json
lccli --json attest show --program "$AP_PUB" --instance "$INST_PUB_SAME" > "$LAST_OUT" 2> "$RUN/lc/pub-show-same-0.err" \
  || fail "public attest show (same period, before update)"
python3 -I - "$LAST_OUT" "$SAME_SLOT" <<'PY' || fail "public init same-period assertions"
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["finalized_slot"] == int(sys.argv[2]), f"slot {doc['finalized_slot']} != {sys.argv[2]}"
assert doc["updates"] == 0, f"updates {doc['updates']} != 0"
PY

LAST_OUT=$RUN/lc/pub-update-same.txt
show "lez-bridge attest update-public --kind finality (same period, 1 public tx)"
lccli attest update-public --program "$AP_PUB" --instance "$INST_PUB_SAME" --from "$LP" \
  --beacon "$BEACON_URL" --kind finality --committees "$PUB_CM" \
  --update-file "$FX/finality_update.ssz" > "$LAST_OUT" 2>&1 || fail "attest update-public (same-period finality)"
assert_pub_gas "update-public finality (same-period)" "$LAST_OUT"

LAST_OUT=$RUN/lc/pub-show-same-1.json
lccli --json attest show --program "$AP_PUB" --instance "$INST_PUB_SAME" --anchor-block-hash "$FIN_ANCHOR" > "$LAST_OUT" 2> "$RUN/lc/pub-show-same-1.err" \
  || fail "public attest show (same period, after update)"
python3 -I - "$LAST_OUT" "$FIN_SLOT" "$FIN_ANCHOR" <<'PY' || fail "public same-period finality assertions"
import json, sys
doc = json.load(open(sys.argv[1]))
want_slot, want_anchor = int(sys.argv[2]), sys.argv[3].lower()
assert doc["finalized_slot"] == want_slot, f"slot {doc['finalized_slot']} != {want_slot}"
assert doc["updates"] == 1, f"updates {doc['updates']} != 1"
assert doc["asked_anchor"]["recorded"] is True, "finalized anchor not recorded"
assert doc["asked_anchor"]["value"].lower() == want_anchor, "anchor value mismatch"
print(f"  public same-period instance: slot={doc['finalized_slot']}, updates={doc['updates']}, anchor recorded=True")
PY

# 7b-b2. Committee handoff on attest_guest_public: Init (period 1410) -> PeriodBegin -> PeriodFinish -> E04 refusal -> rotating finality update.
LAST_OUT=$RUN/lc/pub-init-prev.txt
show "lez-bridge attest init (attest_guest_public, prev-period Sepolia bootstrap 1410, public tx)"
lccli attest init --program "$AP_PUB" --from "$LP" --network sepolia --checkpoint "$CP_PREV" \
  --beacon "$BEACON_URL" --bootstrap-file "$FX/bootstrap_prev_period.ssz" \
  --salt "$SALT2" --test-genesis-time "$TEST_GENESIS_TIME" --save-dir "$RUN/lc/pub-init-prev-dir" > "$LAST_OUT" 2>&1 \
  || fail "public attest init (prev period)"
INST_PUB_HO=$(sed -n 's/^INSTANCE=//p' "$LAST_OUT" | sed -n 1p)
[ -n "$INST_PUB_HO" ] || fail "no INSTANCE from public attest init (prev period)"
assert_pub_gas "init (prev-period 1410)" "$LAST_OUT"
cp "$RUN"/lc/pub-init-prev-dir/*.ssz "$PUB_CM/" && rm -f "$PUB_CM/bootstrap.ssz"

LAST_OUT=$RUN/lc/pub-show-ho-0.txt
lccli attest show --program "$AP_PUB" --instance "$INST_PUB_HO" > "$LAST_OUT" 2>&1 || fail "public attest show (handoff 0)"
C_PUB_BEFORE=$(sed -n 's/.*current committee \(0x[0-9a-f]*\).*/\1/p' "$LAST_OUT" | sed -n 1p)
[ -n "$C_PUB_BEFORE" ] || fail "could not read initial public current committee"
grep -q "next committee unknown" "$LAST_OUT" || fail "initial public handoff instance already has next committee"
note "public handoff instance $INST_PUB_HO initial committee $C_PUB_BEFORE (period 1410)"

LAST_OUT=$RUN/lc/pub-p1410-begin.txt
show "lez-bridge attest update-public --kind period --step begin (period 1410, public tx)"
lccli attest update-public --program "$AP_PUB" --instance "$INST_PUB_HO" --from "$LP" \
  --beacon "$BEACON_URL" --kind period --step begin --committees "$PUB_CM" \
  --update-file "$FX/update_period_1410.ssz" --save-dir "$RUN/lc/pub-p1410" > "$LAST_OUT" 2>&1 \
  || fail "attest update-public (period 1410 Begin)"
assert_pub_gas "period 1410 Begin" "$LAST_OUT"

LAST_OUT=$RUN/lc/pub-p1410-finish.txt
show "lez-bridge attest update-public --kind period --step finish (period 1410, public tx)"
lccli attest update-public --program "$AP_PUB" --instance "$INST_PUB_HO" --from "$LP" \
  --beacon "$BEACON_URL" --kind period --step finish --committees "$PUB_CM" \
  --load-dir "$RUN/lc/pub-p1410" > "$LAST_OUT" 2>&1 || fail "attest update-public (period 1410 Finish)"
assert_pub_gas "period 1410 Finish" "$LAST_OUT"

LAST_OUT=$RUN/lc/pub-show-ho-1.txt
lccli attest show --program "$AP_PUB" --instance "$INST_PUB_HO" > "$LAST_OUT" 2>&1 || fail "public attest show (handoff 1)"
C_PUB_NEXT=$(sed -n 's/.*next committee \(0x[0-9a-f]*\).*/\1/p' "$LAST_OUT" | sed -n 1p)
[ -n "$C_PUB_NEXT" ] || fail "next committee not learned after public PeriodFinish"
grep -q "updates 1" "$LAST_OUT" || fail "public handoff store did not advance to updates 1 after PeriodFinish"
note "public PeriodBegin/PeriodFinish applied: next committee learned ($C_PUB_NEXT)"

# 7b-e. Refusal: update-public of a stale (past weak-subjectivity) fixture must be refused with RFP021-E04.
# As public-demo/prove/cli-run.sh (ws stage): re-date signature_slot by +2,000 epochs (> 1,348 ws_epochs)
# against a store that knows its next committee so the program's ws_check triggers RFP021-E04.
python3 -I - "$FX/finality_update.ssz" "$RUN/lc/ws-far.ssz" <<'PY' || fail "create stale ws-far.ssz"
import sys
u = bytearray(open(sys.argv[1], "rb").read()); n = len(u)
slot = int.from_bytes(u[n - 8:], "little") + 2_000 * 32
u[n - 8:] = slot.to_bytes(8, "little")
open(sys.argv[2], "wb").write(u)
PY
assert_cli_refuses "$RUN/lc/pub-refuse-ws.txt" "RFP021-E04" \
  lccli attest update-public --program "$AP_PUB" --instance "$INST_PUB_HO" --from "$LP" \
  --beacon "$BEACON_URL" --kind finality --committees "$PUB_CM" --update-file "$RUN/lc/ws-far.ssz"

# Rotating finality update (signed by period 1411 next committee, 1 public tx).
LAST_OUT=$RUN/lc/pub-update-ho-fin.txt
show "lez-bridge attest update-public --kind finality (rotation into period 1411, 1 public tx)"
lccli attest update-public --program "$AP_PUB" --instance "$INST_PUB_HO" --from "$LP" \
  --beacon "$BEACON_URL" --kind finality --committees "$PUB_CM" \
  --update-file "$FX/finality_update.ssz" > "$LAST_OUT" 2>&1 || fail "attest update-public (handoff rotation)"
assert_pub_gas "rotation into 1411" "$LAST_OUT"

LAST_OUT=$RUN/lc/pub-show-ho-2.txt
lccli attest show --program "$AP_PUB" --instance "$INST_PUB_HO" --anchor-block-hash "$FIN_ANCHOR" > "$LAST_OUT" 2>&1 \
  || fail "public attest show (handoff 2)"
C_PUB_AFTER=$(sed -n 's/.*current committee \(0x[0-9a-f]*\).*/\1/p' "$LAST_OUT" | sed -n 1p)
[ "$C_PUB_AFTER" = "$C_PUB_NEXT" ] && [ "$C_PUB_AFTER" != "$C_PUB_BEFORE" ] || fail "public committee did not rotate ($C_PUB_BEFORE -> $C_PUB_AFTER, want $C_PUB_NEXT)"
grep -q "updates 2" "$LAST_OUT" || fail "public handoff store did not advance to updates 2 after rotation"
grep -q "RECORDED by beacon slot $FIN_SLOT" "$LAST_OUT" || fail "public handoff finalized anchor not recorded"
note "public committee handoff confirmed on chain: $C_PUB_BEFORE -> $C_PUB_AFTER, finalized slot $FIN_SLOT (updates 2)"

# 7b-d. On the MAIN attestation program ($AP, private path): one private `attest update` with
# `--fee-payer <public account of the same wallet>`, asserting the public payer's balance went down
# and the private account's did not. Use a freshly shielded private account LC_V2 in the same wallet
# (LC_V paid its own fees in step 7 and still holds a queued unused-reserve refund that its next
# private tx would sweep back into its balance).
LAST_OUT=$RUN/lc/new-v2.txt
lccli wallet account new private > "$LAST_OUT" 2>&1 || fail "new private account LC_V2"
LC_V2=$(idof Private < "$LAST_OUT")
[ -n "$LC_V2" ] || fail "could not create LC_V2"
LAST_OUT=$RUN/lc/shield-v2.txt
show "lez-bridge shield --from $LP --to $LC_V2 --amount 100000000   (RISC0_DEV_MODE=1)"
lccli shield --from "$LP" --to "$LC_V2" --amount 100000000 > "$LAST_OUT" 2>&1 || fail "shield LC_V2"

LAST_OUT=$RUN/lc/init-priv-fp.txt
show "lez-bridge attest init (main eth_attest, instance for private --fee-payer test)"
lccli attest init --program "$AP" --from "$LP" --network sepolia --checkpoint "$CP_SAME" \
  --beacon "$BEACON_URL" --bootstrap-file "$FX/bootstrap_same_period.ssz" \
  --salt "$SALT4" --test-genesis-time "$TEST_GENESIS_TIME" > "$LAST_OUT" 2>&1 || fail "attest init (private --fee-payer instance)"
INST_PRIV_FP=$(sed -n 's/^INSTANCE=//p' "$LAST_OUT" | sed -n 1p)
[ -n "$INST_PRIV_FP" ] || fail "no INSTANCE from attest init (private --fee-payer instance)"

lccli wallet account sync-private > "$RUN/lc/sync-v2-0.txt" 2>&1 || fail "sync private wallet before --fee-payer update"
LAST_OUT=$RUN/lc/v2-bal-0.txt
lccli wallet account get --account-id "Private/$LC_V2" > "$LAST_OUT" 2>&1 || fail "read private balance before --fee-payer update"
v_priv_0=$(sed -n 's/^Balance \([0-9]*\).*/\1/p' "$LAST_OUT" | tail -n 1)
lp_bal_0=$(native "$LP")
[ "${v_priv_0:-0}" = 100000000 ] || fail "unexpected LC_V2 balance before --fee-payer update: ${v_priv_0:-?}, want 100000000"
[ -n "$lp_bal_0" ] || fail "unreadable LP balance before --fee-payer update"

LAST_OUT=$RUN/lc/update-priv-fp.txt
show "lez-bridge attest update --from $LC_V2 --fee-payer $LP (private tx, public fee payer, RISC0_DEV_MODE=1)"
lccli attest update --program "$AP" --instance "$INST_PRIV_FP" --from "$LC_V2" --fee-payer "$LP" \
  --beacon "$BEACON_URL" --kind finality --update-file "$FX/finality_update.ssz" > "$LAST_OUT" 2>&1 \
  || fail "private attest update with public --fee-payer"

lp_bal_1=$(native "$LP")
lccli wallet account sync-private > "$RUN/lc/sync-v2-1.txt" 2>&1 || fail "sync private wallet after --fee-payer update"
LAST_OUT=$RUN/lc/v2-bal-1.txt
lccli wallet account get --account-id "Private/$LC_V2" > "$LAST_OUT" 2>&1 || fail "read private balance after --fee-payer update"
v_priv_1=$(sed -n 's/^Balance \([0-9]*\).*/\1/p' "$LAST_OUT" | tail -n 1)
[ -n "$v_priv_1" ] && [ -n "$lp_bal_1" ] || fail "unreadable balances after --fee-payer update (LP=${lp_bal_1:-?}, V2=${v_priv_1:-?})"
[ "$lp_bal_1" -lt "$lp_bal_0" ] || fail "public fee-payer balance did not decrease ($lp_bal_0 -> $lp_bal_1)"
[ "$v_priv_1" = "$v_priv_0" ] || fail "private account balance changed despite public --fee-payer ($v_priv_0 -> $v_priv_1)"

LAST_OUT=$RUN/lc/show-priv-fp.json
lccli --json attest show --program "$AP" --instance "$INST_PRIV_FP" --anchor-block-hash "$FIN_ANCHOR" > "$LAST_OUT" 2> "$RUN/lc/show-priv-fp.err" \
  || fail "attest show (private --fee-payer instance)"
python3 -I - "$LAST_OUT" "$FIN_SLOT" "$FIN_ANCHOR" <<'PY' || fail "private --fee-payer store assertions"
import json, sys
doc = json.load(open(sys.argv[1]))
assert doc["finalized_slot"] == int(sys.argv[2]), f"slot {doc['finalized_slot']} != {sys.argv[2]}"
assert doc["updates"] == 1, f"updates {doc['updates']} != 1"
assert doc["asked_anchor"]["recorded"] is True, "anchor not recorded"
assert doc["asked_anchor"]["value"].lower() == sys.argv[3].lower(), "anchor mismatch"
PY
note "private update with public --fee-payer $LP: public balance $lp_bal_0 -> $lp_bal_1 (paid $((lp_bal_0 - lp_bal_1))), private $LC_V2 balance unchanged at $v_priv_1"

kill "$BEACON_PID" 2>/dev/null || true; BEACON_PID=""
pass

# ------------------------------------------------------------------------------------- roundtrip helper
roundtrip() {
  show "R=$R RESUME=1 STOP_AFTER=$1 RELEASE_DELAY=$RELEASE_DELAY SEQ=$SEQ_URL ETH_RPC=$ETH_RPC lez-bridge/scripts/e2e-roundtrip.sh"
  LAST_OUT=$R/roundtrip.log
  R=$R RESUME=1 STOP_AFTER=$1 RELEASE_DELAY=$RELEASE_DELAY VAULT_DIR=$VAULT_DIR TGT=$B/target-outbound \
    HOST=$HOST CLI_SRC=$CLI LEZ_RPC=$SEQ_URL SEQ=$SEQ_URL ETH_RPC=$ETH_RPC LOCK=$RUN_WRAP TMPDIR_OUTBOUND=$RUN/tmp \
    bash "$REPO/lez-bridge/scripts/e2e-roundtrip.sh"
}
rt_done() { grep -qx "$1" "$R/steps.done" 2>/dev/null; }
ids() { . "$R/ids.env"; }

# ===================================================================================== 8
step "Deploy bridge + token on LEZ, BridgeVault (RoundTripDeploy.s.sol) + DepositDesk on anvil" "$L_ETH"
mkdir -p "$R/wallet" "$RUN/tmp"; chmod 700 "$R/wallet"
LEE_WALLET_HOME_DIR=$R/wallet LEZ_BRIDGE_SEQUENCER=$SEQ_URL "$CLI" wallet check-health > "$R/wallet/first-run.txt" 2>&1
chmod 600 "$R/wallet/first-run.txt"
roundtrip programs && rt_done programs || fail "round trip: programs"
roundtrip vault && rt_done vault || fail "round trip: vault"
ids

# Deploy DepositDesk in front of the round-trip vault (feeBps = 30 = 0.3%).
LAST_OUT=$RUN/deploy-desk.json
show "forge create src/desk/DepositDesk.sol:DepositDesk --constructor-args $VAULT $ANVIL0_ADDR $DESK_FEE_BPS"
(cd "$VAULT_DIR" && forge create src/desk/DepositDesk.sol:DepositDesk \
  --rpc-url "$ETH_RPC" --private-key "$ANVIL0" --broadcast --json \
  --constructor-args "$VAULT" "$ANVIL0_ADDR" "$DESK_FEE_BPS") > "$LAST_OUT" 2> "$RUN/deploy-desk.err" || { cat "$RUN/deploy-desk.err"; fail "deploy DepositDesk"; }
# forge prints one JSON object (pretty-printed); anything before its first "{" is skipped
DESK=$(python3 -I -c '
import json, sys
t = open(sys.argv[1]).read()
print(json.JSONDecoder().raw_decode(t[t.index("{"):])[0]["deployedTo"])' "$LAST_OUT") || fail "parse DepositDesk address"
[ "$(cast call "$DESK" 'vault()(address)' --rpc-url "$ETH_RPC" | lower)" = "$(echo "$VAULT" | lower)" ] || fail "desk vault mismatch"
[ "$(cast call "$DESK" 'feeBps()(uint256)' --rpc-url "$ETH_RPC" | cut -d' ' -f1)" = "$DESK_FEE_BPS" ] || fail "desk feeBps mismatch"
note "DepositDesk deployed at $DESK (vault=$VAULT, feeBps=$DESK_FEE_BPS)"

roundtrip setup && rt_done setup || fail "round trip: setup"
ids
pass

# ===================================================================================== 9
step "Round trip: anvil deposits (direct + DepositDesk) -> LEZ claims (direct + relayed) -> burns -> G2 updates -> G3 releases" "$L_RT"
v_usdc_0=$(tbal "$USDC" "$VAULT"); v_eth_0=$(ebal "$VAULT"); d_eth_0=$(ebal "$DESK")
[ "$v_usdc_0" = 0 ] && [ "$v_eth_0" = 0 ] && [ "$d_eth_0" = 0 ] || fail "vault/desk non-zero before deposits"

# 9a. Deposits: P's 6 direct deposits, then X's 0.01 ETH deposit through DepositDesk.
roundtrip deposits && rt_done deposits || fail "round trip: deposits"
XW=$R/wallet-x; mkdir -p "$XW" "$RUN/x"; chmod 700 "$XW" "$RUN/x"
xcli() { LEE_WALLET_HOME_DIR=$XW LEZ_BRIDGE_SEQUENCER=$SEQ_URL "$CLI" "$@"; }
pcli() { LEE_WALLET_HOME_DIR=$R/wallet LEZ_BRIDGE_SEQUENCER=$SEQ_URL "$CLI" "$@"; }
xcli wallet check-health > "$XW/first-run.txt" 2>&1; chmod 600 "$XW/first-run.txt"
LAST_OUT=$RUN/x/new.out; xcli wallet account new public > "$LAST_OUT" 2>&1 || fail "new account X"
X=$(idof Public < "$LAST_OUT"); XPK=$(pkof < "$LAST_OUT")
[ -n "$X" ] && { [ ${#XPK} = 66 ] || [ ${#XPK} = 64 ]; } || fail "could not create X"
newsecret "$RUN/x/deposit.secret"
XC=$("$CLI" commitment --secret-file "$RUN/x/deposit.secret" --dest "$X" --eth-token "$ETH" --denom "$D_ETH" --cfg-id "$CFG_ID" | sed -n 1p)
grep -qE '^0x[0-9a-f]{64}$' <<<"$XC" || fail "X commitment"

# Quote and send X's deposit through DepositDesk.depositETHWithFee.
DESK_QUOTE=$(cast call "$DESK" "quote(address,uint32)(uint256,uint256,uint256,uint256)" "$ETH" 0 --rpc-url "$ETH_RPC")
DESK_FEE=$(echo "$DESK_QUOTE" | sed -n 3p | cut -d' ' -f1)
DESK_TOTAL=$(echo "$DESK_QUOTE" | sed -n 4p | cut -d' ' -f1)
ZERO32=0x0000000000000000000000000000000000000000000000000000000000000000
LAST_OUT=$RUN/x/deposit.json
show "cast send $DESK 'depositETHWithFee(uint32,bytes32,bytes32)' 0 $XC $ZERO32 --value $DESK_TOTAL"
cast send "$DESK" "depositETHWithFee(uint32,bytes32,bytes32)" 0 "$XC" "$ZERO32" --value "$DESK_TOTAL" \
  --private-key "$ANVIL0" --rpc-url "$ETH_RPC" --json > "$LAST_OUT" 2>&1 || fail "X DepositDesk deposit"

# Balance assertions after deposits (6 direct for P + 1 via DepositDesk for X).
v_usdc_1=$(tbal "$USDC" "$VAULT"); v_eth_1=$(ebal "$VAULT"); d_eth_1=$(ebal "$DESK")
[ "$v_usdc_1" = 1212000000 ] || fail "vault USDC after deposits: $v_usdc_1, want 1212000000"
[ "$v_eth_1" = 131300000000000000 ] || fail "vault ETH after deposits: $v_eth_1, want 131300000000000000"
[ "$d_eth_1" = "$DESK_FEE" ] || fail "desk ETH after deposit: $d_eth_1, want $DESK_FEE"
note "balances after deposits: vault USDC=$v_usdc_1, vault ETH=$v_eth_1, desk ETH=$d_eth_1"

# 9b. Claims: P's 6 direct claims + X's relayed claim into zero-LEZ account.
roundtrip claims && rt_done claims || fail "round trip: claims"
p_bal_after_claim=$(pcli balances --token-program "$TP" 2>/dev/null)
p_usdc_c=$(awk -v p="Public/$P" -v d="$DEF_USDC" '$1 == p && $2 == d {print $3}' <<<"$p_bal_after_claim")
p_eth_c=$(awk -v p="Public/$P" -v d="$DEF_ETH" '$1 == p && $2 == d {print $3}' <<<"$p_bal_after_claim")
[ "${p_usdc_c:-0}" = 1200000000 ] || fail "P wrapped USDC after claims: ${p_usdc_c:-0}, want 1200000000"
[ "${p_eth_c:-0}" = 120000000000000000 ] || fail "P wrapped ETH after claims: ${p_eth_c:-0}, want 120000000000000000"
note "P wrapped balances after claims: wUSDC=$p_usdc_c, wETH=$p_eth_c"

XLEAF=$(cast call "$VAULT" "depositLeaf(address,uint256,bytes32)(bytes32)" "$ETH" "$D_ETH" "$XC" --rpc-url "$ETH_RPC")
XIDX=$(( $(grep -nix "$XLEAF" "$R/leaves.txt" | cut -d: -f1) - 1 ))
[ "$XIDX" -ge 0 ] || fail "X leaf not under attested root"

RW=$R/wallet-relay; mkdir -p "$RW" "$RUN/relay"; chmod 700 "$RW"
rcli() { LEE_WALLET_HOME_DIR=$RW LEZ_BRIDGE_SEQUENCER=$SEQ_URL "$CLI" "$@"; }
rcli wallet check-health > "$RW/first-run.txt" 2>&1; chmod 600 "$RW/first-run.txt"
LAST_OUT=$RUN/relay/new.out; rcli wallet account new public > "$LAST_OUT" 2>&1 || fail "relay payer account"
RP=$(idof Public < "$LAST_OUT"); RPK=$(pkof < "$LAST_OUT")
pcli wallet auth-transfer send --from "Public/$F" --to-initial-key "$RPK" --amount 100000000 > "$RUN/relay/fund.out" 2>&1 || fail "fund relay payer"
P=$RUN/relay CLI=$CLI RELAY_WALLET=$RW SEQUENCER=$SEQ_URL BRIDGE=$BP TOKEN_PROGRAM=$TP PAYER=$RP \
  RELAY_STATE=$RUN/relay/state.json RELAY_LOG=$RUN/relay/relayer.log python3 -I "$REPO/public-demo/relayer/relayer.py" --bind-payer \
  > "$RUN/relay/bind.out" 2>&1 || fail "bind relay payer"
P=$RUN/relay CLI=$CLI RELAY_WALLET=$RW SEQUENCER=$SEQ_URL RELAY_LISTEN=127.0.0.1:$RELAY_PORT BRIDGE=$BP \
  TOKEN_PROGRAM=$TP PAYER=$RP RELAY_STATE=$RUN/relay/state.json RELAY_LOG=$RUN/relay/relayer.log \
  nohup python3 -I "$REPO/public-demo/relayer/relayer.py" > "$RUN/relay/relayer.out" 2>&1 < /dev/null &
RELAY_PID=$!
RELAY=http://127.0.0.1:$RELAY_PORT/relay
for _ in $(seq 1 20); do curl -s -m 2 "$RELAY/info" >/dev/null 2>&1 && break; sleep 1; done
curl -fsS -m 5 "$RELAY/info" >/dev/null || fail "relayer did not answer"

XCLAIM=(claim --bridge "$BP" --token-program "$TP" --from "$X" --eth-token "$ETH" --denom-index 0 --denom "$D_ETH"
        --secret-file "$RUN/x/deposit.secret" --cfg-id "$CFG_ID" --leaves "$R/leaves.txt" --index "$XIDX")
p0=$(native "$RP")
LAST_OUT=$RUN/x/claim.out
xcli "${XCLAIM[@]}" --relay "$RELAY" > "$LAST_OUT" 2>&1 || fail "X relayed claim"
sleep 2
p1=$(native "$RP")
[ "$p1" -lt "$p0" ] || fail "relay payer balance did not decrease ($p0 -> $p1)"
xn=$(native "$X")
[ "${xn:-0}" = 0 ] || fail "X native LEZ after relayed claim: $xn, want 0"
x_weth=$(xcli balances --token-program "$TP" 2>/dev/null | awk -v x="Public/$X" -v d="$DEF_ETH" '$1 == x && $2 == d {print $3}')
[ "${x_weth:-0}" = "$D_ETH" ] || fail "X wrapped ETH after claim: ${x_weth:-0}, want $D_ETH"
note "X after relayed claim: native=0, wETH=$x_weth (relay paid $((p0 - p1)))"

# 9c. Burns: X burns 0.01 wETH, P burns batch 1.
XR=$(cast keccak "e2e-ci-x-recipient-$STAMP" | cut -c1-42)
newsecret "$RUN/x/exit.secret"
XE=$("$CLI" exit-commitment --secret-file "$RUN/x/exit.secret" --eth-dest "$XR" --eth-token "$ETH" --denom "$D_ETH" \
  --max-relay-fee "$XMAX_ETH" --cfg-id "$CFG_ID" | sed -n 1p)
grep -qE '^0x[0-9a-f]{64}$' <<<"$XE" || fail "X exit commitment"
pcli wallet auth-transfer send --from "Public/$F" --to-initial-key "$XPK" --amount 50000000 > "$RUN/x/topup.out" 2>&1 || fail "top up X"
LAST_OUT=$RUN/x/burn.out
xcli burn --bridge "$BP" --token-program "$TP" --from "$X" --definition "$DEF_ETH" --amount "$D_ETH" --exit "$XE" > "$LAST_OUT" 2>&1 || fail "X burn"
x_weth_after=$(xcli balances --token-program "$TP" 2>/dev/null | awk -v x="Public/$X" -v d="$DEF_ETH" '$1 == x && $2 == d {print $3}')
[ "${x_weth_after:-0}" = 0 ] || fail "X wrapped ETH after burn: ${x_weth_after:-0}, want 0"
note "X burned $D_ETH wETH -> balance now 0"

roundtrip burns1 && rt_done burns1 || fail "round trip: burns1"
echo "x $XE" >> "$R/exit-commitments.txt"

# 9d. G2-lite updates and G3 releases.
roundtrip submit1 && rt_done submit1 || fail "round trip: submit1"
grep -qi "$(echo "${XE#0x}" | lower)" "$R/update1/report.json" || fail "X exit not in G2 update 1"
roundtrip releases2 && rt_done releases2 || fail "round trip: releases2"

XIDX_E=$(python3 -I - "$XE" "$R/exit-leaves.txt" "$CFG_ID" "$ETH" "$D_ETH" <<'PY'
import hashlib, sys
E, lf, cfg, tok, d = sys.argv[1:]
tag = bytes.fromhex("22018742ad6028fda6cb0726afaae90ea20dff3cef6b1ec5b3c14f856d76c59c")
leaf = "0x" + hashlib.sha256(tag + bytes.fromhex(cfg[2:]) + bytes.fromhex(tok[2:]) + int(d).to_bytes(32, "big") + bytes.fromhex(E[2:])).hexdigest()
print([l.strip() for l in open(lf) if l.strip()].index(leaf))
PY
) || fail "X exit leaf not in exit-leaves.txt"
LAST_OUT=$RUN/x/release.txt
# shellcheck disable=SC2086
$RUN_WRAP "$HOST" release --secret "$(cat "$RUN/x/exit.secret")" --eth-dest "$XR" --token "$ETH" --denom "$D_ETH" \
  --max-relay-fee "$XMAX_ETH" --cfg-id "$CFG_ID" --leaves "$R/exit-leaves.txt" --index "$XIDX_E" --relayer "$ETH" --relay-fee 0 \
  > "$LAST_OUT" 2>&1 || fail "X G3 release (executor)"
XROOT=$(sed -n 's/^ROOT=//p' "$LAST_OUT"); XNF=$(sed -n 's/^NULLIFIER=//p' "$LAST_OUT"); XSEAL=$(sed -n 's/^SEAL=//p' "$LAST_OUT")
at=$(cast call "$VAULT" "releasableAt(address,bytes32)(uint256)" "$ETH" "$XROOT" --rpc-url "$ETH_RPC" | cut -d' ' -f1)
while [ "$(date +%s)" -le "$((at + 1))" ]; do sleep 2; done
cast send "$ANVIL0_ADDR" --value 0 --private-key "$ANVIL0" --rpc-url "$ETH_RPC" >/dev/null
b0=$(ebal "$XR")
LAST_OUT=$RUN/x/release-tx.json
cast send "$VAULT" "release(bytes,bytes32,bytes32,address,uint32,address,address,uint256)" \
  "$XSEAL" "$XROOT" "$XNF" "$ETH" 0 "$XR" "$ETH" 0 --private-key "$ANVIL0" --rpc-url "$ETH_RPC" --json > "$LAST_OUT" 2>&1 \
  || fail "X release tx"
XTX=$(python3 -I -c 'import json,sys;print(json.load(open(sys.argv[1]))["transactionHash"])' "$LAST_OUT")
b1=$(ebal "$XR")
[ "$((b1 - b0))" = "$((D_ETH - WF_ETH))" ] || fail "X recipient got $((b1 - b0)), want $((D_ETH - WF_ETH))"
[ "$(cast call "$VAULT" 'releaseNullifierSpent(bytes32)(bool)' "$XNF" --rpc-url "$ETH_RPC")" = true ] || fail "X release nullifier not spent"
echo "x $XTX" >> "$R/released.txt"
note "X released on anvil: recipient $XR +$((b1 - b0)) wei, nullifier spent"

# 9e. Closing solvency + privacy reconciliation across every deposit and release.
roundtrip "" || fail "round trip: closing checks"
kill "$RELAY_PID" 2>/dev/null || true; RELAY_PID=""
pass

# ===================================================================================== 10
step "Local security e2e cases: double-claim, wrong-chain, frozen token, C1/H1/M2" "$L_SEC"
mkdir -p "$RUN/sec"
LEZ_CHAIN_ID=$(pcli chain-id | sed -n 's/^LEZ_CHAIN_ID=//p')
ZONE_ID=$("$CLI" source-id | sed -n 's/^ZONE_ID=//p')
CONFIG_PDA=$("$CLI" program-id --bridge "$BP" | sed -n 's/^CONFIG=//p')

# 10a. Double-claim refused (CLI pre-check AND on-chain revert, supply unchanged). X signs and pays
# the repeat itself, and an included revert costs its whole gas limit: top X up first.
pcli wallet auth-transfer send --from "Public/$F" --to-initial-key "$XPK" --amount 50000000 > "$RUN/sec/topup-x.txt" 2>&1 || fail "top up X for the repeat claim"
s_eth_0=$(supply_of pcli definition --token-program "$TP" --definition "$DEF_ETH")
assert_cli_refuses "$RUN/sec/double-claim-cli.txt" "already claimed" xcli "${XCLAIM[@]}"
assert_reverts_onchain "$RUN/sec/double-claim-chain.txt" xcli --no-precheck --allow-revert "${XCLAIM[@]}"
s_eth_1=$(supply_of pcli definition --token-program "$TP" --definition "$DEF_ETH")
[ "$s_eth_0" = "$s_eth_1" ] || fail "double claim changed wrapped ETH supply ($s_eth_0 -> $s_eth_1)"

# 10b. Wrong-chain refused (wrong LEZ channel id on init, AND wrong EVM chain id / cfg_id on claim)
BAD_LEZ_CHAIN=0x1111111111111111111111111111111111111111111111111111111111111111
assert_cli_refuses "$RUN/sec/wrong-lez-chain.txt" "is not this chain's channel id" \
  pcli init --bridge "$BP" --token-program "$TP" --admin "$P" --vault "$VAULT" --chain-id "$EVM_CHAIN_ID" \
  --lez-chain-id "$BAD_LEZ_CHAIN" --freezer "$P" --attestor "$P" --payer "$P"

WRONG_CFG=$("$CLI" cfg-id --vault "$VAULT" --chain-id 1 --lez-chain-id "$LEZ_CHAIN_ID" --zone-id "$ZONE_ID" --bridge "$BP" \
  | sed -n 's/^CFG_ID=//p')
[ -n "$WRONG_CFG" ] && [ "$(echo "$WRONG_CFG" | lower)" != "$(echo "$CFG_ID" | lower)" ] || fail "bad WRONG_CFG"
newsecret "$RUN/sec/wrong-chain.secret"
WC=$("$CLI" commitment --secret-file "$RUN/sec/wrong-chain.secret" --dest "$P" --eth-token "$USDC" --denom "$D_USDC" --cfg-id "$WRONG_CFG" | sed -n 1p)
python3 -I - "$WRONG_CFG" "$USDC" "$D_USDC" "$WC" > "$RUN/sec/wrong-chain-leaves.txt" 2> "$RUN/sec/wrong-chain-root.txt" <<'PY'
import hashlib, sys
h = lambda *p: hashlib.sha256(b"".join(p)).digest()
tag = bytes.fromhex("9e8d098bfe4f2807258ba6b200534afcacae50702d4735cb40a3f31e9bea950c")
cfg, tok, d, c = bytes.fromhex(sys.argv[1][2:]), bytes.fromhex(sys.argv[2][2:]), int(sys.argv[3]).to_bytes(32, "big"), bytes.fromhex(sys.argv[4][2:])
leaf = h(tag, cfg, tok, d, c)
print("0x" + leaf.hex())
zero = b"\0" * 32; node = leaf
for _ in range(32):
    node = h(node, zero); zero = h(zero, zero)
print("0x" + node.hex(), file=sys.stderr)
PY
pcli attest --bridge "$BP" --attestor "$P" --root "$(cat "$RUN/sec/wrong-chain-root.txt")" > "$RUN/sec/wrong-chain-attest.txt" 2>&1 \
  || fail "attest wrong-chain synthetic root"
s_usdc_0=$(supply_of pcli definition --token-program "$TP" --definition "$DEF_USDC")
WCLAIM=(claim --bridge "$BP" --token-program "$TP" --from "$P" --eth-token "$USDC" --denom-index 0 --denom "$D_USDC"
        --secret-file "$RUN/sec/wrong-chain.secret" --cfg-id "$WRONG_CFG" --leaves "$RUN/sec/wrong-chain-leaves.txt" --index 0)
assert_cli_refuses "$RUN/sec/wrong-chain-cli.txt" "claim for another deployment" pcli "${WCLAIM[@]}"
assert_reverts_onchain "$RUN/sec/wrong-chain-chain.txt" pcli --no-precheck --allow-revert "${WCLAIM[@]}"
s_usdc_1=$(supply_of pcli definition --token-program "$TP" --definition "$DEF_USDC")
[ "$s_usdc_0" = "$s_usdc_1" ] || fail "wrong-chain claim changed wrapped USDC supply ($s_usdc_0 -> $s_usdc_1)"

# 10c. Frozen token refused (LEZ per-token mint freeze, unfreeze + recovery, LEZ burn freeze, vault deposit freeze)
newsecret "$RUN/sec/freeze.secret"
FC=$("$CLI" commitment --secret-file "$RUN/sec/freeze.secret" --dest "$P" --eth-token "$USDC" --denom "$D_USDC" --cfg-id "$CFG_ID" | sed -n 1p)
LAST_OUT=$RUN/sec/freeze-dep.json
cast send "$VAULT" "deposit(address,uint32,bytes32)" "$USDC" 0 "$FC" --private-key "$ANVIL3" --rpc-url "$ETH_RPC" --json > "$LAST_OUT" 2>&1 \
  || fail "deposit for freeze test"
FLEAF=$(cast call "$VAULT" "depositLeaf(address,uint256,bytes32)(bytes32)" "$USDC" "$D_USDC" "$FC" --rpc-url "$ETH_RPC")
cp "$R/leaves.txt" "$RUN/sec/freeze-leaves.txt"
echo "$FLEAF" >> "$RUN/sec/freeze-leaves.txt"
FIDX=$(( $(wc -l < "$RUN/sec/freeze-leaves.txt" | tr -d ' ') - 1 ))
FROOT=$(cast call "$VAULT" "depositRoot()(bytes32)" --rpc-url "$ETH_RPC")
pcli attest --bridge "$BP" --attestor "$P" --root "$FROOT" > "$RUN/sec/freeze-attest.txt" 2>&1 || fail "attest freeze root"

LAST_OUT=$RUN/sec/freeze-mint.txt
pcli freeze --bridge "$BP" --by "$P" --eth-token "$USDC" --mint > "$LAST_OUT" 2>&1 || fail "freeze USDC mint"
FCLAIM=(claim --bridge "$BP" --token-program "$TP" --from "$P" --eth-token "$USDC" --denom-index 0 --denom "$D_USDC"
        --secret-file "$RUN/sec/freeze.secret" --cfg-id "$CFG_ID" --leaves "$RUN/sec/freeze-leaves.txt" --index "$FIDX")
assert_cli_refuses "$RUN/sec/frozen-claim-cli.txt" "minting is frozen" pcli "${FCLAIM[@]}"
assert_reverts_onchain "$RUN/sec/frozen-claim-chain.txt" pcli --no-precheck --allow-revert "${FCLAIM[@]}"
s_usdc_2=$(supply_of pcli definition --token-program "$TP" --definition "$DEF_USDC")
[ "$s_usdc_1" = "$s_usdc_2" ] || fail "frozen claim changed wrapped USDC supply"

# Unfreeze minting -> same deposit must now claim cleanly (frozen refusal did not burn the nullifier).
LAST_OUT=$RUN/sec/unfreeze-mint.txt
pcli unfreeze --bridge "$BP" --admin "$P" --eth-token "$USDC" --mint > "$LAST_OUT" 2>&1 || fail "unfreeze USDC mint"
LAST_OUT=$RUN/sec/unfrozen-claim.txt
pcli "${FCLAIM[@]}" > "$LAST_OUT" 2>&1 || fail "claim after unfreeze failed"
s_usdc_3=$(supply_of pcli definition --token-program "$TP" --definition "$DEF_USDC")
[ "$s_usdc_3" = "$((s_usdc_2 + D_USDC))" ] || fail "supply after unfrozen claim: $s_usdc_3, want $((s_usdc_2 + D_USDC))"
note "LEZ mint freeze refused claim; unfreeze allowed the same deposit to claim (supply $s_usdc_2 -> $s_usdc_3)"

# Per-token burn freeze on LEZ: P now holds D_USDC wrapped USDC.
LAST_OUT=$RUN/sec/freeze-burn.txt
pcli freeze --bridge "$BP" --by "$P" --eth-token "$USDC" --burn > "$LAST_OUT" 2>&1 || fail "freeze USDC burn"
FE=$(cast keccak "e2e-ci-frozen-burn-$STAMP")
assert_reverts_onchain "$RUN/sec/frozen-burn-chain.txt" \
  pcli --allow-revert burn --bridge "$BP" --token-program "$TP" --from "$P" --definition "$DEF_USDC" --amount "$D_USDC" --exit "$FE"
s_usdc_4=$(supply_of pcli definition --token-program "$TP" --definition "$DEF_USDC")
[ "$s_usdc_4" = "$s_usdc_3" ] || fail "frozen burn changed wrapped USDC supply"
pcli unfreeze --bridge "$BP" --admin "$P" --eth-token "$USDC" --burn > "$RUN/sec/unfreeze-burn.txt" 2>&1 || fail "unfreeze USDC burn"
note "LEZ per-token burn freeze refused burn (supply unchanged at $s_usdc_4)"

# Ethereum vault per-token deposit freeze: must revert with IsFrozen. Lifting it goes through the
# admin timelock (M4): schedule(Unfreeze), execute refused before adminDelay, then accepted after
# it. The last Ethereum step of the run, so moving anvil's clock forward here delays nothing.
LAST_OUT=$RUN/sec/vault-freeze.txt
cast send "$VAULT" "freeze(address,bool,bool)" "$USDC" true false --private-key "$ANVIL3" --rpc-url "$ETH_RPC" > "$LAST_OUT" 2>&1 || fail "vault freeze USDC"
assert_eth_reverts IsFrozen "$ANVIL3" "$VAULT" "deposit(address,uint32,bytes32)" "$USDC" 0 "$(cast keccak "e2e-ci-vault-frozen-$STAMP")"
UNFREEZE_PARAMS=$(cast abi-encode "f(address,bool,bool)" "$USDC" true false)
ADMIN_DELAY=$(cast call "$VAULT" "adminDelay()(uint64)" --rpc-url "$ETH_RPC" | cut -d' ' -f1)
[ "${ADMIN_DELAY:-0}" -ge 3600 ] || fail "vault adminDelay ${ADMIN_DELAY:-?} below MIN_ADMIN_DELAY (3600)"
LAST_OUT=$RUN/sec/vault-schedule-unfreeze.txt
cast send "$VAULT" "schedule(uint8,bytes)" 0 "$UNFREEZE_PARAMS" --private-key "$ANVIL3" --rpc-url "$ETH_RPC" > "$LAST_OUT" 2>&1 || fail "schedule vault unfreeze"
assert_eth_reverts ActionTooEarly "$ANVIL3" "$VAULT" "execute(uint8,bytes)" 0 "$UNFREEZE_PARAMS"
assert_eth_reverts IsFrozen "$ANVIL3" "$VAULT" "deposit(address,uint32,bytes32)" "$USDC" 0 "$(cast keccak "e2e-ci-vault-frozen2-$STAMP")"
cast rpc evm_increaseTime "$((ADMIN_DELAY + 1))" --rpc-url "$ETH_RPC" >/dev/null || fail "anvil evm_increaseTime"
cast rpc evm_mine --rpc-url "$ETH_RPC" >/dev/null || fail "anvil evm_mine"
LAST_OUT=$RUN/sec/vault-execute-unfreeze.txt
cast send "$VAULT" "execute(uint8,bytes)" 0 "$UNFREEZE_PARAMS" --private-key "$ANVIL3" --rpc-url "$ETH_RPC" > "$LAST_OUT" 2>&1 || fail "execute vault unfreeze after adminDelay"
dc0=$(cast call "$VAULT" "depositCount()(uint64)" --rpc-url "$ETH_RPC" | cut -d' ' -f1)
LAST_OUT=$RUN/sec/vault-deposit-after-unfreeze.txt
cast send "$VAULT" "deposit(address,uint32,bytes32)" "$USDC" 0 "$(cast keccak "e2e-ci-vault-unfrozen-$STAMP")" --private-key "$ANVIL3" --rpc-url "$ETH_RPC" > "$LAST_OUT" 2>&1 \
  || fail "deposit after the timelocked unfreeze"
dc1=$(cast call "$VAULT" "depositCount()(uint64)" --rpc-url "$ETH_RPC" | cut -d' ' -f1)
[ "$dc1" = "$((dc0 + 1))" ] || fail "depositCount after unfreeze: $dc1, want $((dc0 + 1))"
note "vault deposit freeze: IsFrozen; unfreeze only through the timelock (ActionTooEarly before adminDelay $ADMIN_DELAY s, accepted after)"

# 10d. Fixed security regressions (from e2e-security.sh: C1 header mint, H1 re-init, M2 sponsor cap)
pcli wallet auth-transfer send --from "Public/$F" --to "Public/$BP" --amount 50000000 > "$RUN/sec/fund-bp.txt" 2>&1 || fail "fund bridge header"
assert_reverts_onchain "$RUN/sec/c1-header-mint.txt" \
  pcli --allow-revert raw-call --program "$TP" --signer "$BP" \
  --message-hex "$(enc mint "$DEF_USDC" "$BP" 1000000000000)" --also "$DEF_USDC@$TP" --payer "$P"
s_usdc_5=$(supply_of pcli definition --token-program "$TP" --definition "$DEF_USDC")
[ "$s_usdc_5" = "$s_usdc_4" ] || fail "C1 header mint changed supply"
assert_reverts_onchain "$RUN/sec/h1-reinit.txt" \
  pcli --allow-revert raw-call --program "$BP" --signer "$BP" \
  --message-hex "$(enc initialize "$P" "$VAULT" "$EVM_CHAIN_ID" "$LEZ_CHAIN_ID" "$TP" "$P" "$P")" --also "$CONFIG_PDA@$BP" --payer "$P"
assert_reverts_onchain "$RUN/sec/m2-sponsor-cap.txt" \
  pcli --allow-revert set-sponsor --bridge "$BP" --admin "$P" --amount 50000001
note "C1 header mint, H1 re-init, and M2 over-cap sponsor all reverted on chain"
pass

# ===================================================================================== 11
step "Private burn: a private claim into V, a private BurnWithNotice from V; the raw getBlockRange bytes carry E and the config account (what the Bridge app's exit scan reads), never V" "$L_PRIV"
mkdir -p "$RUN/priv"; chmod 700 "$RUN/priv"
LAST_OUT=$RUN/priv/new.out; pcli wallet account new private > "$LAST_OUT" 2>&1 || fail "new private account V"
V=$(idof Private < "$LAST_OUT"); [ -n "$V" ] || fail "no private account V"
LAST_OUT=$RUN/priv/shield.out; pcli shield --from "$F" --to "$V" --amount 200000000 > "$LAST_OUT" 2>&1 || fail "shield native to V"
newsecret "$RUN/priv/deposit.secret"
VC=$("$CLI" commitment --secret-file "$RUN/priv/deposit.secret" --dest "$V" --eth-token "$ETH" --denom "$D_ETH" --cfg-id "$CFG_ID" | sed -n 1p)
grep -qE '^0x[0-9a-f]{64}$' <<<"$VC" || fail "V commitment"
LAST_OUT=$RUN/priv/deposit.json
cast send "$VAULT" "depositETH(uint32,bytes32)" 0 "$VC" --value "$((D_ETH + DF_ETH))" --private-key "$ANVIL0" --rpc-url "$ETH_RPC" --json > "$LAST_OUT" 2>&1 \
  || fail "V deposit"
# The claim rebuilds the vault's leaves itself from Deposit logs up to Ethereum's finalized block (no --leaves):
# mine anvil past the deposit so it is finalized.
DEP_BLOCK=$(cast receipt "$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["transactionHash"])' "$LAST_OUT")" blockNumber --rpc-url "$ETH_RPC")
for _ in $(seq 1 10); do
  FIN=$(cast block finalized -f number --rpc-url "$ETH_RPC" 2>/dev/null || echo 0)
  [ "${FIN:-0}" -ge "$DEP_BLOCK" ] && break
  cast rpc anvil_mine 0x20 --rpc-url "$ETH_RPC" > /dev/null || fail "anvil_mine"
done
[ "${FIN:-0}" -ge "$DEP_BLOCK" ] || fail "anvil finalized block $FIN never reached the deposit block $DEP_BLOCK"
VROOT=$(cast call "$VAULT" "depositRoot()(bytes32)" --rpc-url "$ETH_RPC")
pcli attest --bridge "$BP" --attestor "$P" --root "$VROOT" > "$RUN/priv/attest.txt" 2>&1 || fail "attest V root"
LAST_OUT=$RUN/priv/claim.out
pcli claim --bridge "$BP" --token-program "$TP" --from "$V" --eth-token "$ETH" --denom-index 0 --denom "$D_ETH" \
  --secret-file "$RUN/priv/deposit.secret" --cfg-id "$CFG_ID" --eth-rpc "$ETH_RPC" > "$LAST_OUT" 2>&1 || fail "V private claim"
v_weth=$(pcli balances --token-program "$TP" 2>/dev/null | awk -v v="Private/$V" -v d="$DEF_ETH" '$1 == v && $2 == d {print $3}')
[ "${v_weth:-0}" = "$D_ETH" ] || fail "V private wrapped ETH after claim: ${v_weth:-0}, want $D_ETH"
VR=$(cast keccak "e2e-ci-v-recipient-$STAMP" | cut -c1-42)
newsecret "$RUN/priv/exit.secret"
VE=$("$CLI" exit-commitment --secret-file "$RUN/priv/exit.secret" --eth-dest "$VR" --eth-token "$ETH" --denom "$D_ETH" \
  --max-relay-fee "$XMAX_ETH" --cfg-id "$CFG_ID" | sed -n 1p)
grep -qE '^0x[0-9a-f]{64}$' <<<"$VE" || fail "V exit commitment"
TIP0=$(rpc getLastBlockId '[]' | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["result"])')
LAST_OUT=$RUN/priv/burn.out
pcli burn --bridge "$BP" --token-program "$TP" --from "$V" --definition "$DEF_ETH" --amount "$D_ETH" --exit "$VE" > "$LAST_OUT" 2>&1 \
  || fail "V private burn"
v_weth_after=$(pcli balances --token-program "$TP" 2>/dev/null | awk -v v="Private/$V" -v d="$DEF_ETH" '$1 == v && $2 == d {print $3}')
[ "${v_weth_after:-0}" = 0 ] || fail "V private wrapped ETH after burn: ${v_weth_after:-0}, want 0"
sleep 3
TIP1=$(rpc getLastBlockId '[]' | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["result"])')
LAST_OUT=$RUN/priv/blocks.txt
for a in $(seq "$TIP0" 100 "$TIP1"); do
  b=$(( a + 99 )); [ "$b" -gt "$TIP1" ] && b=$TIP1
  rpc getBlockRange "[$a,$b]" > "$RUN/priv/range-$a.json" || fail "getBlockRange $a..$b"
done
python3 -I - "$CONFIG_PDA" "$VE" "$V" "$RUN"/priv/range-*.json > "$LAST_OUT" 2>&1 <<'EOF' || fail "private burn not found in the raw block bytes"
# The Bridge app's exit scan (modules/lez_bridge/rust-lib/src/lez_blocks.rs) decodes each block (base64 borsh)
# and searches its bytes for the config account and E. Same here, for the blocks the private burn landed in.
import base64, json, sys
A = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
def b58(s):
    n = 0
    for c in s: n = n * 58 + A.index(c)
    return n.to_bytes(32, "big")
cfg, e, v = b58(sys.argv[1]), bytes.fromhex(sys.argv[2][2:]), b58(sys.argv[3])
hits, seen_v, blocks = [], [], 0
for f in sys.argv[4:]:
    r = json.load(open(f)).get("result")
    for blk in (r if isinstance(r, list) else []):
        raw = base64.b64decode(blk) if isinstance(blk, str) else bytes(blk)
        blocks += 1
        if cfg in raw and e in raw: hits.append(len(raw))
        if v in raw: seen_v.append(len(raw))
print(f"blocks read {blocks}; blocks with config account AND E: {len(hits)}; blocks with V's id: {len(seen_v)}")
sys.exit(0 if len(hits) == 1 and not seen_v else 1)
EOF
note "$(cat "$LAST_OUT")"
pass

finish
