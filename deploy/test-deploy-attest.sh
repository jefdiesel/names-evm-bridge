# SPDX-License-Identifier: MIT OR Apache-2.0
# shellcheck shell=bash disable=SC2154
#
# test-deploy-attest.sh: section 7 of deploy/test-deploy.sh, sourced after section 5 (it uses that section's
# Sepolia-mode anvil, chain id 11155111, and the loopback forwarder). ROOT_SOURCE=attest: the RFP-021 light client is
# the bridge's root source. The bridge's InitializeAttested asks the attestation instance to confirm the vault's chain
# id, so the instance must track the vault's chain: here the recorded Sepolia fixtures and the 11155111 anvil.
#
#   deploy.sh --send attest     eth_attest and eth_attest_probe, immutable
#   attest init (by hand, RUNBOOK §6.2) from the fixtures' same-period bootstrap through the loopback mock beacon
#                               (deploy/mock-beacon.py), --test-genesis-time so the fixtures fall in the
#                               weak-subjectivity window
#   deploy.sh --send all        ATTEST_INSTANCE set: programs (zone id = the instance's source id), genesis; stops
#                               for the Sepolia vault
#   the vault by hand, deploy.sh --send init (InitializeAttested), check
#
# Checks: --send all stops after the attest programs without ATTEST_INSTANCE (no bridge program yet); the zone id is the instance's source id; the
# config names the attestation program and instance and has no attestor; a stand-in AttestRoot is refused; a second
# instance (another salt) gives another zone id. No claim: a claim needs a Sepolia storage proof of THIS vault.
echo; echo "--- 7. ROOT_SOURCE=attest: the RFP-021 light client as the bridge's root source"
FX=$REPO/lez-bridge/attest/fixtures/sepolia
BEACON_PORT=$((ANVIL_PORT + 6)); BEACON_URL=http://127.0.0.1:$BEACON_PORT
python3 -I "$HERE/mock-beacon.py" "$FX" "$BEACON_PORT" > "$W/beacon.log" 2>&1 < /dev/null &
BEACON_PID=$!
trap 'cleanup; kill ${SEP_PID:-} ${FWD_PID:-} ${L1N_PID:-} ${LE_PID:-} $BEACON_PID 2>/dev/null' EXIT
for _ in $(seq 1 20); do curl -s -m 2 "$BEACON_URL/eth/v1/beacon/genesis" > /dev/null 2>&1 && break; sleep 0.5; done
AOK=1
curl -fsS -m 5 "$BEACON_URL/eth/v1/beacon/genesis" > /dev/null && ok "mock beacon on $BEACON_URL" || { bad "mock beacon did not start"; AOK=0; }

sed -e "s/^ROOT_SOURCE=.*/ROOT_SOURCE=attest/" -e 's/^WRAPPED_USDC_NAME=.*/WRAPPED_USDC_NAME="Wrapped USDC rehearsal 4"/' \
  -e 's/^WRAPPED_ETH_NAME=.*/WRAPPED_ETH_NAME="Wrapped ETH rehearsal 4"/' "$W/sep.env" > "$W/att.env"
# The light client with the public update path (methods/attest_guest_public; deploy.sh refuses ROOT_SOURCE=attest
# without it): ATTEST_ELF from the caller, e.g. the reproducible build's ELF.
if [ -n "${ATTEST_ELF:-}" ] && [ -f "$ATTEST_ELF" ]; then echo "ATTEST_ELF=$ATTEST_ELF" >> "$W/att.env"; else bad "set ATTEST_ELF (an attest_guest_public ELF)"; AOK=0; fi
A() { tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/att.env" --state "$W/state-att" "$@" < /dev/null; }

# 7a. --send all with no instance: the attest programs go out, then it stops before any bridge program
if [ "$AOK" = 1 ]; then
  A --send all > "$W/att-all0.txt" 2>&1 && ok "--send all exits 0 without ATTEST_INSTANCE" || { tail -10 "$W/att-all0.txt"; bad "--send all without ATTEST_INSTANCE"; }
  grep -q 'stopped: no ATTEST_INSTANCE yet' "$W/att-all0.txt" && ok "it stops for the instance" || bad "did not stop for the instance"
  grep -q 'attest init' "$W/att-all0.txt" && ok "it prints the attest init step (RUNBOOK §6.2)" || bad "no attest init hint"
  . "$W/state-att/ids.env" 2>/dev/null
  [ -n "${ATTEST_PROGRAM:-}" ] && [ -n "${ATTEST_PROBE:-}" ] && grep -qx immutable "$W/state-att/deploy-attest.txt" \
    && ok "eth_attest $ATTEST_PROGRAM and its probe deployed, immutable" || { bad "attest programs not recorded"; AOK=0; }
  grep -q '^BP=' "$W/state-att/ids.env" && bad "a bridge program was deployed before the instance existed" || ok "no bridge program before the instance"
fi

# 7b. attest init by hand, as the operator would (public transaction), from the same-period bootstrap
if [ "$AOK" = 1 ]; then
  eval "$(python3 -I - "$FX/meta.json" <<'PY'
import json, sys
m = json.load(open(sys.argv[1]))
print("CP_SAME=" + m["bootstrap_same_period"]["block_root"])
print("FIN_SIG_SLOT=" + str(m["finality_update"]["signature_slot"]))
PY
)"
  TGT=$(( $(date +%s) - FIN_SIG_SLOT * 12 - 3600 ))
  att_init() { # salt out [save-dir]
    op attest init --program "$ATTEST_PROGRAM" --from "$OP" --network sepolia --checkpoint "$CP_SAME" --beacon "$BEACON_URL" \
      --bootstrap-file "$FX/bootstrap_same_period.ssz" --salt "$1" --test-genesis-time "$TGT" ${3:+--save-dir "$3"} > "$2" 2>&1
  }
  att_init "0x$(openssl rand -hex 32)" "$W/att-init.txt" "$W/att-init-dir" || { tail -5 "$W/att-init.txt"; bad "attest init"; AOK=0; }
  INST=$(sed -n 's/^INSTANCE=//p' "$W/att-init.txt" | sed -n 1p)
  [ -n "$INST" ] && ok "attest init: instance $INST" || { bad "no INSTANCE from attest init"; AOK=0; }
  op attest show --program "$ATTEST_PROGRAM" --instance "$INST" > "$W/att-show.txt" 2>&1 && ok "attest show reads the new store" || { tail -3 "$W/att-show.txt"; bad "attest show"; }
fi

# 7b'. the deployed program takes a PUBLIC update (its point: no private proof per update): the fixtures' finality update
if [ "$AOK" = 1 ]; then
  mkdir -p "$W/att-cm" && cp "$W"/att-init-dir/*.ssz "$W/att-cm/" && rm -f "$W/att-cm/bootstrap.ssz"
  op attest update-public --program "$ATTEST_PROGRAM" --instance "$INST" --from "$OP" --beacon "$BEACON_URL" --kind finality \
    --committees "$W/att-cm" --update-file "$FX/finality_update.ssz" > "$W/att-upd.txt" 2>&1 && grep -q '^applied in block' "$W/att-upd.txt" \
    && ok "attest update-public: a public finality update applied ($(sed -n 's/.*execution gas = .* = \([0-9][0-9]*\) in block.*/\1/p' "$W/att-upd.txt" | tail -1) gas)" \
    || { grep -vE '^(Transaction data|Stored)' "$W/att-upd.txt" | tail -4; bad "attest update-public"; AOK=0; }
  op --json attest show --program "$ATTEST_PROGRAM" --instance "$INST" 2> /dev/null \
    | python3 -I -c 'import json, sys; sys.exit(0 if json.load(sys.stdin)["updates"] == 1 else 1)' \
    && ok "the store counts that update" || bad "the store did not count the public update"
fi

# 7c. --send all with the instance: programs and genesis, stop for the vault; zone id = the instance's source id
if [ "$AOK" = 1 ]; then
  echo "ATTEST_INSTANCE=$INST" >> "$W/att.env"
  A --send all > "$W/att-all.txt" 2>&1 && ok "--send all with ATTEST_INSTANCE exits 0" || { tail -15 "$W/att-all.txt"; bad "--send all with the instance"; AOK=0; }
  grep -q 'stopped: Sepolia vault not deployed yet' "$W/att-all.txt" && ok "it stops for the Sepolia vault" || bad "did not stop for the vault"
  . "$W/state-att/ids.env"
  WANT=$(op source-id --attest-program "$ATTEST_PROGRAM" --instance "$INST" | sed -n 's/^ZONE_ID=//p')
  [ -n "$WANT" ] && [ "${ZONE_ID:-}" = "$WANT" ] && ok "zone id $ZONE_ID = the instance's source id" || { bad "zone id ${ZONE_ID:-<none>} != source id ${WANT:-<none>}"; AOK=0; }
  STANDIN=$(op source-id | sed -n 's/^ZONE_ID=//p')
  [ "$ZONE_ID" != "$STANDIN" ] && ok "and not the stand-in's zone id" || bad "zone id equals the stand-in's"
  att_init "0x$(openssl rand -hex 32)" "$W/att-init2.txt" && INST2=$(sed -n 's/^INSTANCE=//p' "$W/att-init2.txt" | sed -n 1p)
  Z2=$(op source-id --attest-program "$ATTEST_PROGRAM" --instance "${INST2:-0x00}" 2>/dev/null | sed -n 's/^ZONE_ID=//p')
  [ -n "${INST2:-}" ] && [ -n "$Z2" ] && [ "$Z2" != "$ZONE_ID" ] && ok "a second instance (another salt) has another zone id" || bad "second instance zone id"
fi

# 7d. the vault by hand (MockVerifier; the anvil rehearsal's RoundTripDeploy), then --send init: InitializeAttested
if [ "$AOK" = 1 ]; then
  UPD=$(sed -n 's/^UPDATE_IMAGE_ID_TRUSTED_TIP=//p' "$W/state-att/host-ids.txt"); REL=$(sed -n 's/^RELEASE_IMAGE_ID=//p' "$W/state-att/host-ids.txt")
  K3=$("$REPO/lez-bridge/scripts/anvil-dev-key.sh" 3)
  (cd "$REPO/vault" && PROGRAM_ID=$PROGRAM_ID LEZ_CHAIN_ID=$LEZ_CHAIN_ID ZONE_ID=$ZONE_ID UPDATE_IMAGE_ID=$UPD RELEASE_IMAGE_ID=$REL \
    G2_STATE=$G2_STATE tmo "$FORGE_TIMEOUT" forge script script/RoundTripDeploy.s.sol --rpc-url "$SEP_RPC" --private-key "$K3" --broadcast \
    --non-interactive --timeout 120 < /dev/null) > "$W/att-vault.txt" 2>&1 || { tail -10 "$W/att-vault.txt"; bad "hand vault deploy (attest)"; AOK=0; }
  unset K3
  AV=$(sed -n 's/.*VAULT=\(0x[0-9a-fA-F]*\).*/\1/p' "$W/att-vault.txt" | sed -n 1p); AU=$(sed -n 's/.*USDC=\(0x[0-9a-fA-F]*\).*/\1/p' "$W/att-vault.txt" | sed -n 1p)
  [ -n "$AV" ] && [ "$(cast code "$AV" --rpc-url "$SEP_RPC" 2>/dev/null)" != 0x ] && ok "vault $AV on the Sepolia-mode anvil" || { bad "no vault code (attest)"; AOK=0; }
fi
if [ "$AOK" = 1 ]; then
  { cat "$W/att.env"; echo "VAULT=$AV"; echo "USDC=$AU"; } > "$W/att-right.env"
  tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/att-right.env" --state "$W/state-att" --send init > "$W/att-init-bridge.txt" 2>&1 \
    && ok "--send init (attested)" || { tail -15 "$W/att-init-bridge.txt"; bad "--send init (attested)"; }
  grep -q '^+ .*init-attested' "$W/att-init-bridge.txt" && ok "it sent InitializeAttested (init-attested)" || bad "init-attested not sent"
  grep -q 'bridge cfg_id = vault cfgId' "$W/att-init-bridge.txt" && ok "bridge cfg_id = vault cfgId" || bad "cfg_id check (attest)"
  . "$W/state-att/ids.env"
  op show --bridge "$BP" > "$W/att-show-bridge.txt" 2>&1
  grep -q "^root_source rfp-021 program $ATTEST_PROGRAM instance $INST " "$W/att-show-bridge.txt" \
    && ok "the config's root source is eth_attest $ATTEST_PROGRAM, instance $INST" || { grep root_source "$W/att-show-bridge.txt"; bad "root source in the config"; }
  grep -q "^zone_id $ZONE_ID" "$W/att-show-bridge.txt" && ok "the config's zone id is the instance's" || bad "config zone id"
  NONE=$(grep '^attestor ' "$W/att-show-bridge.txt" | sed 's/^attestor //')
  [ -n "$NONE" ] && [ "$NONE" != "$OP" ] && ok "no attestor role (attestor $NONE, not the operator)" || bad "attestor role: ${NONE:-<none>}"
  op attest --bridge "$BP" --attestor "$OP" --root "0x$(openssl rand -hex 32)" > "$W/att-standin-root.txt" 2>&1 \
    && bad "a stand-in AttestRoot was accepted on an attested bridge" || ok "a stand-in AttestRoot is refused on an attested bridge"
  tmo "$STEP_TIMEOUT" "$HERE/deploy.sh" --env "$W/att-right.env" --state "$W/state-att" check > "$W/att-check.txt" 2>&1 && ok "check (attest)" || bad "check (attest)"
fi
kill "$BEACON_PID" 2>/dev/null; wait "$BEACON_PID" 2>/dev/null
