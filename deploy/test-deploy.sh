#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# test-deploy.sh: rehearse deploy/deploy.sh end to end on THROWAWAY local chains: a standalone LEZ
# sequencer of the release the binaries are built for (LEZ's local.json genesis, a random channel id
# and genesis salt, its published test key) and anvil. The LEZ side comes from a network profile it
# writes (channel id and, from LEZ v0.4.1, the signing zone pinned from the fresh chain), as Monday's does.
# Dry run, then --send all, a second --send all that must send nothing, check, and a smoke claim
# (an anvil deposit, the stand-in root, a claim into a new account, its wrapped balance) and burn.
# Fresh keys only; never a public chain. Build host or Colab only.
#
#   W=<new dir> SEQ_BIN=<sequencer_service> NETCFG=<its networks/local.json> \
#   CLI=<lez-bridge> HOST=<outbound_host> deploy/test-deploy.sh      (all of ONE LEZ release)
#   [L1SIG_HOST=<l1sig> L1SIG_WITNESS=<l1sig-witness> RECLAIM_HOST=<reclaim_host>]  section 6, ROUTE=l1sig
#                                                                      (deploy/test-deploy-l1sig.sh)
# Section 7 (always): ROOT_SOURCE=attest, eth_attest deployed from ATTEST_ELF=<an attest_guest_public ELF> (the
# reproducible build's; without it section 7 fails), `attest init` from the recorded Sepolia fixtures through a
# loopback mock beacon, one public finality update, InitializeAttested (deploy/test-deploy-attest.sh, deploy/mock-beacon.py).
set -uo pipefail
export LC_ALL=C
: "${W:?}" "${SEQ_BIN:?}" "${NETCFG:?}" "${CLI:?}" "${HOST:?}"
HERE=$(cd "$(dirname "$0")" && pwd); REPO=$(cd "$HERE/.." && pwd)
LEZ_PORT=${LEZ_PORT:-6560}; ANVIL_PORT=${ANVIL_PORT:-6570}
SEQ=http://127.0.0.1:$LEZ_PORT; ETH_RPC=http://127.0.0.1:$ANVIL_PORT
export PATH="$HOME/.foundry/bin:$HOME/.cargo/bin:$PATH" LEE_WALLET_PASSWORD=
mkdir -p "$W"; W=$(cd "$W" && pwd); chmod 700 "$W"
SEQ_PID=""; ANVIL_PID=""
cleanup() { [ -n "$SEQ_PID" ] && kill -INT "$SEQ_PID" 2>/dev/null; [ -n "$ANVIL_PID" ] && kill "$ANVIL_PID" 2>/dev/null; sleep 2; }
trap cleanup EXIT
FAILS=0
# tmo SECONDS CMD...: run CMD, kill it (TERM, then KILL) after SECONDS; 124 and a TIMEOUT line on stderr if it
# had to (portable: macOS has no timeout(1)). The watchdog holds no pipe open, so a caller's | tee ends on time.
tmo() {
  local s=$1 pid w rc mark; shift
  mark=$(mktemp "${TMPDIR:-/tmp}/tmo.XXXXXX")
  "$@" & pid=$!
  ( sp=""; trap 'kill $sp 2>/dev/null; exit 0' TERM
    sleep "$s" & sp=$!; wait "$sp"
    echo "TIMEOUT after ${s}s: $(printf '%s ' "$@" | sed -E 's/(--private-key|--secret)[ =][^ ]+/\1 <redacted>/g')" >&2; echo 1 > "$mark"  # never a key in a log
    pkill -TERM -P "$pid" 2>/dev/null; kill -TERM "$pid" 2>/dev/null; sleep 5; kill -KILL "$pid" 2>/dev/null ) < /dev/null > /dev/null 2>> "$W/timeouts.log" &
  w=$!
  wait "$pid"; rc=$?
  kill "$w" 2>/dev/null; wait "$w" 2>/dev/null
  [ -s "$mark" ] && rc=124
  rm -f "$mark"
  return "$rc"
}
ok() { echo "OK   $*"; }
bad() { echo "FAIL $*"; FAILS=$((FAILS + 1)); }

# --- chains
"$SEQ_BIN" setup "$W/lez-home" --config "$NETCFG" --funding-public-key 0101010101010101010101010101010101010101010101010101010101010100 \
  --create-channel > "$W/setup.log" 2>&1 || { cat "$W/setup.log"; exit 1; }
python3 -I - "$W/lez-home/sequencer_config.json" "$W/lez-home" <<'PY'
import json, os, sys
p, home = sys.argv[1:3]; c = json.load(open(p))
c["home"] = home; c["block_create_timeout"] = "3s"; c["mempool_max_size"] = 200
c["bedrock_config"]["channel_id"] = os.urandom(32).hex(); c["bedrock_config"]["node_url"] = "http://127.0.0.1:9/"
if "salt" in (c.get("genesis") or {}):  # LEZ v0.4.1: a genesis of its own on the channel
    c["genesis"]["salt"] = os.urandom(32).hex()
c["metrics_listen_address"] = "127.0.0.1:%d" % (int(os.environ.get("LEZ_PORT", "6560")) + 1); c["gossip"] = None
json.dump(c, open(p, "w"), indent=2)
PY
( RISC0_DEV_MODE=1 RUST_LOG=warn exec "$SEQ_BIN" start "$W/lez-home" --rpc-listen-address "127.0.0.1:$LEZ_PORT" \
    --metrics-listen-address "127.0.0.1:$((LEZ_PORT + 1))" ) > "$W/sequencer.log" 2>&1 < /dev/null &
SEQ_PID=$!
anvil --host 127.0.0.1 --port "$ANVIL_PORT" --silent > "$W/anvil.log" 2>&1 < /dev/null &
ANVIL_PID=$!
for _ in $(seq 1 60); do curl -s -m 3 -X POST "$SEQ/" -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"getLastBlockId","params":[]}' | grep -q result && break; sleep 1; done
cast chain-id --rpc-url "$ETH_RPC" >/dev/null 2>&1 || sleep 3
cast chain-id --rpc-url "$ETH_RPC" >/dev/null || { echo "anvil did not start"; exit 1; }

# --- the operator: LEZ's published local test key (never a real key)
OPW=$W/wallet-op; mkdir -p "$OPW"; chmod 700 "$OPW"
op() { LEE_WALLET_HOME_DIR=$OPW LEZ_BRIDGE_SEQUENCER=$SEQ "$CLI" "$@"; }
op wallet check-health > "$W/op-first.txt" 2>&1
LOCAL_TEST_KEY=$("$REPO/lez-bridge/scripts/lez-test-key.sh") || exit 1
op wallet account import public --secret "$LOCAL_TEST_KEY" > "$W/op-import.txt" 2>&1 || { cat "$W/op-import.txt"; exit 1; }
unset LOCAL_TEST_KEY
OP=$(grep -oE 'Public/[1-9A-HJ-NP-Za-km-z]{32,44}' "$W/op-import.txt" | sed -n 1p | cut -d/ -f2)
[ -n "$OP" ] || { cat "$W/op-import.txt"; exit 1; }
echo "operator $OP"

# --- the network profile of this throwaway chain: its LEZ release (the CLI's), channel id and zone pinned
op chain-id > "$W/chain-id.txt" 2>&1 || { cat "$W/chain-id.txt"; exit 1; }
PROTO=$(sed -n 's/^LEZ_PROTOCOL=//p' "$W/chain-id.txt"); CHAN=$(sed -n 's/^LEZ_CHAIN_ID=//p' "$W/chain-id.txt"); ZONE=$(sed -n 's/^LEZ_ZONE_ID=//p' "$W/chain-id.txt")
echo "LEZ $PROTO, channel $CHAN, signing zone ${ZONE:-none}"
profile() { # name rpc forward channel zone protocol
  printf '{"name": "%s", "lez_protocol": "%s", "lez_rpc": "%s", "lez_rpc_forward": "%s", "channel_id": "%s", "lez_zone_id": "%s"}\n' "$1" "${6:-$PROTO}" "$2" "$3" "$4" "$5" > "$W/$1.json"
}
profile net "$SEQ" "" "$CHAN" "$ZONE"
op --network "$W/net.json" network-check > "$W/netcheck.txt" 2>&1 && ok "network-check: the chain matches its profile" || { cat "$W/netcheck.txt"; bad "network-check"; }
if [ -n "$ZONE" ]; then
  grep -q 'equals the served zone' "$W/netcheck.txt" && ok "the served zone is SHA256(GenesisZone | channel | genesis block hash)" || bad "derived zone differs from getZoneId"
  [ "$ZONE" != "$CHAN" ] && ok "the signing zone is not the channel id" || bad "zone equals the channel id"
fi

cat > "$W/deploy.env" <<EOF
TARGET=local
CONFIRMED_BY_OWNER=no
NETWORK=$W/net.json
OPW=$OPW
OP=$OP
ROOT_SOURCE=stand-in
WRAPPED_USDC_NAME="Wrapped USDC rehearsal"
WRAPPED_ETH_NAME="Wrapped ETH rehearsal"
CLI=$CLI
HOST=$HOST
ETH_NETWORK=anvil
ETH_RPC=$ETH_RPC
ROUTE=trusted-tip
ADMIN_DELAY_SECONDS=3600
RELEASE_DELAY_SECONDS=20
EOF
# Every deploy.sh run and the hand forge are capped (STEP_TIMEOUT, FORGE_TIMEOUT): a hung forge broadcast once
# sat 15 h against a live anvil before the run was killed. A cap shows as a FAIL with TIMEOUT in timeouts.log.
STEP_TIMEOUT=${STEP_TIMEOUT:-1800}; FORGE_TIMEOUT=${FORGE_TIMEOUT:-600}
D() { tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/deploy.env" --state "$W/state" "$@" < /dev/null; }

# --- 0. a profile that is not this chain, or not this build's LEZ release, is refused before anything is sent
profile wrongchan "$SEQ" "" "0x$(openssl rand -hex 32)" "$ZONE"
sed "s|^NETWORK=.*|NETWORK=$W/wrongchan.json|" "$W/deploy.env" > "$W/wrongchan.env"
tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/wrongchan.env" --state "$W/state-wc" --send all > "$W/wrongchan.txt" 2>&1 && bad "a profile with another channel id was accepted" || ok "a profile with another channel id is refused"
grep -q '^+ ' "$W/wrongchan.txt" && bad "something was sent under the wrong channel id" || ok "nothing was sent under the wrong channel id"
op --network "$W/wrongchan.json" show --bridge "$OP" > "$W/wrongchan-cli.txt" 2>&1 && bad "the CLI ran a chain command under another channel id" \
  || { grep -q "not the network profile's" "$W/wrongchan-cli.txt" && ok "the CLI itself refuses a chain whose channel id is not the profile's" || { tail -3 "$W/wrongchan-cli.txt"; bad "CLI refusal text"; }; }
OTHER=$([ "$PROTO" = v0.4.1 ] && echo v0.4.0 || echo v0.4.1)
profile otherproto "$SEQ" "" "$CHAN" "" "$OTHER"
op --network "$W/otherproto.json" network-check > "$W/otherproto.txt" 2>&1 && bad "a LEZ $OTHER profile was accepted by a LEZ $PROTO build" || ok "a LEZ $OTHER profile is refused by a LEZ $PROTO build"
if [ -n "$ZONE" ]; then
  profile wrongzone "$SEQ" "" "$CHAN" "0x$(openssl rand -hex 32)"
  sed "s|^NETWORK=.*|NETWORK=$W/wrongzone.json|" "$W/deploy.env" > "$W/wrongzone.env"
  tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/wrongzone.env" --state "$W/state-wz" --send all > "$W/wrongzone.txt" 2>&1 && bad "a profile with another zone was accepted" || ok "a profile with another signing zone is refused"
  grep -q '^+ ' "$W/wrongzone.txt" && bad "something was sent under the wrong zone" || ok "nothing was sent under the wrong zone"
fi

# --- 1. dry run sends nothing
h0=$(curl -s -X POST "$SEQ/" -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"getAccount","params":["'"$OP"'"]}')
D all > "$W/dry.txt" 2>&1 && ok "dry run exits 0" || { tail -20 "$W/dry.txt"; bad "dry run"; }
h1=$(curl -s -X POST "$SEQ/" -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"getAccount","params":["'"$OP"'"]}')
[ "$h0" = "$h1" ] && ok "dry run left the operator account unchanged" || bad "dry run changed the operator account"
grep -q '^+ .*deploy --which bridge' "$W/dry.txt" && grep -q 'RoundTripDeploy' "$W/dry.txt" && ok "dry run prints the deploys" || bad "dry run output"

# --- 2. a secret-looking line in the env file is refused
cp "$W/deploy.env" "$W/bad.env"; echo "SEPOLIA_PK=0x00" >> "$W/bad.env"
tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/bad.env" --state "$W/state-bad" preflight > "$W/bad.txt" 2>&1 && bad "an env file with SEPOLIA_PK was accepted" || ok "an env file with a key variable is refused"
# --- testnet --send without confirmation is refused
sed 's/^TARGET=local/TARGET=testnet/' "$W/deploy.env" > "$W/tn.env"
tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/tn.env" --state "$W/state-tn" --send preflight > "$W/tn.txt" 2>&1 && bad "testnet --send without CONFIRMED_BY_OWNER" || ok "testnet --send refused without CONFIRMED_BY_OWNER=yes"

# --- 3. the real thing, then again (idempotent)
nat() { curl -s -X POST "$SEQ/" -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"getAccount","params":["'"$1"'"]}' | python3 -I -c '
import json, sys
r = json.load(sys.stdin).get("result")
raw = (((r or {}).get("data") or {}).get("actor_states") or {}).get("11111111111111111111111111111111") or []
print(int.from_bytes(bytes(raw), "little"))'; }
b0=$(nat "$OP")
D --send all > "$W/send.txt" 2>&1 && ok "--send all exits 0" || { tail -30 "$W/send.txt"; bad "--send all"; }
grep -q 'bridge cfg_id = vault cfgId' "$W/send.txt" && ok "bridge cfg_id equals the vault's cfgId" || bad "no cfg_id match line"
. "$W/state/ids.env"
b1=$(nat "$OP"); echo "INFO the deploy (2 programs, 2 wrapped tokens, Initialize, 2 registers) cost the operator $((b0 - b1)) native LEZ units"
D --send all > "$W/send2.txt" 2>&1 && ok "second --send all exits 0" || { tail -20 "$W/send2.txt"; bad "second --send all"; }
if grep -E '^\+ .*(deploy --which|create-wrapped| init | register )' "$W/send2.txt"; then bad "the second run sent again"; else ok "the second run sent nothing new"; fi
D check > "$W/check.txt" 2>&1 && ok "check" || bad "check"
[ "$(cast call "$VAULT" 'g2State()(bytes32)' --rpc-url "$ETH_RPC")" = "$G2_STATE" ] && ok "vault g2State = recorded G2 genesis" || bad "vault g2State"
[ "$(cast call "$VAULT" 'adminDelay()(uint64)' --rpc-url "$ETH_RPC" | cut -d' ' -f1)" = 3600 ] && ok "vault adminDelay 3600 (rehearsal value)" || bad "adminDelay"

# --- 4. smoke: deposit 0.01 ETH for a new account, stand-in root, claim, burn
UW=$W/wallet-u; mkdir -p "$UW"; chmod 700 "$UW"
u() { LEE_WALLET_HOME_DIR=$UW LEZ_BRIDGE_SEQUENCER=$SEQ "$CLI" "$@"; }
u wallet check-health > "$W/u-first.txt" 2>&1
u wallet account new public > "$W/u-new.txt" 2>&1
U=$(grep -oE 'Public/[1-9A-HJ-NP-Za-km-z]{32,44}' "$W/u-new.txt" | sed -n 1p | cut -d/ -f2)
UPK=$(sed -n -e 's/^With initial key \([0-9a-fA-F]\{66\}\).*/\1/p' "$W/u-new.txt" | sed -n 1p)
op wallet auth-transfer send --from "Public/$OP" --to-initial-key "$UPK" --amount 50000000 > "$W/u-fund.txt" 2>&1 || { tail -5 "$W/u-fund.txt"; bad "fund U"; }
( umask 077; echo "0x$(openssl rand -hex 32)" > "$W/u.secret" )
D_ETH=10000000000000000
C=$("$CLI" commitment --secret-file "$W/u.secret" --dest "$U" --eth-token 0x0000000000000000000000000000000000000000 --denom $D_ETH --cfg-id "$CFG_ID" | sed -n 1p)
K0=$("$REPO/lez-bridge/scripts/anvil-dev-key.sh" 0)
cast send "$VAULT" 'depositETH(uint32,bytes32)' 0 "$C" --value $((D_ETH + 100000000000000)) --private-key "$K0" --rpc-url "$ETH_RPC" > "$W/dep.txt" 2>&1 \
  && ok "deposit 0.01 ETH into the vault" || { tail -5 "$W/dep.txt"; bad "deposit"; }
cast call "$VAULT" 'depositLeaf(address,uint256,bytes32)(bytes32)' 0x0000000000000000000000000000000000000000 $D_ETH "$C" --rpc-url "$ETH_RPC" > "$W/leaves.txt"
ROOT=$(cast call "$VAULT" 'depositRoot()(bytes32)' --rpc-url "$ETH_RPC")
op attest --bridge "$BP" --attestor "$OP" --root "$ROOT" > "$W/attest.txt" 2>&1 && ok "stand-in root attested" || { tail -5 "$W/attest.txt"; bad "attest"; }
u claim --bridge "$BP" --token-program "$TP" --from "$U" --eth-token 0x0000000000000000000000000000000000000000 --denom-index 0 --denom $D_ETH \
  --secret-file "$W/u.secret" --cfg-id "$CFG_ID" --leaves "$W/leaves.txt" --index 0 > "$W/claim.txt" 2>&1 && ok "claim" || { grep -v '^Transaction data' "$W/claim.txt" | tail -6; bad "claim"; }
bal=$(u balances --token-program "$TP" 2>/dev/null | awk -v x="Public/$U" -v d="$DEF_ETH" '$1 == x && $2 == d {print $3}')
[ "${bal:-0}" = "$D_ETH" ] && ok "U holds $D_ETH wrapped ETH" || bad "U wrapped ETH ${bal:-0}"
u claim --bridge "$BP" --token-program "$TP" --from "$U" --eth-token 0x0000000000000000000000000000000000000000 --denom-index 0 --denom $D_ETH \
  --secret-file "$W/u.secret" --cfg-id "$CFG_ID" --leaves "$W/leaves.txt" --index 0 > "$W/claim2.txt" 2>&1 && bad "a repeat claim went through" || ok "the repeat claim is refused"
E=$("$CLI" exit-commitment --secret "$(cast keccak rehearsal-exit)" --eth-dest 0x000000000000000000000000000000000000bEEF \
  --eth-token 0x0000000000000000000000000000000000000000 --denom $D_ETH --max-relay-fee 100000000000000 --cfg-id "$CFG_ID" | sed -n 1p)
u burn --bridge "$BP" --token-program "$TP" --from "$U" --definition "$DEF_ETH" --amount $D_ETH --exit "$E" > "$W/burn.txt" 2>&1 && ok "burn" || { grep -v '^Transaction data' "$W/burn.txt" | tail -6; bad "burn"; }
bal=$(u balances --token-program "$TP" 2>/dev/null | awk -v x="Public/$U" -v d="$DEF_ETH" '$1 == x && $2 == d {print $3}')
[ "${bal:-0}" = 0 ] && ok "U's wrapped ETH is 0 after the burn" || bad "after burn ${bal:-?}"

# --- 5. Monday's path: Ethereum "sepolia" (an anvil with chain id 11155111), the vault deployed by hand
#     between `--send all` (which must stop) and `--send init`; the LEZ endpoint through the loopback
#     forwarder (as for an https testnet URL). A wrong VAULT must be refused before anything is sent.
SEP_PORT=$((ANVIL_PORT + 2)); FWD_PORT=$((LEZ_PORT + 3))
anvil --host 127.0.0.1 --port "$SEP_PORT" --chain-id 11155111 --silent > "$W/anvil-sep.log" 2>&1 < /dev/null &
SEP_PID=$!
python3 -I "$HERE/lez-loopback-forward.py" --upstream "$SEQ/" --listen "127.0.0.1:$FWD_PORT" > "$W/fwd.log" 2>&1 &
FWD_PID=$!
trap 'cleanup; kill $SEP_PID $FWD_PID 2>/dev/null' EXIT
sleep 3
SEP_RPC=http://127.0.0.1:$SEP_PORT
# the profile names the "published" endpoint and the forwarder's loopback address, as networks/logos-testnet.json does
profile netfwd "$SEQ/" "http://127.0.0.1:$FWD_PORT" "$CHAN" "$ZONE"
sed -e "s|^ETH_NETWORK=anvil|ETH_NETWORK=sepolia|" -e "s|^ETH_RPC=.*|ETH_RPC=$SEP_RPC|" -e "s|^NETWORK=.*|NETWORK=$W/netfwd.json|" \
  -e 's/^WRAPPED_USDC_NAME=.*/WRAPPED_USDC_NAME="Wrapped USDC rehearsal 2"/' "$W/deploy.env" > "$W/sep.env"
S() { tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/sep.env" --state "$W/state-sep" "$@" < /dev/null; }
S --send all > "$W/sep-all.txt" 2>&1 && ok "sepolia mode: --send all exits 0" || { tail -20 "$W/sep-all.txt"; bad "sepolia mode --send all"; }
grep -q 'stopped: Sepolia vault not deployed yet' "$W/sep-all.txt" && ok "it stops before init without VAULT" || bad "did not stop for the vault"
grep -q "sig 'configure()'" "$W/sep-all.txt" && ok "it prints the Sepolia deploy and configure commands" || bad "no configure command printed"
. "$W/state-sep/ids.env"
UPD=$(sed -n 's/^UPDATE_IMAGE_ID_TRUSTED_TIP=//p' "$W/state-sep/host-ids.txt"); REL=$(sed -n 's/^RELEASE_IMAGE_ID=//p' "$W/state-sep/host-ids.txt")
K3=$("$REPO/lez-bridge/scripts/anvil-dev-key.sh" 3)
(cd "$REPO/vault" && PROGRAM_ID=$PROGRAM_ID LEZ_CHAIN_ID=$LEZ_CHAIN_ID ZONE_ID=$ZONE_ID UPDATE_IMAGE_ID=$UPD RELEASE_IMAGE_ID=$REL \
  G2_STATE=$G2_STATE tmo "$FORGE_TIMEOUT" forge script script/RoundTripDeploy.s.sol --rpc-url "$SEP_RPC" --private-key "$K3" --broadcast \
  --non-interactive --timeout 120 < /dev/null) > "$W/sep-vault.txt" 2>&1 \
  || { tail -10 "$W/sep-vault.txt"; echo "  anvil (chain 11155111) at $SEP_RPC: block $(cast block-number --rpc-url "$SEP_RPC" 2>&1 | sed -n 1p), log:"; tail -5 "$W/anvil-sep.log";
       cat "$W/timeouts.log" 2>/dev/null; bad "hand vault deploy"; }
# nothing below can pass without the vault: stop here rather than fail three more checks on its absence
SV=$(sed -n 's/.*VAULT=\(0x[0-9a-fA-F]*\).*/\1/p' "$W/sep-vault.txt" | sed -n 1p)
if [ -z "$SV" ] || [ "$(cast code "$SV" --rpc-url "$SEP_RPC" 2>/dev/null)" = 0x ]; then
  bad "no vault code at ${SV:-<none>} on the Sepolia-mode anvil: the Sepolia-mode checks after the hand deploy did not run"
  echo; echo "$FAILS FAILED"; exit "$FAILS"
fi
SV=$(sed -n 's/.*VAULT=\(0x[0-9a-fA-F]*\).*/\1/p' "$W/sep-vault.txt" | sed -n 1p); SU=$(sed -n 's/.*USDC=\(0x[0-9a-fA-F]*\).*/\1/p' "$W/sep-vault.txt" | sed -n 1p)
# wrong VAULT (the USDC contract): refused before anything is sent
{ cat "$W/sep.env"; echo "VAULT=$SU"; echo "USDC=$SU"; } > "$W/sep-wrong.env"
tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/sep-wrong.env" --state "$W/state-sep" --send init > "$W/sep-wrong.txt" 2>&1 && bad "a wrong VAULT was accepted" || ok "a wrong VAULT is refused"
grep -q '^+ ' "$W/sep-wrong.txt" && bad "something was sent with the wrong VAULT" || ok "nothing was sent with the wrong VAULT"
{ cat "$W/sep.env"; echo "VAULT=$SV"; echo "USDC=$SU"; } > "$W/sep-right.env"
tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/sep-right.env" --state "$W/state-sep" --send init > "$W/sep-init.txt" 2>&1 && ok "--send init with the hand-set VAULT" || { tail -20 "$W/sep-init.txt"; bad "--send init"; }
grep -q 'vault .* matches' "$W/sep-init.txt" && grep -q 'bridge cfg_id = vault cfgId' "$W/sep-init.txt" && ok "vault checked before sending, cfg_id equal after" || bad "sepolia-mode checks"
tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/sep-right.env" --state "$W/state-sep" check > "$W/sep-check.txt" 2>&1 && ok "sepolia mode: check" || bad "sepolia mode check"

# --- 6. ROUTE=l1sig, the accredited-committee route (with L1SIG_HOST, L1SIG_WITNESS and RECLAIM_HOST set)
if [ -n "${L1SIG_HOST:-}" ]; then
  # shellcheck source=deploy/test-deploy-l1sig.sh
  . "$HERE/test-deploy-l1sig.sh"
else
  echo; echo "--- 6. ROUTE=l1sig: skipped (set L1SIG_HOST, L1SIG_WITNESS and RECLAIM_HOST to run it)"
fi

# --- 7. ROOT_SOURCE=attest, the RFP-021 light client as the root source (on section 5's Sepolia-mode anvil)
# shellcheck source=deploy/test-deploy-attest.sh
. "$HERE/test-deploy-attest.sh"

echo; [ "$FAILS" = 0 ] && echo "ALL PASSED" || echo "$FAILS FAILED"
exit "$FAILS"
