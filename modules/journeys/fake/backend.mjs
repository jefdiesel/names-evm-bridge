#!/usr/bin/env node
// SPDX-License-Identifier: MIT OR Apache-2.0
// TEST ONLY. One loopback process that plays every service the bridge app talks to, so a whole
// journey runs with no real chain, key or money:
//   POST /eth            Sepolia JSON-RPC (a vault, its deposit desk and its update gate)
//   POST /lez            LEZ JSON-RPC (bridge config, light client, blocks, nullifiers, relay)
//   POST /payout         the payout service, at its own address (a proof in, a payout out)
//   POST /names/<method> the Names Wallet (the `names` stand-in module forwards every call here)
//   POST /set  {…}       change the scenario (see `S`);   GET /state shows it
//   POST /act/<name> {…} something a person or an operator does (see `ACT`)
// The app and the lez_bridge module under test are the real builds: every commitment, tree, proof
// and call they make is their own, and this process checks what it can (calldata, tree roots).
// FAKE here: the wallet's signature and zero-knowledge proof, the light client's own checks, the
// relayer, the release proof. Those need the real chains.
//   node backend.mjs <deployment.json> [port]
import http from "node:http";
import { readFileSync, writeFileSync } from "node:fs";
import * as c from "./codec.mjs";

const [file, portArg] = process.argv.slice(2);
const D = JSON.parse(readFileSync(file, "utf8"));
const PORT = Number(portArg || new URL(D.lez_rpc).port);
const log = (...a) => console.log(new Date().toISOString().slice(11, 23), ...a);

// ── The scenario ─────────────────────────────────────────────────────
const S = {
  eth_offline: false, lez_offline: false, lez_stall: false,        // stall: no new LEZ block
  eth_delay_ms: 0, lez_delay_ms: 0, eth_busy: false,               // slow answers; busy: Ethereum answers 429, too many requests
  lez_max_reply_bytes: 10485760, lez_block_ms: 2000, lez_big_block_bytes: 0,
  wrong_network: false,                                            // LEZ answers with another chain's id
  settle: true, payout_busy: false, vault_empty: false, deposits_frozen: false, mint_frozen: false, burn_frozen: false,
  light_client: true, lc_lost: false, lc_change_in_s: 0, float: "80000000", sponsor: "20000000", desk_fee_bps: 30,
  wallet: "ready",                                                 // ready | no_private | no_lez | locked
  relay_private: false, relay_refuses: "", relay_busy: 0, wallet_relay: false, // the relay pays private claims (true, or why it is closed); its refusal; busy answers first; the wallet can hand a claim over
  prove_ms: 6000, submit_ms: 1500, auto_approve: false, tx_fails: "", // tx_fails: not_included | reverted | text
  contest_window_s: 86400, finality_lag: 64,
  verifier_version: "3.2.0", gate_halted: false, gate_dispute: false, wound_down: false, wind_down_at: 0, final: false, reclaims_frozen: false,  // the proof checker on Ethereum
};
const vault = c.unhex(D.vault); const cfgId = c.unhex(D.cfg_id);
const T0 = Date.now(); const HEAD0 = D.vault_create_block + 50000;
let offset = 0;                                                    // Ethereum time travel, in blocks
const head = () => HEAD0 + offset + Math.floor((Date.now() - T0) / 12000);
const ts = (n) => Math.floor(Date.now() / 1000) - (head() - n) * 12;
const deposits = []; const updates = []; const sent = []; const lezTxs = []; const requests = [];
let exitLeaves = []; let pending = null; let tip = null; let connected = false; let tokenSource = false; let declared = false;
let anchor = null; const spent = new Set(); const grantedScopes = new Set(); let released = []; const settled = [];
const lezBlocks = new Map(); let lezTip0 = D.bridge.genesis_lez_block + 40; let lezFrozenAt = null; let lezBase = Date.now();

const PRIV = c.b58(c.sha256("fake private account")); const PUB = c.b58(c.sha256("fake public account"));
const PAYER = c.b58(c.sha256("fake relay payer")); const SEED = c.sha256("fake wallet seed: test only");
const NATIVE = "1".repeat(32);
const bridge = c.unb58(D.bridge_program); const attest = c.unb58(D.attest_program); const instance = c.unhex(D.attest_instance);
const configPda = c.b58(c.pda(bridge, c.CONFIG_SEED)); const SLOT = 83;

const lezTip = () => {
  if (S.lez_stall) { lezFrozenAt ??= lezTip0 + Math.floor((Date.now() - lezBase) / S.lez_block_ms); return lezFrozenAt; }
  if (lezFrozenAt !== null) { lezTip0 = lezFrozenAt; lezBase = Date.now(); lezFrozenAt = null; }
  return lezTip0 + Math.floor((Date.now() - lezBase) / S.lez_block_ms);
};
const tokenOf = (addr) => D.tokens.find((t) => t.eth_token.toLowerCase() === c.hex(addr).toLowerCase());
const tokenByDefinition = (def) => D.tokens.find((t) => t.definition === def);

// ── Ethereum ─────────────────────────────────────────────────────────
const DEP_TAG = c.keccak("RFP022/deposit-leaf/v1"); const EXIT_TAG = c.keccak("RFP022/exit-leaf/v1");
const depositTopic = c.hex(c.keccak("Deposit(address,uint32,bytes32,uint64,bytes32)"));
const updateTopic = c.hex(c.keccak("StateUpdated(bytes32,bytes32,bytes32,uint64,bytes32[])"));
const rootUpTo = (n) => c.rootOf(deposits.filter((d) => d.block <= n).map((d) => d.leaf));

function setAnchor(ageS) {
  const number = head() - Math.floor(ageS / 12);
  const slot = c.keccak(Buffer.concat([rootUpTo(number), c.word(SLOT)]));
  const { stateRoot } = c.oneSlotProof(vault, slot, 1);
  anchor = { number, header: c.headerWithHash(number, ts(number), stateRoot) };
  log("light client now at Ethereum block", number, anchor.header.hash.slice(0, 12));
}
const plainHash = (n) => c.hex(c.keccak("fake sepolia block " + n));
const block = (n) => anchor && n === anchor.number ? anchor.header : { ...c.headerWithHash(n, ts(n), Buffer.alloc(32, 7)), hash: plainHash(n) };
const parseTag = (t) => t === "latest" || t === "pending" ? head() : t === "finalized" || t === "safe" ? head() - S.finality_lag : t === "earliest" ? 0 : Number(t);

const VIEW = {};
const view = (sig, f) => { VIEW[c.selector(sig)] = f; };
const zero = () => c.words(0);
view("depositCount()", () => c.words(deposits.length)); view("depositRoot()", () => rootUpTo(Infinity));
view("exitCount()", () => c.words(exitLeaves.length)); view("exitRoot()", () => c.rootOf(exitLeaves));
view("globalDepositsFrozen()", () => c.words(S.deposits_frozen ? 1 : 0));
for (const s of ["globalReleasesFrozen()", "capWeight(address)", "pendingAdmin()", "accruedFees(address)"]) view(s, zero);
view("minReleaseDelay()", () => c.words(D.bridge.min_release_delay || 0)); view("adminDelay()", () => c.words(3600));
view("admin()", () => c.word("a1".repeat(20))); view("freezer()", () => c.word("a2".repeat(20))); view("feeRecipient()", () => c.word("a3".repeat(20)));
view("cfgId()", () => cfgId); view("updateImageId()", () => c.unhex(D.bridge.update_image)); view("releaseImageId()", () => c.unhex(D.bridge.release_image));
view("verifier()", () => c.word(D.bridge.gate));
view("globalCapState()", () => c.words(86400, 0, 0, 0, 0)); view("capState(address)", () => c.words(86400, 0, 0, 0, 0));
view("releaseDelayState(address)", () => c.words(0, 0, 0)); view("counters(address,uint256)", (a) => c.words(deposits.filter((d) => d.token === c.hex(a.subarray(12, 32)) && d.denomIndex === Number(BigInt(c.hex(a.subarray(32, 64))))).length, 0, 0, 0));
view("relayFeeMenu(address,uint32)", (a) => { const t = tokenOf(a.subarray(12, 32)); const d = BigInt(t.denoms[Number(BigInt(c.hex(a.subarray(32, 64))))]); return c.words(32, 2, d / 200n, d / 100n); });
view("tokenConfig(address)", (a) => {
  const t = tokenOf(a.subarray(12, 32)); if (!t) return c.words(0, 0, 0, 0, 0, 288, 320, 352, 0, 0, 0, 0);
  const n = t.denoms.length; const arr = (l) => [n, ...l]; const none = t.denoms.map(() => 0);
  return c.words(1, S.deposits_frozen ? 1 : 0, 0, t.decimals, D.bridge.min_release_delay || 0, 9 * 32, (10 + n) * 32, (11 + 2 * n) * 32, 0, ...arr(t.denoms.map(BigInt)), ...arr(none), ...arr(none));
});
// The bridge shut down for good, and deposits taken back (`# act: wind_down`, `reclaimed`).
view("windDownAt()", () => c.words(S.wind_down_at)); view("finalState()", () => S.final ? c.sha256(FINAL_STATE) : c.word(0)); view("reclaimsFrozen()", () => c.words(S.reclaims_frozen ? 1 : 0));
view("reclaimImageId()", () => c.sha256("fake reclaim image")); view("reclaimNullifierSpent(bytes32)", (a) => c.words(reclaimed.includes(c.hex(a.subarray(0, 32))) ? 1 : 0));
view("isExitRecorded(bytes32)", zero); view("isNullifierUsed(bytes32)", zero); view("exitRecordedAt(bytes32)", zero);
view("releasableAt(address,bytes32)", (a) => { const u = updates.find((x) => c.hex(x.root) === c.hex(a.subarray(32, 64))); return c.words(u ? u.at + (D.bridge.min_release_delay || 0) : 0); });
view("releaseNullifierSpent(bytes32)", (a) => c.words(released.includes(c.hex(a.subarray(0, 32))) ? 1 : 0));
view("feeBps()", () => c.words(S.desk_fee_bps));
view("quote(address,uint32)", (a) => { const t = tokenOf(a.subarray(12, 32)); const d = BigInt(t.denoms[Number(BigInt(c.hex(a.subarray(32, 64))))]); const f = d * BigInt(S.desk_fee_bps) / 10000n; return c.words(d, 0, f, d + f); });
view("CONTEST_WINDOW()", () => c.words(S.contest_window_s)); view("checkpointTipId()", () => c.words(tip ?? D.bridge.genesis_lez_block));
view("halted()", () => c.words(S.gate_halted ? 1 : 0)); view("dead()", zero); view("usable()", () => c.words(S.gate_halted ? 0 : 1));
const VERIFIER = "0x" + "c3".repeat(20); view("VERIFIER()", () => c.word("c3".repeat(20)));
view("VERSION()", () => { const t = Buffer.from(S.verifier_version); return Buffer.concat([c.words(32, t.length), t, Buffer.alloc(32 - t.length)]); }); view("UPDATE_IMAGE_ID()", () => c.unhex(D.bridge.update_image));
view("pending()", () => { const w = new Array(14).fill(0); if (pending) { w[6] = pending.block; w[7] = pending.at; } return c.words(...w); });
view("dispute()", () => c.words(S.gate_dispute ? 1 : 0, 0, 0, 0));
view("verify(bytes,bytes32,bytes32)", () => Buffer.alloc(0));
view("balanceOf(address)", () => c.words(10n ** 24n)); view("allowance(address,address)", zero); view("decimals()", () => c.words(18));

const depositLogs = () => deposits.map((d, i) => ({ address: D.vault, blockNumber: "0x" + d.block.toString(16), transactionHash: d.tx, blockHash: plainHash(d.block), logIndex: "0x0", transactionIndex: "0x0", removed: false,
  topics: [depositTopic, c.hex(c.word(d.token))], data: c.hex(c.words(d.denomIndex, d.commitment, i, d.root)) }));
const FINAL_STATE = "TEST ONLY final state of the fake bridge\n"; const FINAL_FILE = "/tmp/rfp022-fake-next-state.bin", CLAIM_FILE = "/tmp/rfp022-fake-claim.json"; const reclaimed = [];
const reclaimedTopic = c.hex(c.keccak("Reclaimed(bytes32,address,uint32,address,address,uint256)"));
const reclaimedLogs = () => reclaimed.map((n, i) => ({ address: D.vault, blockNumber: "0x" + head().toString(16), transactionHash: c.hex(c.sha256("reclaim" + i)), blockHash: plainHash(head()), logIndex: "0x0", transactionIndex: "0x0", removed: false, topics: [reclaimedTopic, n, c.hex(c.word(0))], data: c.hex(c.words(0, "37a46e7334dd061e0c7e2298247ee9278d0d321f", 0, 0)) }));
const releasedTopic = c.hex(c.keccak("Released(bytes32,address,uint32,address,address,uint256)"));
const releasedLogs = () => released.map((n, i) => ({ address: D.vault, blockNumber: "0x" + head().toString(16), transactionHash: c.hex(c.sha256("release" + i)), blockHash: plainHash(head()), logIndex: "0x0", transactionIndex: "0x0", removed: false, topics: [releasedTopic, n], data: "0x" }));
const updateLogs = () => updates.map((u) => ({ address: D.vault, blockNumber: "0x" + u.ethBlock.toString(16), transactionHash: u.tx, blockHash: plainHash(u.ethBlock), logIndex: "0x0", transactionIndex: "0x0", removed: false,
  topics: [updateTopic], data: c.hex(c.words(c.sha256("g2 old"), c.sha256("g2 new" + u.block), u.root, u.first, 160, u.leaves.length, ...u.leaves)) }));

const ETH = {
  eth_chainId: () => "0x" + D.chain_id.toString(16), eth_blockNumber: () => "0x" + head().toString(16), net_version: () => String(D.chain_id),
  eth_getBlockByNumber: ([t]) => block(parseTag(t)), eth_getBlockByHash: ([h]) => anchor && h.toLowerCase() === anchor.header.hash ? anchor.header : null,
  eth_getCode: ([a]) => [D.vault, D.desk, D.bridge.gate, VERIFIER, ...D.tokens.map((t) => t.eth_token)].some((x) => x.toLowerCase() === a.toLowerCase()) && !(S.vault_empty && a.toLowerCase() === D.vault.toLowerCase()) ? "0x6001" : "0x", // people's addresses are not contracts
  eth_getBalance: () => "0xde0b6b3a7640000", eth_getTransactionCount: () => "0x1", eth_gasPrice: () => "0x3b9aca00",
  eth_getLogs: ([q]) => { const [f, t] = [parseTag(q.fromBlock), parseTag(q.toBlock)]; const topic = [].concat(q.topics?.[0] ?? [])[0]; if (q.address.toLowerCase() !== D.vault.toLowerCase()) return [];
    return (topic === depositTopic ? depositLogs() : topic === updateTopic ? updateLogs() : topic === releasedTopic ? releasedLogs() : topic === reclaimedTopic ? reclaimedLogs() : []).filter((l) => Number(l.blockNumber) >= f && Number(l.blockNumber) <= t); },
  eth_getProof: ([, [slot]]) => c.oneSlotProof(vault, c.word(slot), 1).proof,
  eth_call: ([{ to, data, input }]) => {
    const d = data ?? input; const f = VIEW[d.slice(2, 10)]; const known = [D.vault, D.desk, D.bridge.gate, VERIFIER, ...D.tokens.map((t) => t.eth_token)].some((a) => a.toLowerCase() === to.toLowerCase());
    if (!known || (S.vault_empty && to.toLowerCase() === D.vault.toLowerCase())) return "0x";
    if (!f) { log("eth_call: unknown selector", d.slice(0, 10), "to", to); throw { code: 3, message: "execution reverted" }; }
    return c.hex(f(c.unhex(d.slice(10))));
  },
};

// ── LEZ ──────────────────────────────────────────────────────────────
function configBytes() {
  const p = [cfgId, vault, c.u64le(D.chain_id), c.unhex(D.bridge.lez_chain_id), c.unhex(D.lez_zone_id), c.unb58(D.token_program), Buffer.alloc(32, 1), c.u8(0), Buffer.alloc(32, 2), Buffer.alloc(32, 3),
    c.u8(S.mint_frozen ? 1 : 0), c.u8(S.burn_frozen ? 1 : 0), c.u32le(D.tokens.length)];
  for (const t of D.tokens) {
    const n = c.u32le(t.denoms.length); const zeros = t.denoms.map(() => c.u64le(0));
    p.push(c.unhex(t.eth_token), c.unb58(t.definition), c.u8(t.decimals), n, ...t.denoms.map(c.u128le), n, ...zeros, n, ...zeros, c.u128le(0), c.u128le(0), c.u8(1), c.u8(0), c.u8(0));
  }
  p.push(c.u8(1), attest, instance, c.u64le(SLOT), c.u128le(S.sponsor)); if (S.wound_down) p.push(c.u8(1)); return Buffer.concat(p);
}
const storePda = c.b58(c.pda(attest, c.sha256("/RFP021/attest/store/v1", instance)));
const anchorPda = () => c.b58(c.pda(attest, c.sha256("/RFP021/attest/anchor/v1", instance, c.u8(1), c.unhex(anchor.header.hash))));
// lc_lost: the light client stands at the last slot of a committee period and never learned the next committee.
// lc_change_in_s: it doesn't know it either, but its committee's period still runs for so many seconds from now.
const beaconSlot = () => { const s = Math.max(1, Math.floor((ts(anchor.number) - 1655733600) / 12));
  if (S.lc_change_in_s) return (Math.floor(s / 8192) + 1) * 8192 - Math.ceil((S.lc_change_in_s + Date.now() / 1000 - ts(anchor.number)) / 12);
  return S.lc_lost ? Math.floor(s / 8192) * 8192 - 1 : s; };
const storeBytes = () => Buffer.concat([instance, c.u64le(D.chain_id), c.u64le(beaconSlot()), c.u64le(2064), Buffer.alloc(32, 0x11), Buffer.alloc(32, 0x22), Buffer.alloc(32, 0x33), Buffer.alloc(32, 0x44),
  c.unhex(anchor.header.hash), c.u8(0), c.u8(0), Buffer.alloc(32, 0x55), ...(S.lc_lost || S.lc_change_in_s ? [c.u8(0)] : [c.u8(1), Buffer.alloc(32, 0x66)]), c.u64le(180)]);
const anchorBytes = () => Buffer.concat([instance, c.u64le(D.chain_id), c.u8(0), c.unhex(anchor.header.hash), c.u64le(beaconSlot()), Buffer.alloc(32, 0x44), c.u8(0)]);
const stake = c.systemProgram("sequencer_stake"); const stakePda = c.b58(c.pda(stake, Buffer.from("/LEZ/v0.3/MinSequencerStake/0000")));
const actor = (states) => ({ data: { actor_states: Object.fromEntries(Object.entries(states).map(([k, v]) => [k, [...v]])) } });

function lezBlock(n) {
  const extra = lezBlocks.get(n) ?? []; const filler = S.lez_big_block_bytes && n % 7 === 0 ? Buffer.alloc(S.lez_big_block_bytes, 0x2e) : Buffer.alloc(0);
  return Buffer.concat([c.u64le(n), c.sha256("fake lez block " + n), ...extra, filler]).toString("base64");
}
function putLezTx(bytes, hash) { const n = lezTip() + 1; lezBlocks.set(n, [...(lezBlocks.get(n) ?? []), c.unb58(configPda), bytes]); const t = { hash, block: n, ok: true }; lezTxs.push(t); return t; }
const LEZ = {
  getLastBlockId: () => { requests.filter((r) => r.byRelay && r.landed.block <= lezTip()).forEach(applyCall); return lezTip(); },
  getChannelId: () => (S.wrong_network ? "ee".repeat(32) : D.bridge.lez_chain_id.slice(2)),
  getBlockRange: ([a, b]) => { if (b > lezTip()) throw { code: -32602, message: "Invalid block range: past the last block" }; if (b - a >= 1024) throw { code: -32602, message: "Invalid block range: Range is too large: max length is 1024" };
    const l = []; for (let n = a; n <= b; n++) l.push(lezBlock(n)); return l; },
  getAccount: ([id]) => {
    if (id === stakePda) return actor({ [c.b58(stake)]: Buffer.concat([c.u8(0), c.u8(1), S.wrong_network ? Buffer.alloc(32, 0xee) : c.unhex(D.bridge.lez_chain_id)]) });
    if (S.wrong_network) return null;
    if (id === configPda) return actor({ [D.bridge_program]: configBytes(), [NATIVE]: c.u128le(S.float) });
    if (S.light_client && anchor && id === storePda) return actor({ [D.attest_program]: storeBytes() });
    if (S.light_client && anchor && id === anchorPda()) return actor({ [D.attest_program]: anchorBytes() });
    if (spent.has(id)) return actor({ [D.bridge_program]: c.u8(1) });
    return null;
  },
  getAccountsNonces: ([ids]) => ids.map(() => 1),
  getTransaction: ([h]) => { LEZ.getLastBlockId(); const t = lezTxs.find((x) => x.hash === h && x.block <= lezTip()); return t ? ["", t.block] : null; },
  getTransactionReceipt: ([h]) => { const t = lezTxs.find((x) => x.hash === h && x.block <= lezTip()); return t ? { success: t.ok } : null; },
  bridge_relayInfo: () => ({ payer: PAYER, bridge: D.bridge_program, payer_next_key: "0x" + "02".repeat(33), max_gas: 400000, max_fee: "20000000",
    zone_id: D.lez_zone_id, private_claims: S.relay_private !== false, private_closed: typeof S.relay_private === "string" ? S.relay_private : null }),
  // The relay pays a private claim, played: it takes the stand-in wallet's own proven claims, each once, for this bridge.
  bridge_relayPrivateClaim: ([hex, , of]) => {
    if (S.relay_private !== true || of !== D.bridge_program) return { ok: false, reason: "no private claims here" };
    if (S.relay_busy > 0) { S.relay_busy--; return { ok: false, retry: true, reason: "another claim is being checked" }; }
    if (S.relay_refuses) return { ok: false, retry: false, reason: S.relay_refuses };
    const r = requests.find((x) => x.proven === hex); if (!r) return { ok: false, retry: false, reason: "not a proven claim" };
    if (!r.landed) { const hash = c.sha256("relayed " + r.request).toString("hex"); r.landed = putLezTx(c.unhex(r.call.message), hash); r.relayedTx = hash; r.byRelay = true; log("relay paid for", r.request); }
    return { ok: true, tx_hash: r.relayedTx };
  },
};

// ── The Names Wallet ─────────────────────────────────────────────────
const ok = (value) => ({ success: true, value, error: null }); const no = (error, code) => ({ success: false, value: null, error, code: code ?? null });
const accounts = () => connected ? [...(S.wallet === "no_private" ? [] : [{ account: "Private/" + PRIV, account_kind: "private" }]), { account: "Public/" + PUB, account_kind: "public" }] : [];
function ask(kind, body) { const r = { request: `${kind}-${requests.length + 1}`, kind, state: "pending", check: "ready", at: Date.now(), ...body }; requests.push(r); log("wallet request", r.request, body.summary ?? ""); if (S.auto_approve) approve(r); return r; }
function approve(r) {
  if (r.state !== "pending") return; r.approvedAt = Date.now();
  if (r.kind === "access") connected = true; if (r.kind === "source") tokenSource = true; if (r.kind === "programs") declared = true; if (r.kind === "secret") grantedScopes.add(r.scope);
  if (r.kind !== "call") { r.state = "approved"; return; }
  if (S.wallet === "no_lez" && !r.relayed) { r.state = "failed"; r.error = "not enough LEZ to pay the fee: this account holds 0 LEZ, the fee is up to 0.02 LEZ"; return; }
  r.state = "running";
}
function seen(r) {
  const out = { request: r.request, state: r.state, check: r.check, phase: "approve", tx: r.tx ?? null, hash: r.tx ?? null, error: r.error ?? null, ...(r.proven ? { transaction: r.proven } : {}) };
  if (r.kind === "call" && r.state === "running") {
    const t = Date.now() - r.approvedAt;
    if (r.relayed && t >= 500 + S.prove_ms) { r.proven ??= c.hex(c.sha256("proven claim " + r.request)).slice(2); r.state = out.state = "done"; out.phase = "done"; out.transaction = r.proven; return out; } // proven, never sent
    if (t < 500) out.phase = "simulate"; else if (t < 500 + S.prove_ms) out.phase = "prove"; else if (t < 500 + S.prove_ms + S.submit_ms) out.phase = "submit";
    else {
      out.phase = "confirm";
      if (!r.tx) {
        r.tx = c.sha256("fake tx " + r.request).toString("hex"); out.tx = out.hash = r.tx;
        const call = r.call; const msg = c.unhex(call.message); r.landed = putLezTx(msg, r.tx); if (S.tx_fails === "reverted") r.landed.ok = false;
      }
      if (S.tx_fails && S.tx_fails !== "reverted") { r.state = out.state = "failed"; r.error = out.error = S.tx_fails === "not_included" ? "not included: Transaction not found in preconfigured amount of blocks" : S.tx_fails; }
      else if (r.landed.block <= lezTip()) {
        if (!r.landed.ok) { r.state = out.state = "failed"; r.error = out.error = `${r.tx} was included in block ${r.landed.block} but reverted`; }
        else { r.state = out.state = "done"; out.phase = "done"; }
      }
    }
    if (r.landed && r.landed.ok && r.landed.block <= lezTip()) applyCall(r);
  }
  return out;
}
/** What the LEZ programs would change: a claim spends its nullifier, a burn records its exit. */
function applyCall(r) {
  if (r.applied) return; r.applied = true; const m = c.unhex(r.call.message);
  if (m[0] === 10 && m.length === 145) {                                  // token BurnWithNotice {definition, amount, notify, memo: E}
    const t = tokenByDefinition(c.b58(m.subarray(1, 33))); const amount = m.readBigUInt64LE(33) + (m.readBigUInt64LE(41) << 64n); const e = m.subarray(113, 145);
    r.exit = { leaf: c.sha256(EXIT_TAG, cfgId, c.unhex(t.eth_token), c.word(amount), e), block: r.landed.block }; log("burn applied in LEZ block", r.landed.block); return;
  }
  for (const a of r.call.accounts ?? []) { if (!a.seed || a.of !== D.bridge_program) continue; const id = c.b58(c.pda(bridge, c.unhex(a.seed))); if (id !== configPda) spent.add(id); }
  if (!r.byRelay && Number(S.sponsor) > 0 && Number(S.float) >= Number(S.sponsor)) S.float = String(BigInt(S.float) - BigInt(S.sponsor)); // the bridge paid this claim's fee
  log("claim applied in LEZ block", r.landed.block);
}
const NAMES = {
  get_config: () => ({ sequencer: D.lez_rpc, module_version: "0.0.0-stand-in", names_network: "lez-0.4", features: ["request_access_with", "grant_add_account"] }),
  granted_accounts: () => ok({ connected, accounts: accounts() }),
  request_access: () => connected ? ok({ request: null, state: "approved" }) : ok(ask("access", { summary: "give this app an account" })),
  request_access_with: () => NAMES.request_access(),
  token_sources: () => ok(tokenSource ? [{ token_program: D.token_program }] : []),
  propose_token_source: () => ok(ask("source", { summary: "show the bridged tokens" })),
  declare_programs: () => ok(ask("programs", { summary: "programs this app calls" })),
  app_secret: ([account, scope, context, tag, first, count]) => {
    if (!grantedScopes.has(scope)) { const w = requests.find((r) => r.kind === "secret" && r.scope === scope && r.state === "pending"); if (w) return ok({ granted: false, request: w }); const r = ask("secret", { scope, summary: scope }); if (!grantedScopes.has(scope)) return ok({ granted: false, request: r }); }
    const values = []; for (let i = 0; i < Number(count); i++) values.push(c.hex(c.sha256(SEED, account, scope, context, tag, String(Number(first) + i)))); if (/exit/.test(scope)) values.forEach((v) => exitSecrets.add(v.slice(2))); return ok({ granted: true, first: Number(first), values });
  },
  propose_private_call: ([account, call, summary]) => ok(seen(ask("call", { account, call: JSON.parse(call), summary }))),
  propose_private_relayed_call: ([account, call, summary]) => {
    if (!S.wallet_relay) return no("unknown method propose_private_relayed_call");
    if (!account || !call) return no("which account?");
    const b = JSON.parse(call); if (b.fee_payer !== "relay" || !b.relay?.payer || b.declared?.max_fee !== "0") return no("a relayed call names its relay and no fee");
    return ok(seen(ask("call", { account, call: b, summary, relayed: true })));
  },
  propose_relayed_call: () => no("the stand-in wallet signs no relayed calls yet"),
  resign_relayed_call: () => no("the stand-in wallet signs no relayed calls yet"),
  request_status: ([id]) => { const r = requests.find((x) => x.request === id); return r ? ok(seen(r)) : no("no such request"); },
  cancel_request: ([id]) => { const r = requests.find((x) => x.request === id); if (!r) return no("no such request"); r.state = "cancelled"; return ok({ request: id, state: "cancelled" }); },
};

// ── What people and operators do ─────────────────────────────────────
const ACT = {
  /** The person taps Approve (or Reject) on every waiting request in their Names Wallet. */
  approve: ({ kind } = {}) => { const w = requests.filter((r) => r.state === "pending" && (!kind || r.kind === kind)); w.forEach(approve); return { approved: w.map((r) => r.request) }; },
  reject: () => { const w = requests.filter((r) => r.state === "pending"); w.forEach((r) => { r.state = "rejected"; }); return { rejected: w.map((r) => r.request) }; },
  /** The person's Ethereum wallet sends a request's steps: the calldata must be a real deposit. */
  send: ({ steps }) => {
    for (const st of steps) {
      const sel = st.data.slice(2, 10); const a = c.unhex(st.data.slice(10)); const w = (i) => a.subarray(i * 32, i * 32 + 32); const n = (i) => Number(BigInt(c.hex(w(i))));
      if (sel === c.selector("approve(address,uint256)")) { sent.push({ to: st.to, kind: "approve" }); continue; }
      const eth = [c.selector("depositETH(uint32,bytes32)"), c.selector("depositETHWithFee(uint32,bytes32,bytes32)")].includes(sel);
      const erc = [c.selector("deposit(address,uint32,bytes32)"), c.selector("depositWithFee(address,uint32,bytes32,bytes32)")].includes(sel);
      if (!eth && !erc) throw new Error("not a deposit: selector 0x" + sel);
      const to = st.to.toLowerCase(); if (to !== D.vault.toLowerCase() && to !== D.desk.toLowerCase()) throw new Error("sent to " + st.to + ", not the vault or its desk");
      const token = eth ? Buffer.alloc(20) : w(0).subarray(12); const denomIndex = eth ? n(0) : n(1); const commitment = eth ? w(1) : w(2); const t = tokenOf(token); const denom = BigInt(t.denoms[denomIndex]);
      if (eth) { const fee = to === D.desk.toLowerCase() ? denom * BigInt(S.desk_fee_bps) / 10000n : 0n; if (BigInt(st.value) !== denom + fee) throw new Error(`value ${st.value}, wanted ${denom + fee}`); }
      if (deposits.some((x) => x.commitment === c.hex(commitment))) throw new Error("execution reverted: CommitmentUsed()"); // the vault's own rule
      const leaf = c.sha256(DEP_TAG, cfgId, token, c.word(denom), commitment); const block = head();
      const d = { block, token: c.hex(token), denomIndex, commitment: c.hex(commitment), leaf, tx: c.hex(c.sha256("deposit" + deposits.length)), mine: true }; deposits.push(d); d.root = c.rootOf(deposits.map((x) => x.leaf));
      log("deposit", t.symbol, String(denom), "leaf", deposits.length - 1, "in Ethereum block", block);
    }
    return { deposits: deposits.length };
  },
  /** A deposit made on the deposit page, with the claim file that page saves. The secret is made up and worthless. */
  page_deposit: () => {
    const s = c.sha256("TEST ONLY master secret"); const k = c.sha256("RFP022/ck", s); exitSecrets.add(s.toString("hex")); exitSecrets.add(k.toString("hex")); // watched like an exit secret: no request may carry it
    const acct = c.sha256("TEST ONLY account"), token = Buffer.alloc(20), denom = c.word(BigInt(D.tokens[0].denoms[0])); const commitment = c.sha256("RFP022/dep", k, acct, token, denom, cfgId);
    ACT.send({ steps: [{ to: D.vault, value: D.tokens[0].denoms[0], data: "0x" + c.selector("depositETH(uint32,bytes32)") + c.words(0, commitment).toString("hex") }] });
    writeFileSync(CLAIM_FILE, JSON.stringify({ format: "logos-bridge-claim", version: 1, chainId: D.chain_id, vault: D.vault, cfgId: D.cfg_id, token: { address: c.hex(token) }, denominationIndex: 0, amount: D.tokens[0].denoms[0], logosAccount: "Private/" + c.b58(acct), masterSecret: c.hex(s), claimKey: c.hex(k), commitment: c.hex(commitment) }));
    writeFileSync(FINAL_FILE, FINAL_STATE); return { deposits: deposits.length };
  },
  /** What can happen to a saved claim file (`how`), beside the good one in `<claim file>.bad`. */
  damage_file: ({ how }) => {
    const good = readFileSync(CLAIM_FILE, "utf8"), j = JSON.parse(good), flip = (h) => h.slice(0, -1) + (h.endsWith("0") ? "1" : "0");
    const bad = {
      cut: () => good.slice(0, good.length >> 1), empty: () => "", blank: () => "\n\n", binary: () => Buffer.from([0, 255, 254, 13, 10, 137, 80, 78, 71]), page: () => "<!doctype html><title>Sign in</title>", list: () => "[" + good + "]",
      marked: () => "\ufeff" + good, secret: () => JSON.stringify({ ...j, masterSecret: flip(j.masterSecret), claimKey: flip(j.claimKey) }), amount: () => JSON.stringify({ ...j, denominationIndex: 1, amount: D.tokens[0].denoms[1] }),
      no_secret: () => JSON.stringify({ ...j, masterSecret: undefined, claimKey: undefined }), vault: () => JSON.stringify({ ...j, vault: "0x" + "12".repeat(20) }), big: () => good + " ".repeat(3e7), newer: () => JSON.stringify({ ...j, version: 2 }),
    }[how]();
    writeFileSync(CLAIM_FILE + ".bad", bad); return { how, bytes: bad.length };
  },
  /** The operator shuts the bridge down for good; `final`: its last update is in too. */
  wind_down: ({ final = false }) => { S.wound_down = true; S.wind_down_at ||= Math.floor(Date.now() / 1000); S.final = final; return { final }; },
  /** Ethereum pays the deposit back. */
  reclaimed: () => { reclaimed.push(c.hex(c.sha256("RFP022/nfrc", c.sha256("TEST ONLY master secret")))); return { reclaimed: reclaimed.length }; },
  /** Other people's deposits, so an anonymity set exists. */
  others: ({ count = 3, token = 0, denom_index = 0 }) => { for (let i = 0; i < count; i++) { const t = D.tokens[token]; const tk = c.unhex(t.eth_token); const cm = c.sha256("someone else " + deposits.length); const d = { block: head() - 200 + i, token: t.eth_token, denomIndex: denom_index, commitment: c.hex(cm), leaf: c.sha256(DEP_TAG, cfgId, tk, c.word(BigInt(t.denoms[denom_index])), cm), tx: c.hex(c.sha256("other" + deposits.length)) }; deposits.push(d); d.root = c.rootOf(deposits.map((x) => x.leaf)); } return { deposits: deposits.length }; },
  /** Ethereum moves on by this many blocks. */
  eth_blocks: ({ count }) => { offset += count; return { head: head() }; },
  /** The light client on LEZ is updated to an Ethereum block this old. */
  light_client: ({ age_s = 900 }) => { setAnchor(age_s); return { anchor: anchor.number }; },
  /** The bridge operator posts an update holding every burn so far; it then waits the contest window. */
  update: ({ accepted_ago_s = 0 }) => { pending = { block: lezTip(), at: Math.floor(Date.now() / 1000) - accepted_ago_s }; return pending; },
  /** An update is thrown out before its window ended; the burns in it wait for the next one. */
  cancel_update: () => { pending = null; return { cancelled: true }; },
  /** The contest window is over and the update is finalized on the vault, by default an hour ago: the vault's own delay is over too. */
  finalize: ({ ago_s = 3600 }) => { const fresh = requests.filter((r) => r.exit && !r.exit.recorded && r.exit.block <= pending.block); const first = exitLeaves.length; fresh.forEach((r) => { r.exit.recorded = true; }); const leaves = fresh.map((r) => r.exit.leaf); exitLeaves = [...exitLeaves, ...leaves];
    updates.push({ block: pending.block, ethBlock: head(), root: c.rootOf(exitLeaves), first, leaves, at: Math.floor(Date.now() / 1000) - ago_s, tx: c.hex(c.sha256("update" + updates.length)) }); tip = pending.block; pending = null; return { exits: exitLeaves.length }; },
  /** The payout service finishes: Ethereum pays (the app believes the vault's Released event, not the service). */
  pay: () => { settled.forEach((x) => { x.paid = true; if (!released.includes(x.id)) released.push(x.id); }); return { paid: settled.length }; },
  /** The payout service gives up on what it has; asked again, it starts anew. */
  pay_fail: ({ why = "the payout service ran out of time" }) => { settled.filter((x) => !x.paid).forEach((x) => { x.failed = why; }); return { failed: settled.filter((x) => x.failed).length }; },
  /** The service says that it is paid (someone else sent it); Ethereum doesn't show it yet. */
  say_paid: () => { settled.forEach((x) => { x.said = !x.failed; }); return { said: settled.filter((x) => x.said).length }; },
  /** The release lands on Ethereum. */
  released: ({ nullifier }) => { released.push(nullifier.toLowerCase()); return { released: released.length }; },
  /** LEZ replaces its last `depth` blocks; what they held is put in a later block, or dropped. */
  replace_head: ({ depth = 2, keep = true }) => { const t = lezTip(); const moved = []; for (let n = t - depth + 1; n <= t + 1; n++) { moved.push(...(lezBlocks.get(n) ?? [])); lezBlocks.delete(n); } if (keep && moved.length) lezBlocks.set(t + 2, moved); return { moved: moved.length }; },
};

// ── HTTP ─────────────────────────────────────────────────────────────
const state = () => ({ scenario: S, eth_head: head(), lez_tip: lezTip(), deposits: deposits.length, settled: settled.length, leaks: leaks.length, real_proofs: realProofs, exit_secrets: exitSecrets.size, mine: deposits.filter((d) => d.mine).length, connected, anchor: anchor?.number ?? null, requests: requests.map((r) => ({ request: r.request, kind: r.kind, state: r.state, summary: r.summary })), exits: exitLeaves.length, burns: requests.filter((r) => r.exit).length, update_pending: pending });
// The payout service at its own address (`settle_rpc`), as `docs/PLAN-PAYOUT-SERVICE.md` has it: it takes a proof and its
// eight public values, nothing else. /lez doesn't know these calls, like a public LEZ endpoint.
const nullifiers = new Set(); let realProofs = 0;
const PAYOUT = {
  bridge_settleInfo: () => ({ available: S.settle, reason: S.settle ? null : "The payout service is not set up yet.", accepts: ["receipt"], fee: "0", relayer: "0x" + "d4".repeat(20), vaults: [D.vault], release_image: D.bridge.release_image }),
  bridge_settle: ([b]) => {
    const no = (code, reason, retry = false) => ({ ok: false, code, reason, retry }); if (!S.settle) return no("unavailable", "The payout service is not set up yet.", true);
    if (S.payout_busy) return no("busy", "The payout service is checking another proof; try again shortly.", true);
    if (Object.keys(b).sort().join() !== "journal_hex,receipt_hex,vault") return no("needs_proof", "This bridge never takes your exit secret. Make the release proof on your computer, then send that.");
    const j = c.unhex(b.journal_hex); if (j.length !== 256) return no("bad_request", "expected {vault, receipt_hex, journal_hex}");
    const w = (n) => j.subarray(32 * n, 32 * n + 32); if (!w(0).equals(cfgId) || !w(1).equals(c.rootOf(exitLeaves))) return no("not_recorded", "The bridge's update hasn't recorded this burn yet; try again after the next update.", true);
    // `# helper: real` (deployment `real_proof`): a real receipt, which the helper verified before it wrote it; here only that it is one and holds this journal.
    const r = c.unhex(b.receipt_hex), real = r.length > 100000 && r.includes(j); if (real) realProofs++;
    if (D.real_proof ? !real : r.toString() !== ("TEST ONLY receipt " + c.hex(c.sha256(j))).padEnd(2000, ".")) return no("bad_request", "That is not a release receipt.");
    if (r.length < 1001 || r.length > 348160) return no("bad_request", "That is not a release receipt.");
    const id = c.hex(w(2)); if (!settled.some((x) => x.id === id && !x.failed)) { settled.push({ id, at: Date.now() }); } nullifiers.add(id); log("payout service has", id.slice(0, 12), "for 0x" + w(5).toString("hex").slice(24)); return { ok: true, id, stage: "queued" }; },
  bridge_settleStatus: ([id]) => { const s = settled.filter((x) => x.id === id).at(-1); if (!s) return { ok: false, code: "unknown", reason: "This service has no payout with that id.", retry: false };
    if (s.failed) return { ok: true, id, stage: "failed", text: s.failed, error: s.failed };
    if (s.said && !s.paid) return { ok: true, id, stage: "released", text: "Released on Ethereum (by someone else). The transaction that paid could not be found; the vault itself shows this exit as paid.", tx: null };
    return s.paid ? { ok: true, id, stage: "released", text: "Released on Ethereum.", tx: c.hex(c.sha256("release" + released.indexOf(id))) } : { ok: true, id, stage: "wrapping", text: "Converting the proof for Ethereum (about 7 minutes)." }; },
};
// Every exit secret the wallet gave this app, and every request that carried one anywhere: must stay none.
const exitSecrets = new Set(); const leaks = [];
const watch = (url, raw) => { const low = raw.toLowerCase(); for (const k of exitSecrets) if (low.includes(k)) { leaks.push(url); log("LEAK: an exit secret arrived at", url); } };
function rpc(table, m, name) {
  const { id = 1, method, params = [] } = m;
  if (!table[method]) return { jsonrpc: "2.0", id, error: { code: -32601, message: "Method not found" } };
  try { return { jsonrpc: "2.0", id, result: table[method](params) }; } catch (e) { if (!e.code) log(name, method, "failed:", e.stack ?? e); return { jsonrpc: "2.0", id, error: { code: e.code ?? -32000, message: e.message ?? String(e) } }; }
}
setAnchor(1800);
http.createServer(async (req, res) => {
  let raw = ""; for await (const chunk of req) raw += chunk; watch(req.url, raw);
  const send = (code, v) => { res.writeHead(code, { "content-type": "application/json" }); res.end(typeof v === "string" ? v : JSON.stringify(v)); };
  try {
    const url = req.url.replace(/\/+$/, "") || "/"; const body = raw ? JSON.parse(raw) : {};
    if (url === "/state") return send(200, state());
    if (url === "/set") { for (const k of Object.keys(body)) if (!(k in S)) throw new Error("no such setting: " + k); lezTip(); Object.assign(S, body); log("set", JSON.stringify(body)); return send(200, S); }
    if (url.startsWith("/act/")) { const f = ACT[url.slice(5)]; if (!f) throw new Error("no such action"); const r = f(body); log(url, JSON.stringify(r)); return send(200, r); }
    if (url.startsWith("/names/")) { const f = NAMES[url.slice(7)]; return send(200, f ? f(body) : no("Method not found: " + url.slice(7))); }
    if (url === "/payout") return send(200, Array.isArray(body) ? body.map((m) => rpc(PAYOUT, m, url)) : rpc(PAYOUT, body, url));
    if (url === "/eth" || url === "/lez") {
      const [table, off] = url === "/eth" ? [ETH, S.eth_offline] : [LEZ, S.lez_offline]; if (off) { res.destroy(); return; }
      const wait = url === "/eth" ? S.eth_delay_ms : S.lez_delay_ms; if (wait) await new Promise((r) => setTimeout(r, wait));
      if (url === "/eth" && S.eth_busy) return send(429, { error: "Too many requests" });
      const out = Array.isArray(body) ? body.map((m) => rpc(table, m, url)) : rpc(table, body, url); const text = JSON.stringify(out);
      if (url === "/lez" && text.length > S.lez_max_reply_bytes) return send(200, { jsonrpc: "2.0", id: body.id ?? 1, error: { code: -32008, message: "Response is too big", data: `Exceeded max limit of ${S.lez_max_reply_bytes}` } });
      return send(200, text);
    }
    send(404, { error: "not here" });
  } catch (e) { log("bad request", req.url, e.message); send(400, { error: e.message }); }
}).listen(PORT, "127.0.0.1", () => { log("fake chains on 127.0.0.1:" + PORT, "pid", process.pid); if (process.env.PID_FILE) writeFileSync(process.env.PID_FILE, String(process.pid)); });
