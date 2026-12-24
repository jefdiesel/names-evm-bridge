# SPDX-License-Identifier: MIT OR Apache-2.0
# shellcheck shell=bash
#
# Section 6 of deploy/test-deploy.sh (sourced by it when L1SIG_HOST is set; uses its chains, operator and
# helpers): ROUTE=l1sig, the accredited-committee route, end to end on THROWAWAY local chains.
#
# - A fake Logos Blockchain node answers GET /channel/<id> with a THROWAWAY 3-of-4 committee
#   (l1sig-fetch.py synth-committee: keys from one-byte seeds, TEST ONLY) and GET /chain/fork with a test
#   fork digest. deploy.sh preflight reads both; its vault phase prints the L1SigDeploy.s.sol command,
#   which the rehearsal runs itself on an anvil with Sepolia's chain id (anvil's key #0, never in a file),
#   with RISC Zero's Groth16 verifier replaced by MockGroth16Verifier (selector 0xe71e6620; a seal is
#   selector | image id | sha256(journal): dev mode, nothing is proved).
# - deposit, stand-in root, claim, burn; an l1sig update over that batch (executor) with a synth witness
#   signed by 3 of the 4 keys, submitted through the gate, the contest window, finalize; the burn released.
# - windDown on the vault, the LEZ wind-down, a second update (chained from the gate's checkpoint) that
#   fixes finalState, a reclaim of the deposit nobody claimed.
# - refusals: an update straight to the vault, a run with one signer dropped (the gate) and a witness
#   with T-1 signatures (the guest), a witness under another fork digest, finalize inside the window, a
#   repeated reclaim.
#
# Extra inputs: L1SIG_HOST (lez-bridge/outbound-l1sig `l1sig`), L1SIG_WITNESS (lez-bridge/l1sig
# `l1sig-witness`, feature cli), RECLAIM_HOST (lez-bridge/reclaim `reclaim_host`), all of this commit.
: "${L1SIG_HOST:?}" "${L1SIG_WITNESS:?set L1SIG_WITNESS to l1sig-witness (lez-bridge/l1sig, feature cli)}" "${RECLAIM_HOST:?}"
echo; echo "--- 6. ROUTE=l1sig: throwaway 3-of-4 committee, gate in front of the merged vault (dev-mode seals)"
SYN() { python3 -I -B "$REPO/lez-bridge/l1sig/tools/l1sig-fetch.py" "$@"; }  # -B: no __pycache__ under lez-bridge/
L1N_PORT=$((ANVIL_PORT + 4)); LE_PORT=$((ANVIL_PORT + 5)); LRPC=http://127.0.0.1:$LE_PORT
ERA=0x$(python3 -I -c 'import hashlib; print(hashlib.sha256(b"rehearsal L1 fork digest, TEST ONLY").hexdigest())')
ERA2=0x$(python3 -I -c 'import hashlib; print(hashlib.sha256(b"another fork digest, TEST ONLY").hexdigest())')
CH=$(echo "${CHAN#0x}" | tr '[:upper:]' '[:lower:]')
CP0=7777777777777777777777777777777777777777777777777777777777777777
mkdir -p "$W/l1node/channel" "$W/l1node/chain"
SYN synth-committee --seeds 11,12,13,14 --threshold 3 --out "$W/l1node/channel/$CH" > /dev/null || bad "synth-committee"
printf '{"fork_digest":"%s"}\n' "${ERA#0x}" > "$W/l1node/chain/fork"
(cd "$W/l1node" && exec python3 -m http.server "$L1N_PORT" --bind 127.0.0.1) > "$W/l1node.log" 2>&1 < /dev/null &
L1N_PID=$!
anvil --host 127.0.0.1 --port "$LE_PORT" --chain-id 11155111 --silent > "$W/anvil-l1sig.log" 2>&1 < /dev/null &
LE_PID=$!
trap 'cleanup; kill ${SEP_PID:-} ${FWD_PID:-} $L1N_PID $LE_PID 2>/dev/null' EXIT
sleep 3
K0=$("$REPO/lez-bridge/scripts/anvil-dev-key.sh" 0); K2=$("$REPO/lez-bridge/scripts/anvil-dev-key.sh" 2)
ZERO=0x0000000000000000000000000000000000000000
lsend() { cast send "$@" --private-key "$K2" --rpc-url "$LRPC" --json; }
lcall() { cast call "$@" --rpc-url "$LRPC"; }
lower() { tr '[:upper:]' '[:lower:]'; }
tip() { curl -s -X POST "$SEQ/" -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"getLastBlockId","params":[]}' | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["result"])'; }
wait_tip() { for _ in $(seq 1 120); do [ "$(tip)" -ge "$1" ] && return 0; sleep 2; done; return 1; }
warp() { cast rpc evm_increaseTime "$1" --rpc-url "$LRPC" > /dev/null && cast rpc evm_mine --rpc-url "$LRPC" > /dev/null; }
# MockGroth16Verifier's seal for (image id, journal): 0xe71e6620 | id | sha256(journal)
mseal() { python3 -I -c 'import hashlib, sys; print("0xe71e6620" + sys.argv[1][2:] + hashlib.sha256(bytes.fromhex(sys.argv[2][2:])).hexdigest())' "$1" "$2"; }
# a cast send that must revert with custom error $2 ($1 a label)
reverts() {
  local label=$1 err=$2 out sel; shift 2
  sel=$(cast sig "$err" | cut -c3-)
  if out=$(cast send "$@" --private-key "$K2" --rpc-url "$LRPC" 2>&1); then bad "$label went through"; return; fi
  grep -qiE "$sel|${err%%(*}" <<<"$out" && ok "$label: refused ($err)" || { echo "$out" | tail -3; bad "$label: refused for another reason than $err"; }
}

# --- 6a. deploy: preflight reads the committee, the vault is deployed by hand, init checks the gate
sed -e "s|^ETH_NETWORK=.*|ETH_NETWORK=sepolia|" -e "s|^ETH_RPC=.*|ETH_RPC=$LRPC|" -e "s|^ROUTE=.*|ROUTE=l1sig|" \
  -e "s|^RELEASE_DELAY_SECONDS=.*|RELEASE_DELAY_SECONDS=3600|" \
  -e 's/^WRAPPED_USDC_NAME=.*/WRAPPED_USDC_NAME="Wrapped USDC rehearsal l1sig"/' \
  -e 's/^WRAPPED_ETH_NAME=.*/WRAPPED_ETH_NAME="Wrapped ETH rehearsal l1sig"/' "$W/deploy.env" > "$W/l1sig.env"
cat >> "$W/l1sig.env" <<EOF
L1_NODE_URL=http://127.0.0.1:$L1N_PORT
L1SIG_HOST=$L1SIG_HOST
RECLAIM_HOST=$RECLAIM_HOST
EXPECTED_ERA=$ERA
MIN_QUORUM=2
L1_FINALITY_BOUND_SECONDS=3600
CONTEST_WINDOW_SECONDS=25200
MIN_RELEASE_DELAY_SECONDS=3600
CHECKPOINT_MSG=0x$CP0
EOF
LS=$W/state-l1sig
L() { tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --state "$LS" "$@" < /dev/null; }
L1OK=1
L --env "$W/l1sig.env" --send all > "$W/l1sig-all.txt" 2>&1 && ok "l1sig: --send all exits 0" || { tail -20 "$W/l1sig-all.txt"; bad "l1sig: --send all"; L1OK=0; }
grep -q 'l1sig: committee 4 keys, threshold 3' "$W/l1sig-all.txt" && ok "l1sig: preflight read the 3-of-4 committee from the node" || bad "l1sig: no committee line"
grep -q "l1sig: L1 fork digest $ERA" "$W/l1sig-all.txt" && ok "l1sig: preflight read the fork digest (= EXPECTED_ERA)" || bad "l1sig: fork digest"
grep -q 'stopped: Sepolia vault not deployed yet' "$W/l1sig-all.txt" && ok "l1sig: it stops before init without VAULT" || bad "l1sig: did not stop for the vault"
grep -q 'forge script script/L1SigDeploy.s.sol --rpc-url' "$W/l1sig-all.txt" && grep -q "L1SigDeploy.s.sol --sig 'configure()'" "$W/l1sig-all.txt" \
  && ok "l1sig: it prints the L1SigDeploy deploy and configure commands" || bad "l1sig: commands not printed"
# the earlier sections' ids are in this shell: none of them may leak into this deployment
unset BP TP PROGRAM_ID ZONE_ID LEZ_CHAIN_ID G2_START G2_STATE CFG_ID DEF_ETH DEF_USDC VAULT USDC REG_ETH REG_USDC L1SIG_ERA EVM_CHAIN_ID
# shellcheck disable=SC1091
. "$LS/ids.env"
read -r _ CP_ID CP_HASH < <(grep '^tip ' "$LS/genesis.txt" 2>/dev/null | tail -1)
[ -n "${G2_START:-}" ] && [ "${CP_ID:-}" = "$G2_START" ] && ok "l1sig: genesis tip is G2_START $G2_START" || bad "l1sig: genesis tip ${CP_ID:-?} vs G2_START ${G2_START:-?}"
if [ -n "${G2_START:-}" ]; then  # the gate's first checkpoint is the genesis tip: another tip is refused, nothing printed
  { cat "$W/l1sig.env"; echo "CHECKPOINT_TIP_ID=$((G2_START + 1))"; } > "$W/l1sig-wrongtip.env"
  L --env "$W/l1sig-wrongtip.env" --send all > "$W/l1sig-wrongtip.txt" 2>&1 && bad "l1sig: a CHECKPOINT_TIP_ID that is not the genesis tip was accepted" \
    || { grep -q 'is not the G2 genesis tip' "$W/l1sig-wrongtip.txt" && ! grep -q 'L1SigDeploy.s.sol --rpc-url' "$W/l1sig-wrongtip.txt" \
      && ok "l1sig: a CHECKPOINT_TIP_ID other than the genesis tip is refused, no deploy command printed" || { tail -3 "$W/l1sig-wrongtip.txt"; bad "l1sig: wrong-tip refusal"; }; }
fi
UPD=$(sed -n 's/^UPDATE_IMAGE_ID=//p' "$LS/l1sig-ids.txt"); REL=$(sed -n 's/^RELEASE_IMAGE_ID=//p' "$LS/host-ids.txt"); RCL=$(sed -n 's/^RECLAIM_IMAGE_ID=//p' "$LS/reclaim-ids.txt")
MOCK=$(cd "$REPO/vault" && tmo "$FORGE_TIMEOUT" forge create test/mocks/Mocks.sol:MockGroth16Verifier --rpc-url "$LRPC" --private-key "$K0" --broadcast --json \
  --constructor-args 0xe71e6620 2>/dev/null < /dev/null | python3 -I -c 'import json, sys; t = sys.stdin.read(); print(json.loads(t[t.index("{"):])["deployedTo"])')
# The command deploy.sh printed for the owner, run as printed: its NAME=value words (a <placeholder> left in it fails),
# with only the test's swaps: the harness (deployer = anvil #0, its key from the environment) and the mock verifier.
cat > "$W/run-printed.py" <<'PY'
import os, re, shlex, subprocess, sys
text, rpc, timeout = open(sys.argv[1]).read(), sys.argv[2], sys.argv[3]
a = text.index("    cd vault\n") + len("    cd vault\n")
b = text.index("forge script script/L1SigDeploy.s.sol --rpc-url", a)
env, bad = dict(os.environ), []
for w in shlex.split(text[a:b].replace("\\\n", " ")):
    k, _, v = w.partition("=")
    m = re.fullmatch(r"\$\(cat (\S+)\)", v)
    if m:
        v = open(m.group(1)).read()
    if not re.fullmatch(r"[A-Z0-9_]+", k) or "<" in v:
        bad.append(w)
    env[k] = v
if bad:
    sys.exit("the printed command is not complete: " + " ".join(bad))
print("printed command: " + " ".join(sorted(k for k in env if k not in os.environ)), flush=True)
sys.exit(subprocess.call(["forge", "script", "test/L1SigDeployScript.t.sol:L1SigDeployHarness", "--rpc-url", rpc, "--broadcast",
                          "--non-interactive", "--timeout", "120"], env=env, stdin=subprocess.DEVNULL, timeout=int(timeout)))
PY
if [ "$L1OK" = 1 ] && [ -n "$MOCK" ]; then
  (cd "$REPO/vault" && SEPOLIA_PK=$K0 RISC0_VERIFIER=$MOCK tmo "$FORGE_TIMEOUT" python3 -I "$W/run-printed.py" "$W/l1sig-all.txt" "$LRPC" "$FORGE_TIMEOUT" \
    < /dev/null) > "$W/l1sig-vault.txt" 2>&1 && ok "l1sig: the printed L1SigDeploy.s.sol command deployed the gate and the vault" || { tail -15 "$W/l1sig-vault.txt"; bad "l1sig: L1SigDeploy"; }
else
  bad "l1sig: no deploy (--send all failed or no mock verifier: ${MOCK:-none})"
fi
LV=$(sed -n 's/.*VAULT=\(0x[0-9a-fA-F]*\).*/\1/p' "$W/l1sig-vault.txt" | sed -n 1p)
LU=$(sed -n 's/.*USDC=\(0x[0-9a-fA-F]*\).*/\1/p' "$W/l1sig-vault.txt" | sed -n 1p)
GATE=$(sed -n 's/.*GATE=\(0x[0-9a-fA-F]*\).*/\1/p' "$W/l1sig-vault.txt" | sed -n 1p)
if [ -z "$LV" ] || [ -z "$GATE" ]; then
  bad "l1sig: no vault or gate address: the rest of section 6 did not run"
else
(cd "$REPO/vault" && SEPOLIA_PK=$K0 VAULT=$LV USDC=$LU RELEASE_DELAY_SECONDS=3600 tmo "$FORGE_TIMEOUT" forge script test/L1SigDeployScript.t.sol:L1SigDeployHarness \
  --sig 'configure()' --rpc-url "$LRPC" --broadcast --non-interactive --timeout 120 < /dev/null) > "$W/l1sig-configure.txt" 2>&1 \
  && ok "l1sig: configure() (SepoliaV4's denominations, caps, relay menus; 1 h release delay)" || { tail -10 "$W/l1sig-configure.txt"; bad "l1sig: configure"; }
{ cat "$W/l1sig.env"; echo "VAULT=$LV"; echo "USDC=$LU"; } > "$W/l1sig-right.env"
L --env "$W/l1sig-right.env" --send init > "$W/l1sig-init.txt" 2>&1 && ok "l1sig: --send init with the hand-set VAULT" || { tail -20 "$W/l1sig-init.txt"; bad "l1sig: --send init"; L1OK=0; }
grep -q "gate .*: bound to the vault, same image ids" "$W/l1sig-init.txt" && ok "l1sig: init checked the gate (binding, image ids, era, committee) before sending" || bad "l1sig: gate checks in init"
grep -q 'bridge cfg_id = vault cfgId' "$W/l1sig-init.txt" && ok "l1sig: bridge cfg_id equals the vault's" || bad "l1sig: cfg_id"
L --env "$W/l1sig-right.env" check > "$W/l1sig-check.txt" 2>&1 && ok "l1sig: check" || { tail -10 "$W/l1sig-check.txt"; bad "l1sig: check"; }
# shellcheck disable=SC1091
. "$LS/ids.env"
# check-versions --onchain on this deployment (after init: ids.env has CFG_ID), as VERSIONS.toml's v8 is shaped: the checker's selectors and decoding,
# and the gate <-> vault bindings, read from real bytecode. v8's addresses, LEZ ids and image ids are replaced by this
# rehearsal's (its hosts may be native builds); the verifier is the mock, declared with a kind the checker does not
# read (no VERSION or SELECTOR on it). Only the lines about v8's vault and gate count here.
AUX=$(sed -n 's/^AUX_IMAGE_ID=//p' "$LS/l1sig-ids.txt")
if V8_LV=$LV V8_GATE=$GATE V8_MOCK=$MOCK V8_UPD=$UPD V8_AUX=$AUX V8_REL=$REL V8_RCL=$RCL V8_P=${PROGRAM_ID:-} V8_C=${LEZ_CHAIN_ID:-} \
  V8_G=${G2_STATE:-} V8_CFG=${CFG_ID:-} V8_MINQ=$(sed -n 's/^MIN_QUORUM=//p' "$W/l1sig.env") \
  V8_BOUND=$(sed -n 's/^L1_FINALITY_BOUND_SECONDS=//p' "$W/l1sig.env") V8_WIN=$(sed -n 's/^CONTEST_WINDOW_SECONDS=//p' "$W/l1sig.env") \
  python3 -I - "$REPO/VERSIONS.toml" "$W/versions-v8.toml" <<'PY'
import os, re, sys
src, out = sys.argv[1:3]
e = {k[3:]: v for k, v in os.environ.items() if k.startswith("V8_")}
missing = [k for k, v in e.items() if not v]
if missing:
    sys.exit("missing: " + " ".join(missing))
s = open(src).read()
a = s.index("[deployments.v8]\n")
b = s.index("\n[deployments.v8.roles.", a)
parts = re.split(r"(?m)^(?=\[)", s[a:b])
def put(sec, key, v):
    w = v if v.isdigit() else f'"{v}"'
    sec, n = re.subn(r'(?m)^(' + re.escape(key) + r' = \{ v = )(?:"[^"]*"|\d+)', lambda m: m.group(1) + w, sec)
    if n != 1:
        sys.exit(f"{key}: {n} matches")
    return sec
fix = {
    "[deployments.v8]\n": [("vault", e["LV"]), ("update_image", e["UPD"]), ("release_image", e["REL"]), ("reclaim_image", e["RCL"]), ("genesis_g2_state", e["G"])],
    "[deployments.v8.verifier]\n": [("address", e["MOCK"])],
    "[deployments.v8.gate]\n": [("address", e["GATE"]), ("aux_image", e["AUX"]), ("channel_id", e["C"]),
                                 ("min_quorum", e["MINQ"]), ("l1_finality_bound", e["BOUND"]), ("contest_window", e["WIN"])],
}
done = []
for i, sec in enumerate(parts):
    for head, kv in fix.items():
        if sec.startswith(head):
            for k, v in kv:
                sec = put(sec, k, v)
            if head == "[deployments.v8]\n":
                sec = sec.replace("\nvault = {", f'\ncfg_id = {{ v = "{e["CFG"]}", src = "rehearsal" }}\nprogram_id = {{ v = "{e["P"]}", src = "rehearsal" }}\nvault = {{', 1)
            if head == "[deployments.v8.verifier]\n":
                sec = sec.replace('kind = "risc0-groth16"', 'kind = "rehearsal-mock"', 1)
            done.append(head)
            parts[i] = sec
if len(done) != 3:
    sys.exit(f"v8 sections found: {done}")
open(out, "w").write(s[:a] + "".join(parts) + s[b:])
PY
then
  node "$REPO/scripts/check-versions.mjs" --versions "$W/versions-v8.toml" --deployment v8 --onchain --verbose --rpc "$LRPC" > "$W/l1sig-check-versions.txt" 2>&1
  if grep -q '^OK .*v8: vault .* pins the declared image ids, cfgId, programId and gate' "$W/l1sig-check-versions.txt" \
    && grep -q '^OK .*v8: L1SigGate .* bound to vault.*MIN_QUORUM 2, L1_FINALITY_BOUND 3600 s, CONTEST_WINDOW 25200 s' "$W/l1sig-check-versions.txt" \
    && ! grep -E '^FAIL' "$W/l1sig-check-versions.txt" | grep -q 'v8:'; then
    ok "l1sig: check-versions --onchain reads the deployed gate and vault as v8 declares them (selectors, ids, channel, cfgId, adminDelay, KIND, quorum floor and windows)"
  else
    grep -E '^(FAIL|OK) .*v8' "$W/l1sig-check-versions.txt" | tail -6; bad "l1sig: check-versions --onchain on the deployed gate and vault"
  fi
else
  bad "l1sig: could not write the v8-shaped VERSIONS for check-versions"
fi
fi
if [ "$L1OK" != 1 ] || [ -z "${CFG_ID:-}" ] || [ -z "${DEF_ETH:-}" ]; then
  bad "l1sig: the deployment is not complete: the rest of section 6 did not run"
else

# --- 6b. two deposits (one to claim, one never claimed: reclaimed after the wind-down), claim, burn
UW2=$W/wallet-u2; mkdir -p "$UW2"; chmod 700 "$UW2"
# (deposit-request scans the vault before it picks the next key index: it needs the Ethereum RPC)
u2() { LEE_WALLET_HOME_DIR=$UW2 LEZ_BRIDGE_SEQUENCER=$SEQ LEZ_BRIDGE_ETH_RPC=$LRPC "$CLI" "$@"; }
u2 wallet check-health > "$W/u2-first.txt" 2>&1
u2 wallet account new public > "$W/u2-new.txt" 2>&1
U2=$(grep -oE 'Public/[1-9A-HJ-NP-Za-km-z]{32,44}' "$W/u2-new.txt" | sed -n 1p | cut -d/ -f2)
U2PK=$(sed -n -e 's/^With initial key \([0-9a-fA-F]\{66\}\).*/\1/p' "$W/u2-new.txt" | sed -n 1p)
op wallet auth-transfer send --from "Public/$OP" --to-initial-key "$U2PK" --amount 50000000 > "$W/u2-fund.txt" 2>&1 || { tail -5 "$W/u2-fund.txt"; bad "l1sig: fund U2"; }
D_ETH=10000000000000000
( umask 077; echo "0x$(openssl rand -hex 32)" > "$W/u2.secret" )
C1=$("$CLI" commitment --secret-file "$W/u2.secret" --dest "$U2" --eth-token $ZERO --denom $D_ETH --cfg-id "$CFG_ID" | sed -n 1p)
u2 deposit-request --bridge "$BP" --from "$U2" --eth-token $ZERO --denom-index 0 > "$W/u2-request.txt" 2>&1 || { tail -5 "$W/u2-request.txt"; bad "l1sig: deposit-request"; }
C2=$(sed -n 's/^COMMITMENT=//p' "$W/u2-request.txt"); KI=$(sed -n 's/^KEY_INDEX=//p' "$W/u2-request.txt")
lsend "$LV" 'depositETH(uint32,bytes32)' 0 "$C1" --value $D_ETH > "$W/l1sig-dep1.json" 2>&1 && ok "l1sig: deposit 1 (0.01 ETH, zero deposit fee)" || { tail -3 "$W/l1sig-dep1.json"; bad "l1sig: deposit 1"; }
lsend "$LV" 'depositETH(uint32,bytes32)' 0 "$C2" --value $D_ETH > "$W/l1sig-dep2.json" 2>&1 && ok "l1sig: deposit 2 (seed-derived, key index ${KI:-?}; never claimed)" || { tail -3 "$W/l1sig-dep2.json"; bad "l1sig: deposit 2"; }
for c in "$C1" "$C2"; do lcall "$LV" 'depositLeaf(address,uint256,bytes32)(bytes32)' $ZERO $D_ETH "$c"; done > "$W/l1sig-leaves.txt"
op attest --bridge "$BP" --attestor "$OP" --root "$(lcall "$LV" 'depositRoot()(bytes32)')" > "$W/l1sig-attest.txt" 2>&1 && ok "l1sig: stand-in root attested" || { tail -5 "$W/l1sig-attest.txt"; bad "l1sig: attest"; }
u2 claim --bridge "$BP" --token-program "$TP" --from "$U2" --eth-token $ZERO --denom-index 0 --denom $D_ETH \
  --secret-file "$W/u2.secret" --cfg-id "$CFG_ID" --leaves "$W/l1sig-leaves.txt" --index 0 > "$W/l1sig-claim.txt" 2>&1 && ok "l1sig: claim deposit 1" || { grep -v '^Transaction data' "$W/l1sig-claim.txt" | tail -6; bad "l1sig: claim"; }
XS=$(cast keccak rehearsal-l1sig-exit); DEST=0x000000000000000000000000000000000000bEEF
E=$("$CLI" exit-commitment --secret "$XS" --eth-dest $DEST --eth-token $ZERO --denom $D_ETH --max-relay-fee 0 --cfg-id "$CFG_ID" | sed -n 1p)
u2 burn --bridge "$BP" --token-program "$TP" --from "$U2" --definition "$DEF_ETH" --amount $D_ETH --exit "$E" > "$W/l1sig-burn.txt" 2>&1 && ok "l1sig: burn" || { grep -v '^Transaction data' "$W/l1sig-burn.txt" | tail -6; bad "l1sig: burn"; }

# --- 6c. update 1 through the gate: blocks G2_START+1..N1, witness signed by 3 of the 4 keys at N1..N1+2
BLK=$W/l1blocks; mkdir -p "$BLK"; cp "$LS/blocks/"block-*.bin "$BLK/" 2>/dev/null
seeds() { local s="" i; for i in $(seq "$1" "$2"); do s="$s${s:+,}$((11 + i % 4))"; done; echo "$s"; }
# witness: $1 out, $2 from, $3 anchor, $4 parent, $5 sign-at (positions), $6 era
synth() {
  SYN synth --blocks-dir "$BLK" --from "$2" --to "$(($3 + 2))" --anchor "$3" --seeds "$(seeds "$2" $(($3 + 2)))" --committee-seeds 11,12,13,14 \
    --sign-at "$5" --threshold 3 --era "${6#0x}" --channel "$CH" --parent "${4#0x}" --posts-out "$1.posts.json" --out "$1.json" > /dev/null \
    && "$L1SIG_WITNESS" borsh "$1.json" "$1.bin" > /dev/null
}
N1=$(tip); wait_tip $((N1 + 3)) || bad "l1sig: LEZ did not reach $((N1 + 3))"
BB=$(sed -nE 's/.*(applied|included) in block ([0-9]+).*/\2/p' "$W/l1sig-burn.txt" | tail -1)
[ -n "$BB" ] && [ "$BB" -le "$N1" ] && ok "l1sig: update 1 (to $N1) covers the burn (block $BB)" || bad "l1sig: burn block ${BB:-?} not under $N1"
"$HOST" scan --rpc "$SEQ" --dir "$BLK" --from $((G2_START + 1)) --to $((N1 + 3)) > "$W/l1sig-scan1.txt" 2>&1 || { tail -3 "$W/l1sig-scan1.txt"; bad "l1sig: scan 1"; }
A1=$((N1 - G2_START - 1))
synth "$W/w1" $((G2_START + 1)) "$N1" "$CP0" "$A1,$((A1 + 1)),$((A1 + 2))" "$ERA" && ok "l1sig: synth witness for LEZ $((G2_START + 1))..$((N1 + 2)), anchor $N1, 3 signers" || bad "l1sig: synth w1"
synth "$W/w1-t2" $((G2_START + 1)) "$N1" "$CP0" "$A1,$((A1 + 1))" "$ERA" || bad "l1sig: synth w1-t2"
synth "$W/w1-era" $((G2_START + 1)) "$N1" "$CP0" "$A1,$((A1 + 1)),$((A1 + 2))" "$ERA2" || bad "l1sig: synth w1-era"
"$L1SIG_HOST" update --state "$LS/state0.bin" --dir "$BLK" --to "$N1" --witness "$W/w1-t2.bin" --expect-refusal > "$W/l1sig-u1-t2.txt" 2>&1 \
  && grep -q REFUSED "$W/l1sig-u1-t2.txt" && ok "l1sig: the update guest refuses a witness with T-1 = 2 signers" || { tail -3 "$W/l1sig-u1-t2.txt"; bad "l1sig: T-1 witness not refused"; }
"$L1SIG_HOST" update --state "$LS/state0.bin" --dir "$BLK" --to "$N1" --witness "$W/w1.bin" --out "$W/u1" > "$W/l1sig-u1.txt" 2>&1 \
  && ok "l1sig: update guest over LEZ $((G2_START + 1))..$N1 (executor): $(grep -o 'l1sig update guest: [0-9]* user cycles ([0-9]* segments)' "$W/l1sig-u1.txt")" || { tail -5 "$W/l1sig-u1.txt"; bad "l1sig: update 1 guest"; }
"$L1SIG_HOST" update --state "$LS/state0.bin" --dir "$BLK" --to "$N1" --witness "$W/w1-era.bin" --out "$W/u1-era" > "$W/l1sig-u1-era.txt" 2>&1 || { tail -3 "$W/l1sig-u1-era.txt"; bad "l1sig: update 1 under the other digest"; }
"$HOST" update --failsafe --no-exec --rpc "$SEQ" --dir "$BLK" --state "$LS/state0.bin" --to "$N1" --out "$W/u1h" > "$W/l1sig-u1h.txt" 2>&1 || { tail -5 "$W/l1sig-u1h.txt"; bad "l1sig: host update 1"; }
[ "$(lower < "$W/u1h/journal.hex")" = "$(lower < "$W/u1/vault-journal.hex")" ] && ok "l1sig: the guest's vault journal = outbound_host's V2 journal" || bad "l1sig: vault journals differ"
J1=$(cat "$W/u1/journal.hex"); VJ1=$(cat "$W/u1/vault-journal.hex"); RUN1=$(cat "$W/u1/run.txt")
NEW1=0x$(python3 -I -c 'import sys; print(sys.argv[1][2:][192:256])' "$VJ1")
# deploy/l1sig-watch.py against the live gate (RUNBOOK §7 step 7): update 1's posts as a collect would write them, with
# the gate's start parent post and a `read` record of the whole (synthetic) L1 window; then two REAL signed duplicate
# posts made with the synth's own post builder (a second committee key at the start parent: a fork; the counted
# signer again at a counted position, over another LEZ block: a double post), each through the watcher's evidence file, the aux guest
# (executor) and the gate's contest, inside an anvil snapshot that is reverted afterwards.
TW=$(python3 -I -B - "$W/w1.json" "$W/w1.posts.json" "$BLK" "$REPO/lez-bridge/l1sig/tools" "$CH" "$ERA" "$W/w1-collect.json" "$W/u1/run.txt" "$CP0" <<'PY'
import importlib.util, json, os, re, sys, time
w, rows, blk, tools, ch, era, out, run_txt, cp0 = sys.argv[1:10]
sys.dont_write_bytecode = True
sys.path.insert(0, tools)
import l1sig_ref as R  # noqa: E402
spec = importlib.util.spec_from_file_location("l1sig_fetch", os.path.join(tools, "l1sig-fetch.py"))
F = importlib.util.module_from_spec(spec)
spec.loader.exec_module(F)
W, rows = json.load(open(w)), json.load(open(rows))["posts"]
eb, chb = bytes.fromhex(era[2:] if era.startswith("0x") else era), bytes.fromhex(ch)
blockbytes = lambda i: open(os.path.join(blk, f"block-{i}.bin"), "rb").read()
posts = []
for i, (p, r) in enumerate(zip(W["posts"], rows)):
    lez = R.lez_block(blockbytes(r["lez_block_id"]))
    posts.append({"lez_block_id": r["lez_block_id"], "lez_prev_hash": lez[1].hex(), "lez_block_hash": lez[2].hex(),
                  "lez_hash_ok": bool(lez[3]), "l1_slot": 1000 + i, "l1_final_when_read": True, "tx": p["tx"],
                  "signature": p["sig"] or "", "signer": R.ed25519_public(bytes([r["seed"]]) * 32).hex(),
                  "parent": r["parent"], "msg_id": r["msg_id"]})
start = {"lez_block_id": rows[0]["lez_block_id"] - 1, "lez_block_hash": "", "l1_slot": 999, "l1_final_when_read": True,
         "tx": "", "signature": "", "signer": W["committee"]["keys"][0], "parent": "00" * 32, "msg_id": cp0}
tip = 1000 + len(posts) + 5
doc = {"what": "SYNTHETIC: TEST ONLY (rehearsal update 1)", "channel": ch, "era": eb.hex(), "committee": W["committee"],
       "posts": [start] + posts, "read": {"recent": "all", "tip_slot": tip, "lib_slot": tip, "blocks": len(posts) + 6,
                "at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "final": [[990, tip]]}}
json.dump(doc, open(out, "w"))
run = [(int(e), m[2:].lower()) for e, m in re.findall(r"\((\d+),(0x[0-9a-fA-F]{64})\)", open(run_txt).read())]
assert [m for _, m in run] == [r["msg_id"] for r in rows[:len(run)]], "run.txt and the synth posts differ"


def twin(i, seed, name, payload_block):
    r = rows[i]
    tx, sig, mid = F._post(eb, chb, blockbytes(payload_block), bytes.fromhex(r["parent"]), bytes([seed]) * 32)
    assert mid.hex() != r["msg_id"], "the twin is the run post itself"

    key = R.ed25519_public(bytes([seed]) * 32).hex()
    t = dict(posts[i], msg_id=mid.hex(), signer=key, tx=tx.hex(), signature=sig.hex(), l1_slot=tip - 1)
    json.dump(dict(doc, posts=doc["posts"] + [t]), open(out.replace(".json", f"-{name}.json"), "w"))
    print(name, i, key, "0x" + ((4).to_bytes(32, "big") + chb + bytes.fromhex(key) + bytes.fromhex(r["parent"]) + mid).hex())


twin(0, next(s for s in (11, 12, 13, 14) if s != rows[0]["seed"]), "fork", rows[0]["lez_block_id"])
k = next(i for i, (e, _) in enumerate(run) if e & (1 << 16))
twin(k, rows[k]["seed"], "double", rows[k + 1]["lez_block_id"])  # the same key and parent, another block: a double post
PY
) || bad "l1sig: watch inputs"
# the update prep (deploy/l1sig-updater.py, RUNBOOK §7 steps 1-4) on the live gate before submit 1: the real prep tool,
# witness check, scan, guest (executor) and host, from the genesis state file; its journal must continue the vault
python3 -I -B - "$W/w1-collect.json" "$W/w1-prep.json" <<'PY'
import json, sys
# the synthetic collect names the committee as a witness does (threshold, config_id); a real collect has
# configuration_threshold and config_tip, which the prep reads
d = json.load(open(sys.argv[1])); c = d["committee"]; c.setdefault("configuration_threshold", c.get("threshold"))
c.setdefault("config_tip", c.get("config_id"))
json.dump(d, open(sys.argv[2], "w"))
PY
UPLIB=$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["read"]["lib_slot"])' "$W/w1-prep.json")
python3 -I -B "$REPO/deploy/l1sig-updater.py" set-genesis --dir "$W/updater" --tip "$G2_START" --state "$LS/state0.bin" --blocks "$LS/blocks" > /dev/null
python3 -I -B "$REPO/deploy/l1sig-updater.py" prep --dir "$W/updater" --rpc "$LRPC" --gate "$GATE" --lez "$SEQ" --host "$HOST" \
  --l1sig "$L1SIG_HOST" --witness-bin "$L1SIG_WITNESS" --posts "$W/w1-prep.json" --lib "$UPLIB" > "$W/l1sig-updater1.txt" 2>&1; rc=$?
UR=$(ls -d "$W/updater/ready/"* 2>/dev/null | tail -1)
[ $rc = 1 ] && grep -q "^warn: the update to LEZ [0-9]* (from $((G2_START + 1)), [0-9]* posts) is ready to prove" "$W/l1sig-updater1.txt" \
  && [ -s "$UR/journal.hex" ] && [ -s "$UR/vault-journal.hex" ] && [ -s "$UR/next-state.bin" ] && grep -q "colab-prove.sh update" "$UR/NEXT.txt" \
  && ok "l1sig: l1sig-updater.py prep on the live gate: $(sed -n 's/^warn: \(the update to LEZ [0-9]*\).*/\1/p' "$W/l1sig-updater1.txt") ready to prove (real prep, guest and host; journals equal; prevState = the vault's g2State())" \
  || { tail -4 "$W/l1sig-updater1.txt"; ls "$W/updater/prep/"*/ 2>/dev/null | head; bad "l1sig: updater prep"; }
# ... and its package through the gate, inside an anvil snapshot reverted afterwards: submit (mock seal), the
# window, finalize; the checkpoint moves to its anchor, and the next prep starts there from the kept state file
UN=$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["anchor"])' "$UR/pick.json" 2>/dev/null)
UJ=$(cat "$UR/journal.hex" 2>/dev/null); UVJ=$(cat "$UR/vault-journal.hex" 2>/dev/null); URUN=$(cat "$UR/run.txt" 2>/dev/null)
T0=$(cast block latest -f timestamp --rpc-url "$LRPC")
SNAPU=$(cast rpc evm_snapshot --rpc-url "$LRPC" | tr -d '"')
lsend "$GATE" 'submit(bytes,bytes,(uint256,bytes32)[])' "$UJ" "$(mseal "$UPD" "$UJ")" "$URUN" > "$W/l1sig-usubmit.json" 2>&1 \
  && [ "$(lcall "$GATE" 'pending()((bytes32,bytes32,bytes32,bytes32,bytes32,uint64,uint64,uint64,uint64,bytes32,bytes32,bytes32,bytes32,bool))' | tr -d '()' | cut -d, -f7 | tr -d ' ')" = "$UN" ] \
  && warp 25201 && lsend "$GATE" 'finalize(bytes)' "$UVJ" > "$W/l1sig-ufinal.json" 2>&1 \
  && [ "$(lcall "$GATE" 'checkpointTipId()(uint64)' | cut -d' ' -f1)" = "$UN" ] \
  && [ "$(lcall "$LV" 'g2State()(bytes32)' | lower)" = "0x$(python3 -I -c 'import sys; print(sys.argv[1][2:][192:256])' "$UVJ")" ] \
  && ok "l1sig: the updater's package through the gate: submit (mock seal), finalize after the window; checkpoint LEZ $UN, the vault's g2State its newState" \
  || { tail -3 "$W/l1sig-usubmit.json" "$W/l1sig-ufinal.json" 2>/dev/null; bad "l1sig: the updater's package through the gate"; }
python3 -I -B "$REPO/deploy/l1sig-updater.py" prep --dir "$W/updater" --rpc "$LRPC" --gate "$GATE" --lez "$SEQ" --host "$HOST" \
  --l1sig "$L1SIG_HOST" --witness-bin "$L1SIG_WITNESS" --posts "$W/w1-prep.json" --lib "$UPLIB" > "$W/l1sig-updater2.txt" 2>&1; rc=$?
UP2=$(ls -d "$W/updater/prep/"* | tail -1)
[ $rc = 0 ] && grep -q "^ok: no update to prepare yet" "$W/l1sig-updater2.txt" && grep -q -- "--from $((UN + 1)) " "$UP2/prep.log" \
  && grep -q "wait for the LIB" "$UP2/prep.log" && [ -f "$W/updater/states/$UN.bin" ] \
  && ok "l1sig: the next prep starts at the new checkpoint (from LEZ $((UN + 1)), state file states/$UN.bin kept) and waits for final signers" \
  || { tail -3 "$W/l1sig-updater2.txt" "$UP2/prep.log"; bad "l1sig: the updater's next prep"; }
cast rpc evm_revert "$SNAPU" --rpc-url "$LRPC" > /dev/null
[ "$(lcall "$GATE" 'checkpointTipId()(uint64)' | cut -d' ' -f1)" = "$G2_START" ] && [ "$(cast block latest -f timestamp --rpc-url "$LRPC")" -lt $((T0 + 25201)) ] \
  || bad "l1sig: snapshot not reverted after the updater's package (checkpoint or time)"
reverts "l1sig: an update straight to the vault" 'UpdateNotThroughGate()' "$LV" 'update(bytes,bytes)' "$VJ1" "$(mseal "$UPD" "$VJ1")"
JT=$(python3 -I -c '
import sys
j = bytearray(bytes.fromhex(sys.argv[1][2:])); o = len(j) - 608 + 96
b = int.from_bytes(j[o:o + 32], "big"); drop = b & -b; j[o:o + 32] = (b & ~drop).to_bytes(32, "big")
e = o - 96 + 480; le = int.from_bytes(j[e:e + 32], "big"); j[e:e + 32] = (le & ~drop).to_bytes(32, "big")  # lastEraSigners
print("0x" + j.hex())' "$J1")
reverts "l1sig: submit with one signer dropped from the run (2 of 3)" 'BadSignerBitmap()' "$GATE" 'submit(bytes,bytes,(uint256,bytes32)[])' "$JT" "$(mseal "$UPD" "$JT")" "$RUN1"
JE=$(cat "$W/u1-era/journal.hex" 2>/dev/null)
[ -n "$JE" ] && reverts "l1sig: submit of a run signed under another fork digest" 'WrongEra()' "$GATE" 'submit(bytes,bytes,(uint256,bytes32)[])' "$JE" "$(mseal "$UPD" "$JE")" "$(cat "$W/u1-era/run.txt")"
lsend "$GATE" 'submit(bytes,bytes,(uint256,bytes32)[])' "$J1" "$(mseal "$UPD" "$J1")" "$RUN1" > "$W/l1sig-submit1.json" 2>&1 \
  && ok "l1sig: submit update 1 (gas $(python3 -I -c 'import json, sys; print(int(json.load(open(sys.argv[1]))["gasUsed"], 16))' "$W/l1sig-submit1.json"))" || { tail -3 "$W/l1sig-submit1.json"; bad "l1sig: submit 1"; }
python3 -I -B "$REPO/deploy/l1sig-watch.py" --rpc "$LRPC" --gate "$GATE" --posts "$W/w1-collect.json" --out "$W/watch1" > "$W/l1sig-watch1.txt" 2>&1 \
  && grep -q "^OK: pending update to LEZ $N1 " "$W/l1sig-watch1.txt" && grep -q "every block above the LIB" "$W/l1sig-watch1.txt" \
  && ok "l1sig: l1sig-watch.py on the live gate: OK, pending update to LEZ $N1, its run matches the posts, the read covers the window" || { tail -5 "$W/l1sig-watch1.txt"; bad "l1sig: watch 1"; }
# the timer's tick (deploy/l1sig-watchd.py) on the same live gate: its own reads (checkpointTipId, halted) and the levels
CT0=$(lcall "$GATE" 'checkpointTipId()(uint64)' | cut -d' ' -f1)
python3 -I -B "$REPO/deploy/l1sig-watchd.py" tick --dir "$W/watchd" --rpc "$LRPC" --gate "$GATE" --posts "$W/w1-collect.json" > "$W/l1sig-watchd1.txt" 2>&1; rc=$?
[ $rc = 0 ] && grep -q "^ok: OK: pending update to LEZ $N1 " "$W/l1sig-watchd1.txt" && [ "$(cat "$W/watchd/alarm")" = ok ] \
  && python3 -I -c 'import json, sys; s = json.load(open(sys.argv[1])); assert s["pending_block"] == int(sys.argv[2]) and s["checkpoint_tip"] == int(sys.argv[3]) and s["check_exit"] == 0, s' \
       "$W/watchd/status.json" "$N1" "$CT0" \
  && ok "l1sig: l1sig-watchd.py tick on the live gate: ok, pending LEZ $N1, checkpoint tip $CT0 read from the gate" || { tail -4 "$W/l1sig-watchd1.txt"; bad "l1sig: watchd tick 1"; }
python3 -I -B "$REPO/deploy/l1sig-watchd.py" tick --dir "$W/watchd-fork" --rpc "$LRPC" --gate "$GATE" --posts "$W/w1-collect-fork.json" > "$W/l1sig-watchd-fork.txt" 2>&1; rc=$?
[ $rc = 2 ] && grep -q "^page: ALARM: pending update to LEZ $N1 " "$W/l1sig-watchd-fork.txt" && [ "$(cat "$W/watchd-fork/alarm")" = page ] \
  && ls "$W/watchd-fork"/runs/*/*/evidence-*.json > /dev/null 2>&1 \
  && ok "l1sig: l1sig-watchd.py tick with the signed fork post: page, evidence written" || { tail -4 "$W/l1sig-watchd-fork.txt"; bad "l1sig: watchd tick on the fork"; }
python3 -I -B - "$W/w1-collect.json" "$W/w1-collect-nolib.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1])); d["read"] = {"final": d["read"]["final"]}; json.dump(d, open(sys.argv[2], "w"))
PY
python3 -I -B "$REPO/deploy/l1sig-watch.py" --rpc "$LRPC" --gate "$GATE" --posts "$W/w1-collect-nolib.json" --out "$W/watch1n" > "$W/l1sig-watch1n.txt" 2>&1
[ $? = 3 ] && grep -q "no read of the blocks above the LIB" "$W/l1sig-watch1n.txt" \
  && ok "l1sig: l1sig-watch.py: posts without a read above the LIB are INCOMPLETE, not OK" || { tail -4 "$W/l1sig-watch1n.txt"; bad "l1sig: watch without the LIB read"; }
while read -r name at key want; do
  [ -n "$name" ] || continue
  python3 -I -B "$REPO/deploy/l1sig-watch.py" --rpc "$LRPC" --gate "$GATE" --posts "$W/w1-collect-$name.json" --out "$W/watch1-$name" > "$W/l1sig-watch1-$name.txt" 2>&1; rc=$?
  ev=$(ls "$W/watch1-$name"/evidence-"$at"-*.json 2>/dev/null | sed -n '1,1p')
  [ $rc = 1 ] && [ -n "$ev" ] && grep -q "ALARM at run position $at" "$W/l1sig-watch1-$name.txt" \
    && ok "l1sig: watch: a signed $name post at run position $at is an ALARM, evidence written" || { tail -4 "$W/l1sig-watch1-$name.txt"; bad "l1sig: watch $name"; continue; }
  JX=$("$L1SIG_WITNESS" borsh "$ev" "$ev.bin" > /dev/null && "$L1SIG_HOST" aux --input "$ev.bin" 2> /dev/null | sed -n 's/^JOURNAL=//p')
  [ "$(echo "$JX" | lower)" = "$want" ] && ok "l1sig: the aux guest (executor) takes the $name evidence: journal = abi.encode(4, channel, key, parent, msgId)" || { bad "l1sig: aux journal of the $name evidence"; continue; }
  SNAP=$(cast rpc evm_snapshot --rpc-url "$LRPC" | tr -d '"')
  lsend "$GATE" 'contest(bytes,bytes,(uint256,bytes32)[],uint256)' "$JX" "$(mseal "$AUX" "$JX")" "$RUN1" "$at" > "$W/l1sig-contest-$name.json" 2>&1
  case $name in
    fork) T=0x2444e9eebc8c34c571cbb48d590cec835952ffee102dc7ec2f247e2eacebcae9; what="opens a dispute (DisputeOpened)" ;;
    double) T=0xc27b7b3a93c1a3917f02a2b6acce52afc1c76bc76567bb3c0c2adbadcbc46a03; what="ejects the key and cancels the update (Equivocation, cancelled)" ;;
  esac
  python3 -I -c '
import json, sys
r = json.load(open(sys.argv[1])); t = sys.argv[2]; name = sys.argv[3]
logs = [l for l in r["logs"] if l["topics"][0].lower() == t]
assert r["status"] in ("0x1", 1) and len(logs) == 1
assert name != "double" or int(logs[0]["data"][-64:], 16) == 1' "$W/l1sig-contest-$name.json" "$T" "$name" 2> /dev/null \
    && { [ "$name" != double ] || [ "$(lcall "$GATE" 'ejected(bytes32)(bool)' "0x$key")" = true ]; } \
    && ok "l1sig: contest with the $name evidence (dev seal) $what" || { tail -3 "$W/l1sig-contest-$name.json"; bad "l1sig: contest $name"; }
  # the watcher again, on the gate after that contest: the conflict is handled, not a new ALARM
  python3 -I -B "$REPO/deploy/l1sig-watch.py" --rpc "$LRPC" --gate "$GATE" --posts "$W/w1-collect-$name.json" --out "$W/watch1-$name-after" > "$W/l1sig-watch1-$name-after.txt" 2>&1; rc=$?
  case $name in
    fork) [ $rc = 0 ] && grep -q "^OK, but a DISPUTE is open (a fork alarm" "$W/l1sig-watch1-$name-after.txt" \
            && grep -q "already raised its fork alarm in this epoch (contest reverts AlarmSpent)" "$W/l1sig-watch1-$name-after.txt" \
            && [ -z "$(ls "$W/watch1-$name-after"/evidence-* 2>/dev/null)" ] \
            && ok "l1sig: watch after the fork contest: OK with the open dispute named, the alarm listed as handled, no new evidence" \
            || { tail -5 "$W/l1sig-watch1-$name-after.txt"; bad "l1sig: watch after the fork contest"; } ;;
    double) [ $rc = 0 ] && grep -q "^OK: no pending update" "$W/l1sig-watch1-$name-after.txt" \
            && ok "l1sig: watch after the double-post contest: the update is cancelled (no pending update)" \
            || { tail -5 "$W/l1sig-watch1-$name-after.txt"; bad "l1sig: watch after the double contest"; } ;;
  esac
  cast rpc evm_revert "$SNAP" --rpc-url "$LRPC" > /dev/null
  [ "$(lcall "$GATE" 'ejected(bytes32)(bool)' "0x$key")" = false ] || bad "l1sig: snapshot not reverted after the $name contest"
done <<< "$TW"
reverts "l1sig: finalize inside the contest window" 'ContestWindowOpen()' "$GATE" 'finalize(bytes)' "$VJ1"
warp 25201
lsend "$GATE" 'finalize(bytes)' "$VJ1" > "$W/l1sig-final1.json" 2>&1 && ok "l1sig: finalize update 1 after the 7 h window" || { tail -3 "$W/l1sig-final1.json"; bad "l1sig: finalize 1"; }
[ "$(lcall "$LV" 'g2State()(bytes32)' | lower)" = "$(echo "$NEW1" | lower)" ] && ok "l1sig: vault g2State = update 1's new state" || bad "l1sig: vault g2State after update 1"
[ "$(lcall "$GATE" 'checkpointMsg()(bytes32)' | lower)" = "$(lower < "$W/u1/anchor-msg.hex")" ] && [ "$(lcall "$GATE" 'checkpointTipId()(uint64)' | cut -d' ' -f1)" = "$N1" ] \
  && ok "l1sig: the gate's checkpoint moved to the post carrying LEZ $N1" || bad "l1sig: gate checkpoint after update 1"
python3 -I -B "$REPO/deploy/l1sig-watchd.py" tick --dir "$W/watchd" --rpc "$LRPC" --gate "$GATE" --posts "$W/w1-collect.json" > "$W/l1sig-watchd2.txt" 2>&1; rc=$?
[ $rc = 0 ] && grep -q "^ok: no pending update; checkpoint tip LEZ $N1\$" "$W/l1sig-watchd2.txt" \
  && ok "l1sig: l1sig-watchd.py tick after finalize: ok, no pending update, checkpoint tip LEZ $N1" || { tail -3 "$W/l1sig-watchd2.txt"; bad "l1sig: watchd tick after finalize"; }

# --- 6d. the burn's release (dev-mode seal) after the 1 h release delay
cast logs --from-block 0 --address "$LV" "StateUpdated(bytes32,bytes32,bytes32,uint64,bytes32[])" --rpc-url "$LRPC" --json > "$W/l1sig-su.json"
python3 -I - "$W/l1sig-su.json" > "$W/l1sig-exit-leaves.txt" <<'PY'
import json, sys
for l in json.load(open(sys.argv[1])):
    d = bytes.fromhex(l["data"][2:]); off = int.from_bytes(d[128:160], "big"); n = int.from_bytes(d[off:off + 32], "big")
    for k in range(n):
        print("0x" + d[off + 32 + 32 * k:off + 64 + 32 * k].hex())
PY
"$HOST" release --secret "$XS" --eth-dest $DEST --token $ZERO --denom $D_ETH --max-relay-fee 0 --cfg-id "$CFG_ID" --leaves "$W/l1sig-exit-leaves.txt" \
  --index 0 --relayer $ZERO --relay-fee 0 > "$W/l1sig-release.txt" 2>&1 || { tail -5 "$W/l1sig-release.txt"; bad "l1sig: release guest"; }
RJ=$(sed -n 's/^JOURNAL=//p' "$W/l1sig-release.txt"); RR=$(sed -n 's/^ROOT=//p' "$W/l1sig-release.txt"); RN=$(sed -n 's/^NULLIFIER=//p' "$W/l1sig-release.txt")
warp 3601
lsend "$LV" 'release(bytes,bytes32,bytes32,address,uint32,address,address,uint256)' "$(mseal "$REL" "$RJ")" "$RR" "$RN" $ZERO 0 $DEST $ZERO 0 > "$W/l1sig-rel.json" 2>&1 \
  && ok "l1sig: release through the gate's pass-through" || { tail -3 "$W/l1sig-rel.json"; bad "l1sig: release"; }
[ "$(cast balance $DEST --rpc-url "$LRPC")" = "$D_ETH" ] && ok "l1sig: the exit's recipient holds 0.01 ETH" || bad "l1sig: recipient balance $(cast balance $DEST --rpc-url "$LRPC")"

# --- 6e. wind-down: the vault, then LEZ; update 2 (chained from the gate's checkpoint) fixes finalState; reclaim
cast send "$LV" 'windDown()' --private-key "$K0" --rpc-url "$LRPC" --json > "$W/l1sig-wd.json" 2>&1 && ok "l1sig: windDown() by the admin" || { tail -3 "$W/l1sig-wd.json"; bad "l1sig: windDown"; }
op wind-down --bridge "$BP" --from "$OP" --stand-in > "$W/l1sig-lez-wd.txt" 2>&1 && ok "l1sig: LEZ wind-down (stand-in attestor): minting stopped" || { grep -v '^Transaction data' "$W/l1sig-lez-wd.txt" | tail -5; bad "l1sig: LEZ wind-down"; }
N2=$(tip); wait_tip $((N2 + 3)) || bad "l1sig: LEZ did not reach $((N2 + 3))"
WB=$(sed -nE 's/.*(applied|included) in block ([0-9]+).*/\2/p' "$W/l1sig-lez-wd.txt" | tail -1)
[ -n "$WB" ] && [ "$WB" -le "$N2" ] && ok "l1sig: update 2 (to $N2) covers the LEZ wind-down (block $WB)" || bad "l1sig: wind-down block ${WB:-?} not under $N2"
"$HOST" scan --rpc "$SEQ" --dir "$BLK" --from $((N1 + 1)) --to $((N2 + 3)) > "$W/l1sig-scan2.txt" 2>&1 || { tail -3 "$W/l1sig-scan2.txt"; bad "l1sig: scan 2"; }
A2=$((N2 - N1 - 1)); CPM=$(lcall "$GATE" 'checkpointMsg()(bytes32)')
synth "$W/w2" $((N1 + 1)) "$N2" "$CPM" "$A2,$((A2 + 1)),$((A2 + 2))" "$ERA" && ok "l1sig: synth witness 2 starts at the gate's checkpoint post" || bad "l1sig: synth w2"
"$L1SIG_HOST" update --state "$W/u1h/next-state.bin" --dir "$BLK" --to "$N2" --witness "$W/w2.bin" --out "$W/u2" > "$W/l1sig-u2.txt" 2>&1 \
  && ok "l1sig: update guest over LEZ $((N1 + 1))..$N2 (executor)" || { tail -5 "$W/l1sig-u2.txt"; bad "l1sig: update 2 guest"; }
"$HOST" update --failsafe --no-exec --rpc "$SEQ" --dir "$BLK" --state "$W/u1h/next-state.bin" --to "$N2" --out "$W/u2h" > "$W/l1sig-u2h.txt" 2>&1 || { tail -5 "$W/l1sig-u2h.txt"; bad "l1sig: host update 2"; }
J2=$(cat "$W/u2/journal.hex"); VJ2=$(cat "$W/u2/vault-journal.hex")
NEW2=0x$(python3 -I -c 'import sys; print(sys.argv[1][2:][192:256])' "$VJ2")
lsend "$GATE" 'submit(bytes,bytes,(uint256,bytes32)[])' "$J2" "$(mseal "$UPD" "$J2")" "$(cat "$W/u2/run.txt")" > "$W/l1sig-submit2.json" 2>&1 && ok "l1sig: submit update 2" || { tail -3 "$W/l1sig-submit2.json"; bad "l1sig: submit 2"; }
warp 25201
lsend "$GATE" 'finalize(bytes)' "$VJ2" > "$W/l1sig-final2.json" 2>&1 && ok "l1sig: finalize update 2" || { tail -3 "$W/l1sig-final2.json"; bad "l1sig: finalize 2"; }
FS=$(lcall "$LV" 'finalState()(bytes32)')
[ "$(echo "$FS" | lower)" = "$(echo "$NEW2" | lower)" ] && ok "l1sig: finalState fixed by update 2 (mint stopped at LEZ $(lcall "$LV" 'mintStoppedBlock()(uint64)' | cut -d' ' -f1))" || bad "l1sig: finalState $FS, update 2's state $NEW2"
u2 deposit-secret --bridge "$BP" --from "$U2" --eth-token $ZERO --denom $D_ETH --key-index "${KI:-0}" --out "$W/u2.master" > "$W/u2-ds.txt" 2>&1 || { tail -3 "$W/u2-ds.txt"; bad "l1sig: deposit-secret"; }
FRESH=$(cast keccak "l1sig-reclaim-$W" | cut -c1-42)
"$RECLAIM_HOST" reclaim --master-file "$W/u2.master" --dest "$U2" --token $ZERO --denom $D_ETH --chain-id 11155111 --vault "$LV" \
  --lez-chain-id "$LEZ_CHAIN_ID" --zone-id "$ZONE_ID" --program-id "$PROGRAM_ID" --leaves "$W/l1sig-leaves.txt" --state "$W/u2h/next-state.bin" \
  --recipient "$FRESH" > "$W/l1sig-reclaim.txt" 2>&1 || { grep -v -E '^(JOURNAL|SEAL)=' "$W/l1sig-reclaim.txt" | tail -4; bad "l1sig: reclaim guest"; }
[ "$(sed -n 's/^FINAL_STATE=//p' "$W/l1sig-reclaim.txt" | lower)" = "$(echo "$FS" | lower)" ] && ok "l1sig: the reclaim guest's final state is the vault's" || bad "l1sig: reclaim final state"
CJ=$(sed -n 's/^JOURNAL=//p' "$W/l1sig-reclaim.txt"); CR=$(sed -n 's/^DEPOSIT_ROOT=//p' "$W/l1sig-reclaim.txt"); CN=$(sed -n 's/^NULLIFIER=//p' "$W/l1sig-reclaim.txt")
RSIG='reclaim(bytes,bytes32,bytes32,address,uint32,address,address,uint256)'
lsend "$LV" "$RSIG" "$(mseal "$RCL" "$CJ")" "$CR" "$CN" $ZERO 0 "$FRESH" $ZERO 0 > "$W/l1sig-reclaim.json" 2>&1 \
  && ok "l1sig: reclaim of the unclaimed deposit through the gate's pass-through" || { tail -3 "$W/l1sig-reclaim.json"; bad "l1sig: reclaim"; }
[ "$(cast balance "$FRESH" --rpc-url "$LRPC")" = "$D_ETH" ] && ok "l1sig: the reclaim's fresh recipient holds 0.01 ETH" || bad "l1sig: reclaim recipient $(cast balance "$FRESH" --rpc-url "$LRPC")"
reverts "l1sig: the same reclaim again" 'NullifierSpent()' "$LV" "$RSIG" "$(mseal "$RCL" "$CJ")" "$CR" "$CN" $ZERO 0 "$FRESH" $ZERO 0
fi
