// SPDX-License-Identifier: MIT OR Apache-2.0
//! "Send back to Ethereum" from a public Names Wallet account (`modules/NAMES-SEND-BACK.md`).
//!
//! The person picks one denomination; the bridge page gives a withdraw-to code for the Ethereum
//! wallet they connect there (`withdraw.rs`). This module then:
//! - derives the exit secret `k'` with the wallet's `app_secret` (scope `RFP022/exit`, the context
//!   binding the recipient and the max relay fee) and keeps only its index, never `k'`;
//! - builds the burn (`BurnWithNotice` to the bridge's config, memo `E`) as the relayed call the
//!   Names Wallet signs and the bridge's relay pays for (golden vector `testdata/public-burn-v1.json`);
//! - follows it: the burn's block on LEZ, the exit leaf in the vault's `StateUpdated` logs (the tree
//!   rebuilt and checked against `exitCount()`/`exitRoot()`), the release proof the person's computer
//!   makes (a helper this module starts; it never proves itself), the Groth16 seal (checked with a
//!   read-only `verify` on the vault's verifier), the one-hour delay, the release;
//! - gives the release code the page sends `release` with.
//!
//! No reply carries `k'`. It is in memory only while `E` is computed, and on a prover's stdin, or
//! (the stand-in `send_back_witness`) in a mode-600 file the owner hands to his own prover run.

use crate::config::Deployment;
use crate::eth::{self, Words};
use crate::jobs::Spec;
use crate::lez;
use crate::util::{self, format_amount, hex0x, hex32, now_ms, sha256, to_hex, units};
use crate::wallet::{self, Values};
use crate::withdraw::{self, ReleaseCode, WithdrawTo};
use crate::Bridge;
use serde_json::{json, Value};
use std::path::PathBuf;

/// keccak256("RFP022/exit-leaf/v1"): BridgeVault.EXIT_LEAF_TAG.
pub const EXIT_LEAF_TAG: [u8; 32] = [
    0x22, 0x01, 0x87, 0x42, 0xad, 0x60, 0x28, 0xfd, 0xa6, 0xcb, 0x07, 0x26, 0xaf, 0xaa, 0xe9, 0x0e, 0xa2, 0x0d, 0xff, 0x3c, 0xef, 0x6b, 0x1e, 0xc5, 0xb3,
    0xc1, 0x4f, 0x85, 0x6d, 0x76, 0xc5, 0x9c,
];
pub const PAGE_LINK: &str = "https://nameswallet.app/bridge/#withdraw";
/// What the wallet shows before an exit secret goes to the bridge's settlement service.
pub const SETTLE_CONSENT: &str = "This wallet has no proof helper, so the bridge's service will make the proof: it learns which burn pays which Ethereum address.";
pub const PRIVACY_LINE: &str = "A public burn publishes this account, the amount and an exit commitment; the Ethereum address stays hidden until the release.";
/// Measured: the release proof, 36K cycles, 20.7 s on an M4 CPU, under 1 GB (RUNBOOK §14).
pub const PROOF_S: u64 = 21;
pub const PROOF_PEAK_MB: u64 = 1000;
/// The relayed burn's transaction is about this many bytes besides its message (two signers,
/// sized for LEZ v0.4.0's rotating `WitnessEntry` format).
const WIRE_OVERHEAD: u64 = 600;
/// LEZ blocks a status poll reads at most while it looks for the burn (15 s blocks: 40 is 10 min).
const SCAN_PER_POLL: u64 = 1000;
/// Blocks read at once before a burn is proposed or sent (30 range reads, about 12 h of chain).
const SCAN_MAX: u64 = 3000;
/// LEZ blocks that must pass (alongside [`BURN_PATIENCE_MS`]) after an ambiguous burn post before
/// assuming it did not land and cannot land (about 5 × 15 s = 75 s).
pub(crate) const BURN_PATIENCE_BLOCKS: u64 = crate::relayed::CONFIRM_PATIENCE_BLOCKS;
pub(crate) const BURN_PATIENCE_MS: u64 = crate::relayed::CONFIRM_PATIENCE_MS;
pub(crate) const MAX_BURN_AMBIGUOUS_ROUNDS: u32 = crate::relayed::MAX_AMBIGUOUS_ROUNDS;
/// Ethereum blocks that must pass (alongside [`SETTLE_PATIENCE_MS`]) after an ambiguous
/// `bridge_settle` post before assuming it did not land (about 6 × 12 s = 72 s).
pub(crate) const SETTLE_PATIENCE_BLOCKS: u64 = 6;
pub(crate) const SETTLE_PATIENCE_MS: u64 = crate::relayed::CONFIRM_PATIENCE_MS;
pub(crate) const MAX_SETTLE_AMBIGUOUS_ROUNDS: u32 = crate::relayed::MAX_AMBIGUOUS_ROUNDS;
const SETTLE_AMBIGUOUS_WAIT_TEXT: &str = "The LEZ settlement service didn't confirm the hand-off; waiting for Ethereum to show whether it landed before trying again.";
const SETTLE_AMBIGUOUS_CAPPED_TEXT: &str = "The LEZ settlement service did not confirm the hand-off after several tries, so this app stopped re-posting and is still watching Ethereum in case an earlier send lands. Try again later.";
const EARLIER_BURN_MAY_LAND: &str = "Nothing new was sent, but an earlier send may still land: check your holdings (or wait a few minutes) before starting a new send-back.";

pub fn exit_leaf(cfg: &[u8; 32], token: &[u8; 20], denom: u128, e: &[u8; 32]) -> [u8; 32] {
    sha256(&[&EXIT_LEAF_TAG, cfg, token, &wallet::u256(denom), e])
}

/// borsh(token `Message::BurnWithNotice { definition, amount, notify: Actor(config PDA, bridge), memo: E }`):
/// variant 10, the definition, the amount (u128 LE), the actor (account, program), the memo.
pub fn burn_message(definition: &[u8; 32], amount: u128, bridge: &[u8; 32], e: &[u8; 32]) -> Vec<u8> {
    let mut m = vec![10u8];
    m.extend_from_slice(definition);
    m.extend_from_slice(&amount.to_le_bytes());
    m.extend_from_slice(&lez::pda(bridge, &lez::CONFIG_SEED));
    m.extend_from_slice(bridge);
    m.extend_from_slice(e);
    m
}

/// `propose_relayed_call`'s `call_json` for the burn: the burner's actor of the token program is
/// the root; the definition and the bridge's config (by seed) are the declared actors; the relay pays.
pub fn burn_call(token_program: &[u8; 32], definition: &[u8; 32], bridge: &[u8; 32], message: &[u8], payer: &str, gas_limit: u64, max_fee: u128) -> Value {
    let (tp, b) = (lez::b58(token_program), lez::b58(bridge));
    json!({
        "program": tp,
        "message": to_hex(message),
        "accounts": [
            { "account": lez::b58(definition), "program": tp },
            { "seed": to_hex(&lez::CONFIG_SEED), "of": b, "program": b },
        ],
        "fee": { "payer": format!("Public/{}", payer.trim_start_matches("Public/")), "gas_limit": gas_limit, "tip": "0", "max_fee": max_fee.to_string() },
        "privacy": "bridge_public_burn",
    })
}

/// `propose_private_call`'s `call_json` for a private burn (`lez-bridge burn --emit-call`):
/// the burner's private actor of the token program is implicit (the wallet adds it); the
/// definition and the bridge's config PDA (by seed) are declared; no openings; the wallet pays
/// the fee under `max_fee`; the burned denomination is the sole declared debit.
pub fn private_burn_call(token_program: &[u8; 32], definition: &[u8; 32], bridge: &[u8; 32], amount: u128, e: &[u8; 32], max_fee: u128) -> Value {
    let (tp, b, def) = (lez::b58(token_program), lez::b58(bridge), lez::b58(definition));
    let message = burn_message(definition, amount, bridge, e);
    json!({
        "programs": [tp, b],
        "accounts": [
            { "account": def, "program": tp },
            { "seed": to_hex(&lez::CONFIG_SEED), "of": b, "program": b },
        ],
        "message": to_hex(&message),
        "openings": [],
        "fee_payer": "wallet",
        "declared": {
            "max_fee": max_fee.to_string(),
            "debits": [
                { "asset": def, "amount": amount.to_string() },
            ],
        },
    })
}

/// The 256-byte journal `release` checks: `abi.encode(cfgId, root, nullifier, token, denom, recipient, relayer, relayFee)`.
#[allow(clippy::too_many_arguments)]
pub fn release_journal(cfg: &[u8; 32], root: &[u8; 32], nf: &[u8; 32], token: &[u8; 20], denom: u128, recipient: &[u8; 20], relayer: &[u8; 20], fee: u128) -> Vec<u8> {
    [*cfg, *root, *nf, eth::word_address(token), wallet::u256(denom), eth::word_address(recipient), eth::word_address(relayer), wallet::u256(fee)].concat()
}

/// `verify(bytes seal, bytes32 imageId, bytes32 journalDigest)` call data.
pub fn verify_calldata(seal: &[u8], image: &[u8; 32], digest: &[u8; 32]) -> Vec<u8> {
    let mut d = util::selector("verify(bytes,bytes32,bytes32)").to_vec();
    d.extend(eth::word_u64(0x60));
    d.extend(image);
    d.extend(digest);
    d.extend(eth::word_u64(seal.len() as u64));
    d.extend(seal);
    d.resize(d.len() + (32 - seal.len() % 32) % 32, 0);
    d
}

/// One `StateUpdated(bytes32 prevState, bytes32 newState, bytes32 exitRoot, uint64 firstExitIndex, bytes32[] exitLeaves)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub exit_root: [u8; 32],
    pub first: u64,
    pub leaves: Vec<[u8; 32]>,
    pub block: u64,
    pub tx: String,
}

pub fn update_topic() -> [u8; 32] {
    util::keccak(b"StateUpdated(bytes32,bytes32,bytes32,uint64,bytes32[])")
}

pub fn released_topic() -> [u8; 32] {
    util::keccak(b"Released(bytes32,address,uint32,address,address,uint256)")
}

pub fn parse_update(log: &Value) -> Result<Update, String> {
    let data = util::hex_bytes(log["data"].as_str().unwrap_or_default())?;
    let w = Words(&data);
    let off = w.u64(4)? as usize;
    if off % 32 != 0 {
        return Err("a StateUpdated log with a misaligned array".into());
    }
    let n = w.u64(off / 32)? as usize;
    if n > 4096 {
        return Err("a StateUpdated log with too many leaves".into());
    }
    let leaves = (0..n).map(|k| w.word(off / 32 + 1 + k)).collect::<Result<Vec<_>, _>>()?;
    let block = log["blockNumber"].as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).ok_or("a log without a block number")?;
    Ok(Update { exit_root: w.word(2)?, first: w.u64(3)?, leaves, block, tx: log["transactionHash"].as_str().unwrap_or_default().to_owned() })
}

/// The root of the first `n` leaves of the exit tree.
pub fn root_of(leaves: &[[u8; 32]]) -> [u8; 32] {
    match leaves.len() {
        0 => crate::relayed::zero_hashes()[32],
        n => crate::relayed::merkle_root(&leaves[n - 1], (n - 1) as u64, &crate::relayed::merkle_path(leaves, n - 1)),
    }
}

/// Every exit leaf in order, from the updates, each batch's root checked; refused if the list is
/// short of `count` or doesn't give `root` (AGENTS.md: never a short set).
pub fn exit_tree(updates: &[Update], count: u64, root: &[u8; 32]) -> Result<Vec<[u8; 32]>, String> {
    exit_tree_typed(updates, count, root, false).map_err(|e| e.message)
}

/// Typed version of [`exit_tree`]: marks short/gapped exit-leaf sets as transient while fallback
/// providers exist, and shows the "choose another in Settings" guidance only when no fallbacks exist.
pub fn exit_tree_typed(
    updates: &[Update],
    count: u64,
    root: &[u8; 32],
    has_fallbacks: bool,
) -> Result<Vec<[u8; 32]>, eth::VaultReadError> {
    let mut all: Vec<[u8; 32]> = Vec::new();
    let mut ups = updates.to_vec();
    ups.sort_by_key(|u| (u.first, u.block));
    for u in &ups {
        if u.leaves.is_empty() {
            continue;
        }
        if u.first != all.len() as u64 {
            let message = if has_fallbacks {
                format!(
                    "the vault's update logs skip exit leaves (an update starts at {} after {}); trying again",
                    u.first,
                    all.len()
                )
            } else {
                format!(
                    "the vault's update logs skip exit leaves (an update starts at {} after {}); choose another Ethereum RPC in Settings",
                    u.first,
                    all.len()
                )
            };
            return Err(eth::VaultReadError { message, short_read: true, transient: has_fallbacks });
        }
        all.extend(&u.leaves);
        if root_of(&all) != u.exit_root {
            return Err(eth::VaultReadError {
                message: "the exit tree as rebuilt here does not give an update's own root; nothing was changed".into(),
                short_read: false,
                transient: false,
            });
        }
    }
    if (all.len() as u64) != count || root_of(&all) != *root {
        let message = if has_fallbacks {
            format!(
                "the Ethereum RPC returned {} of the vault's {count} exit leaves; trying again",
                all.len()
            )
        } else {
            format!(
                "the Ethereum RPC returned {} of the vault's {count} exit leaves; choose another in Settings",
                all.len()
            )
        };
        return Err(eth::VaultReadError { message, short_read: true, transient: has_fallbacks });
    }
    Ok(all)
}

fn stage_text(stage: &str) -> &'static str {
    match stage {
        "planned" => "Ready to send back: approve the burn in your Names Wallet.",
        "approve" => "Waiting for you in the Names app.",
        "burning" => "Sent; waiting for its block on the bridge test network (about 15 s).",
        "checking" => "Burn is in a block; checking its result.",
        "reverted" => "The burn was included but did not apply: nothing was burned, your tokens are still in your account. Start a new send-back.",
        "burned" => "Burned. Waiting for Ethereum to record it: the bridge operator posts updates by hand today.",
        "recorded" => "Recorded on Ethereum. Make the release proof (about 20 s on this computer).",
        "proving" => "Making the release proof on this computer (about 20 s).",
        "proved" => "Proof made. Waiting for its Ethereum wrapper (about 3 min, by the bridge operator today).",
        "wrapped" => "Proof ready. Waiting for the vault's one-hour delay.",
        "releasable" => "Ready: copy the release code into the bridge page and press Release.",
        "released" => "Released on Ethereum.",
        _ => "",
    }
}

/// Said with an address pasted instead of the page's code (the page proves the wallet controls the
/// address; a pasted one can't).
pub const ADDRESS_WARNING: &str = "Withdrawals to a wrong address can't be recovered.";
/// Plain note shown when the LEZ endpoint fails transiently during a send-back poll or pre-send check.
pub const SLOW_ENDPOINT_NOTE: &str = "The LEZ endpoint is slow; trying again at the next check";
/// Plain message when a send-back's exit root is recorded in logs, but the vault still answers 0 for `releasableAt`.
pub(crate) const VAULT_ROOT_UNKNOWN_WAIT_TEXT: &str = "The Ethereum vault has not seen this exit root yet; the wait starts once the exit can be released. Nothing was sent.";
/// Plain note when a send-back waits on the Ethereum vault check because the LEZ endpoint does not
/// serve `getTransactionReceipt` (bridge with an `L1SigGate` committee gate).
pub const RECEIPT_UNSUPPORTED_NOTE_GATE: &str =
    "This LEZ network doesn't report whether a transaction applied, so the app waits for Ethereum to record the burn.";
/// Plain note when a send-back waits on the Ethereum vault check because the LEZ endpoint does not
/// serve `getTransactionReceipt` on a bridge without a committee gate (v5 and older).
pub const RECEIPT_UNSUPPORTED_NOTE_NO_GATE: &str =
    "This LEZ network doesn't report whether a transaction applied, so the app waits for Ethereum to record the burn. On this bridge, a burn that didn't apply stays at this step.";
/// Plain note when a checking send-back has no `burn_tx` (rebuilt by recovery or found by
/// scanning after an ambiguous post) on a bridge with a committee gate.
pub const NO_BURN_TX_NOTE_GATE: &str =
    "The app waits for Ethereum to record the burn.";
/// Plain note when a checking send-back has no `burn_tx` (rebuilt by recovery or found by
/// scanning after an ambiguous post) on a bridge without a committee gate (v5 and older).
pub const NO_BURN_TX_NOTE_NO_GATE: &str =
    "The app waits for Ethereum to record the burn. On this bridge, a burn that didn't apply stays at this step.";

enum SendBackOutage {
    BackedOff { net: String, wait_s: u64 },
    LezSlow,
    LezBusy(Option<u64>),
    LezOutage(Option<u64>),
    BurnAmbiguous,
    BurnAmbiguousCapped,
    BurnAmbiguousWatch(String),
    EthOutage,
    VaultRootUnknown,
    Other(String),
}

enum BurnSeen {
    NotSeen,
    Checking(u64),
    Burned(u64),
    Reverted(u64),
}

enum BurnAmbiguity {
    Landed(u64),
    Checking(u64),
    Reverted(u64),
    Wait,
    Capped,
    ClearToRetry,
}

impl SendBackOutage {
    fn from_lez_problem(p: lez::Problem) -> Self {
        if p.code == "rate_limited" || p.code == "relay_busy" {
            Self::LezBusy(p.retry_after)
        } else if p.is_transient() {
            Self::LezSlow
        } else if crate::retry::is_lez_outage(&p) {
            Self::LezOutage(p.retry_after)
        } else {
            Self::Other(crate::retry::plain_lez_problem(&p))
        }
    }

    fn into_user_err(self) -> String {
        match self {
            Self::BackedOff { net, wait_s } => crate::retry::plain_outage_note(&net, Some(wait_s)),
            Self::LezSlow => SLOW_ENDPOINT_NOTE.to_owned(),
            Self::LezBusy(_) => lez::BUSY_TEXT.to_owned(),
            Self::LezOutage(wait_s) => crate::retry::plain_outage_note(crate::retry::LEZ_NETWORK, wait_s),
            Self::BurnAmbiguous => crate::retry::plain_burn_ambiguous_wait_note(None),
            Self::BurnAmbiguousCapped => crate::retry::plain_burn_ambiguous_capped_note(None),
            Self::BurnAmbiguousWatch(msg) => msg,
            Self::EthOutage => crate::retry::plain_outage_note(crate::retry::ETH_NETWORK, None),
            Self::VaultRootUnknown => "The Ethereum vault has not seen this exit root yet; try again in a moment.".to_owned(),
            Self::Other(e) => e,
        }
    }
}

impl Bridge {
    fn sb_dir(&self, id: &str) -> PathBuf {
        self.data.join("send-back").join(id)
    }

    fn sb_all(&self) -> Result<Vec<Value>, String> {
        let s = self.store();
        let mut all = s.load()?;
        let mut changed = false;
        if let Some(list) = all["send_backs"].as_array_mut() {
            for rec in list.iter_mut() {
                // Legacy round 29-30 burn records had `burn_may_have_posted = true` without
                // `burn_posted_at` (or `burn_nonce_account`). Stamp `now` and the current tip
                // once on load so the normal patience window applies instead of waiting forever.
                if rec["burn_may_have_posted"] == true && rec["burn_posted_at"].is_null() {
                    let now = crate::retry::clock::now_ms();
                    let tip = self
                        .sb_dep(rec)
                        .ok()
                        .and_then(|d| self.lez_rpc_for(&d).ok())
                        .and_then(|rpc| {
                            rpc.call("getLastBlockId", json!([]))
                                .and_then(|v| lez::parse_tip_height(&v))
                                .ok()
                        })
                        .or_else(|| rec["scanned_to"].as_u64());
                    rec["burn_posted_at"] = json!(now);
                    if rec["burn_ambiguous_at"].is_null() {
                        rec["burn_ambiguous_at"] = json!(now);
                    }
                    if let Some(blk) = tip {
                        if rec["burn_post_block"].is_null() {
                            rec["burn_post_block"] = json!(blk);
                        }
                        if rec["burn_ambiguous_block"].is_null() {
                            rec["burn_ambiguous_block"] = json!(blk);
                        }
                    }
                    changed = true;
                }
            }
        }
        if changed {
            s.save(&all)?;
        }
        Ok(all["send_backs"].as_array().cloned().unwrap_or_default())
    }

    fn sb_get(&self, id: &str) -> Result<Value, String> {
        self.sb_all()?.into_iter().find(|s| s["id"] == id).ok_or_else(|| format!("there is no send-back {id} on this computer"))
    }

    pub(crate) fn sb_get_pub(&self, id: &str) -> Result<Value, String> {
        self.sb_get(id)
    }

    fn sb_put(&self, rec: &Value) -> Result<(), String> {
        let s = self.store();
        let mut all = s.load()?;
        if !all["send_backs"].is_array() {
            all["send_backs"] = json!([]);
        }
        let list = all["send_backs"].as_array_mut().unwrap();
        match list.iter_mut().find(|x| x["id"] == rec["id"]) {
            Some(x) => *x = rec.clone(),
            None => list.push(rec.clone()),
        }
        s.save(&all)
    }

    pub(crate) fn sb_put_pub(&self, rec: &Value) -> Result<(), String> {
        self.sb_put(rec)
    }

    pub(crate) fn sb_view_pub(&self, rec: &Value) -> Value {
        self.sb_view(rec)
    }

    /// The deployment a send-back was planned on (kept with it): every later step reads that
    /// vault and that bridge, whichever bridge is chosen for new ones now. A record from before
    /// deployments were kept with it is read on the current one.
    pub(crate) fn sb_dep(&self, r: &Value) -> Result<Deployment, String> {
        let name = r["deployment"].as_str().unwrap_or_default();
        if name.is_empty() {
            return Ok(self.deployment().clone());
        }
        self.deployment_named(name).ok_or_else(|| {
            format!("This send-back was made on \"{name}\", a bridge this app doesn't list any more (Settings → Bridge), so it can't be read. Nothing was read; add that bridge again from its code.")
        })
    }

    fn sb_ready(&self, d: &Deployment) -> Result<(), String> {
        if d.release != "proof" {
            return Err(format!(
                "{} can't pay out on Ethereum, so a burn here would destroy the tokens: sending back is off for this bridge. {}",
                d.label, d.release_note
            ));
        }
        Ok(())
    }

    /// `send_back_link()`: the page link the wallet copies, and whether this bridge can send back.
    pub(crate) fn send_back_link_now(&self) -> Value {
        let d = self.deployment();
        let ready = self.sb_ready(d);
        json!({ "link": PAGE_LINK, "deployment": d.name, "vault": util::checksum_address(&d.vault), "chain_id": d.chain_id,
                "available": ready.is_ok(), "why": ready.err() })
    }

    /// A withdraw-to code, or a plain Ethereum address (EIP-55 checksummed), which becomes the code
    /// the page would make for it on this deployment's chain and vault (relay-fee choice 0).
    fn sb_decode(&self, code: &str, d: &Deployment) -> Result<WithdrawTo, Value> {
        if withdraw::looks_like_address(code) {
            return withdraw::withdraw_to_for_address(d.chain_id, &d.vault, code).map_err(|e| json!({ "code": format!("bad_address:{}", e.code), "message": e.message }));
        }
        let w = withdraw::decode_withdraw_to(&withdraw::from_input(code)).map_err(|e| json!({ "code": format!("bad_code:{}", e.code), "message": e.message }))?;
        if w.chain_id != d.chain_id {
            return Err(json!({ "code": "other_chain", "message": format!("This code is for chain {}, not {} (this bridge's).", w.chain_id, d.chain_id) }));
        }
        if w.vault != d.vault {
            return Err(json!({ "code": "other_vault", "message": "This code is for another bridge vault: open the bridge page from this wallet's link again." }));
        }
        Ok(w)
    }

    /// `send_back_check(code)`: what a withdraw-to code (or a pasted Ethereum address) says, with
    /// the four words. No wallet call.
    pub(crate) fn send_back_check_now(&self, code: &str) -> Value {
        let w = match self.sb_decode(code, self.deployment()) {
            Ok(w) => w,
            Err(e) => return json!({ "ok": false, "error": e }),
        };
        let mut warnings = Vec::new();
        if let Ok(eth) = self.eth_for(w.chain_id) {
            if eth.code_len(&w.recipient).is_ok_and(|n| n > 0) {
                warnings.push("This address is a contract. It must be able to receive the token: the recipient is fixed when you send back.");
            }
        }
        let addr = util::checksum_address(&w.recipient);
        let by_address = withdraw::looks_like_address(code);
        // A pasted (or remembered) address: what it shows of its past, through this module's own
        // Sepolia RPC (owner, 2026-11-16: a warning, never a block). Only transactions SENT from it
        // and its balance: one that only received and was emptied by someone else looks the same
        // as an unused one. The page's code route checks the same through the connected wallet.
        let history = if !by_address {
            Value::Null
        } else {
            match self.eth_for(w.chain_id).and_then(|e| e.history(&w.recipient)) {
                Ok((sent, bal)) => json!({ "checked": true, "sent": sent, "balance": bal.to_string(), "balance_text": format!("{} ETH", format_amount(bal, 18)) }),
                Err(_) => json!({ "checked": false }),
            }
        };
        json!({ "ok": true, "recipient": addr, "recipient_short": format!("{}…{}", &addr[..6], &addr[addr.len() - 4..]),
                // The address in two halves, to read back; the route it came by; the code it is
                // (the page's code for this address: what the plan, the burn and the release use).
                "recipient_halves": [&addr[..22], &addr[22..]], "route": if by_address { "address" } else { "code" }, "code": w.encode(),
                "address_warning": if by_address { Value::from(ADDRESS_WARNING) } else { Value::Null }, "history": history,
                "words": crate::compare::words(&w.digest()), "words_text": crate::compare::words_text(&w.digest()),
                "fee_choice": w.fee_choice, "chain_id": w.chain_id, "vault": util::checksum_address(&w.vault), "warnings": warnings })
    }

    /// The vault's exit tree and its updates (logs since the vault's creation, checked complete).
    fn sb_updates(&mut self, d: &Deployment) -> Result<(Vec<Update>, Vec<[u8; 32]>), String> {
        self.sb_updates_typed(d).map_err(|e| e.message)
    }

    pub(crate) fn sb_updates_typed(&mut self, d: &Deployment) -> Result<(Vec<Update>, Vec<[u8; 32]>), eth::VaultReadError> {
        let mut span_hints = self.relayed.log_reader.chain_span_hints(d.chain_id);
        let outcome = {
            let eth = self.eth_for(d.chain_id).map_err(eth::VaultReadError::from_eth_err)?;
            let _scope = eth::read_scope(eth.as_ref());
            let primary_key = eth.provider_key();
            let has_fb = eth.has_fallbacks();
            let latest = eth.block("latest").map_err(eth::VaultReadError::from_eth_err)?.number;
            let count = Words(
                &eth.call(&d.vault, &eth::calldata("exitCount()", &[]))
                    .map_err(eth::VaultReadError::from_eth_err)?,
            )
            .u64(0)
            .map_err(eth::VaultReadError::from_eth_err)?;
            let root = Words(
                &eth.call(&d.vault, &eth::calldata("exitRoot()", &[]))
                    .map_err(eth::VaultReadError::from_eth_err)?,
            )
            .word(0)
            .map_err(eth::VaultReadError::from_eth_err)?;
            let topic = update_topic();
            let res = loop {
                span_hints.used_providers.clear();
                let (logs, _learned) = match eth::read_logs_range_with_spans(
                    eth.as_ref(),
                    &d.vault,
                    &topic,
                    d.vault_create_block,
                    latest,
                    &mut span_hints,
                ) {
                    Ok(x) => x,
                    Err(e) => break Err(eth::VaultReadError::from_eth_err(e)),
                };
                let mut ups = Vec::with_capacity(logs.len());
                let mut parse_err = None;
                for l in logs {
                    match parse_update(&l) {
                        Ok(u) => ups.push(u),
                        Err(e) => {
                            parse_err = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = parse_err {
                    break Err(eth::VaultReadError::from_eth_err(e));
                }
                match exit_tree_typed(&ups, count, &root, has_fb) {
                    Ok(leaves) => break Ok((ups, leaves)),
                    Err(err) if err.short_read => {
                        if let Some(short_p) = span_hints.used_providers.first().cloned() {
                            if eth.mark_provider_short(&short_p) {
                                continue;
                            }
                        }
                        break Err(err);
                    }
                    Err(err) => break Err(err),
                }
            };
            (res, primary_key, has_fb)
        };
        let (res, primary_key, has_fb) = outcome;
        self.relayed
            .log_reader
            .apply_chain_span_hints(d.chain_id, &span_hints, &primary_key, has_fb);
        res
    }

    /// Reads the vault's `RelayFeeMenuSet(address indexed token, uint256[][] menus)` log history
    /// from `d.vault_create_block` to `latest`, using `eth::read_logs_range_with_spans` with the
    /// shared span hints and provider fallbacks. Returns a map `token -> TokenMenuHistory`
    /// keeping the latest menu per token and every distinct fee value per denomination in newest-
    /// first order along with whether it sat at a single position across every event that listed
    /// it. Any RPC error or malformed event encoding is returned as `Err` (never silently skipped).
    pub(crate) fn relay_fee_menu_history(
        &mut self,
        d: &Deployment,
    ) -> Result<std::collections::HashMap<[u8; 20], crate::vault::TokenMenuHistory>, String> {
        let mut span_hints = self.relayed.log_reader.chain_span_hints(d.chain_id);
        let outcome = {
            let eth = self.eth_for(d.chain_id)?;
            let _scope = eth::read_scope(eth.as_ref());
            let primary_key = eth.provider_key();
            let has_fb = eth.has_fallbacks();
            let latest = eth.block("latest")?.number;
            let topic = crate::vault::relay_fee_menu_set_topic();
            let res = match eth::read_logs_range_with_spans(
                eth.as_ref(),
                &d.vault,
                &topic,
                d.vault_create_block,
                latest,
                &mut span_hints,
            ) {
                Ok((logs, _learned)) => {
                    let mut events = Vec::with_capacity(logs.len());
                    let mut err = None;
                    for log in &logs {
                        match crate::vault::parse_relay_fee_menu_log(log) {
                            Ok(ev) => events.push(ev),
                            Err(e) => {
                                err = Some(e);
                                break;
                            }
                        }
                    }
                    match err {
                        Some(e) => Err(e),
                        None => Ok(crate::vault::build_relay_fee_menu_history(events)),
                    }
                }
                Err(e) => Err(e),
            };
            (res, primary_key, has_fb)
        };
        let (res, primary_key, has_fb) = outcome;
        self.relayed
            .log_reader
            .apply_chain_span_hints(d.chain_id, &span_hints, &primary_key, has_fb);
        res
    }

    /// `send_back_plan(token, denom_index, account, code)`.
    pub(crate) fn send_back_plan_now(&mut self, token: &str, denom_index: &str, account: &str, code: &str) -> Result<Value, String> {
        // A new send-back goes on the bridge chosen now; it keeps that bridge for good.
        let d = self.deployment().clone();
        self.sb_ready(&d)?;
        let w = match self.sb_decode(code, &d) {
            Ok(w) => w,
            Err(e) => return Ok(json!({ "ok": false, "error": e })),
        };
        if !account.trim().starts_with("Public/") {
            return Err("sending back works from a public account today (Public/<id>); private accounts come later".into());
        }
        let (t, row) = self.token_info(token)?;
        let i: usize = denom_index.trim().parse().map_err(|_| "the denomination index must be a number")?;
        let drow = row["denoms"].get(i).cloned().ok_or_else(|| format!("{} has no denomination {i}", t.symbol))?;
        let denom = units(drow["value"].as_str().unwrap_or(""))?;
        let menu: Vec<u128> = drow["relay_fee_menu"].as_array().map(|m| m.iter().filter_map(|x| units(x["value"].as_str()?).ok()).collect()).unwrap_or_default();
        let fee = match w.fee_choice {
            0 => 0,
            n => *menu.get(n as usize - 1).ok_or_else(|| format!("the vault's relay-fee menu for this amount has {} choice(s); this code asks for choice {n}", menu.len()))?,
        };
        let withdraw_fee = units(drow["withdraw_fee"].as_str().unwrap_or("0")).unwrap_or(0);
        let (acct, written, _) = match self.receive_account(account)? {
            Ok(x) => x,
            Err(needs) => return Ok(needs),
        };
        let cfg = hex32(&d.cfg_id)?;
        let definition = util::lez_account(&t.definition)?;
        let rpc = self.lez_rpc_for(&d).map_err(|r| r.message)?;
        let bridge = util::lez_account(&d.bridge_program)?;
        let show = lez::show_json_detailed(rpc.as_ref(), &bridge).map_err(|e| e.plain)?;
        let entry = show["tokens"].as_array().and_then(|l| l.iter().find(|x| x["definition"] == t.definition.as_str()).cloned()).ok_or("the bridge doesn't list this token")?;
        if show["burn_frozen"] == true || entry["burn_frozen"] == true {
            return Err("sending back is paused on this bridge (its burns are frozen); nothing was done".into());
        }
        let lez_from = rpc
            .call("getLastBlockId", json!([]))
            .and_then(|v| lez::parse_tip_height(&v))
            .map_err(|p| crate::retry::plain_lez_problem(&p))?;
        let held = lez::token_balance(
            lez::account(rpc.as_ref(), &acct)
                .map_err(|p| crate::retry::plain_lez_problem(&p))?
                .as_ref(),
            &d.token_program,
            &definition,
        )?;
        if held < denom {
            return Err(format!("{written} holds {} {}, less than {}", format_amount(held, t.decimals), t.symbol, format_amount(denom, t.decimals)));
        }
        // The index: next unused for (account, context), kept before anything is built and never reused.
        let key = format!("sendback/{written}/{}/{denom}/{}/{fee}", eth::addr_hex(&t.eth_token), eth::addr_hex(&w.recipient));
        let mut st = self.wstate()?;
        let ctx = wallet::exit_context(&cfg, &t.eth_token, denom, &w.recipient, fee);
        let index = match st["exit_next"][&key].as_u64() {
            Some(n) => n,
            None => {
                // No record here (a new install or a restore): find the used indexes from Ethereum,
                // and refuse while LEZ counts burns of this amount that Ethereum hasn't recorded.
                let lez_burns = entry["burns"].get(i).and_then(Value::as_u64).unwrap_or(0);
                let eth_burns = {
                    let eth = self.eth_for(d.chain_id)?;
                    let c = eth.call(&d.vault, &eth::calldata("counters(address,uint256)", &[eth::word_address(&t.eth_token), eth::word_u64(i as u64)]))?;
                    Words(&c).u64(2)?
                };
                if lez_burns > eth_burns {
                    return Err("This wallet has no record of earlier send-backs to this address, and the bridge test network has burns Ethereum hasn't recorded yet. Wait for the next update on Ethereum (the operator posts it), then try again: that way an exit is never made twice.".into());
                }
                let mut leaf_set: Option<std::collections::HashSet<[u8; 32]>> = None;
                let mut first = 0u64;
                let mut last_used: Option<u64> = None;
                loop {
                    let values = match wallet::app_secret(&written, wallet::SCOPE_EXIT, &ctx, wallet::TAG_EXIT, first, wallet::BATCH)? {
                        Values::Pending(req) => return Self::secret_needs_exit(&req),
                        Values::Granted(v) => v,
                    };
                    let set = match &leaf_set {
                        Some(s) => s,
                        None => {
                            let (_, leaves) = self.sb_updates(&d)?;
                            leaf_set.insert(leaves.into_iter().collect())
                        }
                    };
                    let mut round_found = false;
                    for (o, k) in values.iter().enumerate() {
                        let e = wallet::exit_commitment(k, &w.recipient, &t.eth_token, denom, fee, &cfg);
                        if set.contains(&exit_leaf(&cfg, &t.eth_token, denom, &e)) {
                            let idx = first.checked_add(o as u64).ok_or_else(|| "exit key index overflowed".to_owned())?;
                            last_used = Some(idx);
                            round_found = true;
                        }
                    }
                    if !round_found {
                        break;
                    }
                    let Some(next_first) = first.checked_add(wallet::BATCH) else {
                        break;
                    };
                    first = next_first;
                }
                match last_used {
                    Some(u) => u.checked_add(1).ok_or_else(|| "exit key index overflowed".to_owned())?,
                    None => 0,
                }
            }
        };
        let k = match wallet::app_secret(&written, wallet::SCOPE_EXIT, &ctx, wallet::TAG_EXIT, index, 1)? {
            Values::Pending(req) => return Self::secret_needs_exit(&req),
            Values::Granted(v) => v[0],
        };
        let e = wallet::exit_commitment(&k, &w.recipient, &t.eth_token, denom, fee, &cfg);
        let nf = wallet::release_nullifier(&k);
        st["exit_next"][&key] = json!(index + 1);
        self.put_wstate(&st)?;
        let id = format!("sb-{}", &to_hex(&e)[..16]);
        let addr = util::checksum_address(&w.recipient);
        let rec = json!({
            "id": id, "created": now_ms(), "deployment": d.name, "account": written, "symbol": t.symbol, "decimals": t.decimals,
            "eth_token": eth::addr_hex(&t.eth_token), "definition": t.definition, "denom_index": i, "denom": denom.to_string(),
            "recipient": addr, "fee_choice": w.fee_choice, "max_relay_fee": fee.to_string(), "withdraw_fee": withdraw_fee.to_string(),
            "key_index": index, "index_key": key, "exit_commitment": hex0x(&e), "release_nullifier": hex0x(&nf),
            "exit_leaf": hex0x(&exit_leaf(&cfg, &t.eth_token, denom, &e)), "balance_at_plan": held.to_string(), "scanned_to": lez_from,
            "words_text": crate::compare::words_text(&w.digest()), "stage": "planned",
        });
        self.sb_put(&rec)?;
        let mut v = self.sb_view(&rec);
        v["burn"] = self.burn_signable(&d);
        v["settle_offer"] = self.settle_offer(&d);
        Ok(v)
    }

    /// The settlement service as this send-back would use it: `{available, reason, consent_needed,
    /// consent_text}` (consent is needed only without a local prover: the secret would leave).
    fn settle_offer(&self, d: &Deployment) -> Value {
        let info = self.settle_info_raw(d);
        let local = !self.cfg.release_prover.is_empty();
        match info {
            Ok(v) => json!({ "available": v["available"] == true, "reason": v["reason"], "consent_needed": !local, "consent_text": if local { Value::Null } else { json!(SETTLE_CONSENT) },
                             "prove_first": local }),
            Err(p) => {
                let reason = if crate::retry::is_lez_outage(&p) {
                    crate::retry::plain_outage_note(crate::retry::LEZ_NETWORK, p.retry_after)
                } else if p.code == "refused" {
                    "This bridge has no settlement service.".to_owned()
                } else {
                    crate::retry::plain_lez_problem(&p)
                };
                json!({ "available": false, "reason": reason, "consent_needed": !local, "consent_text": if local { Value::Null } else { json!(SETTLE_CONSENT) } })
            }
        }
    }

    /// `bridge_settleInfo`, read at most once a minute per module data folder.
    fn settle_info_raw(&self, d: &Deployment) -> Result<Value, lez::Problem> {
        // A bridge whose code says its endpoint has no settlement service is never asked.
        if d.bridge.is_object() && d.bridge["settle"] == false {
            return Ok(json!({ "available": false, "reason": "This bridge has no settlement service." }));
        }
        static CACHE: std::sync::Mutex<Option<std::collections::HashMap<String, (u64, Value)>>> = std::sync::Mutex::new(None);
        let key = format!("{}|{}", self.data.display(), d.name);
        let now = now_ms();
        if let Some((at, v)) = CACHE.lock().ok().and_then(|g| g.as_ref().and_then(|m| m.get(&key).cloned())) {
            if now.saturating_sub(at) < 60_000 {
                return Ok(v);
            }
        }
        let rpc = self.lez_rpc_for(d).map_err(|r| lez::Problem::new(r.code, r.message))?;
        let v = rpc.call("bridge_settleInfo", json!([]))?;
        if let Ok(mut g) = CACHE.lock() {
            g.get_or_insert_with(Default::default).insert(key, (now, v.clone()));
        }
        Ok(v)
    }

    /// `send_back_settle(id, options)`: hands the send-back to the bridge's settlement service, which
    /// proves (when needed), wraps and releases it; `send_back_status` then follows it. With a local
    /// receipt only the receipt goes (no secret). Without one the exit secret goes, and only with
    /// `{"consent": true}` after the person read [`SETTLE_CONSENT`] (else `needs: "consent"`).
    pub(crate) fn send_back_settle_now(&mut self, id: &str, options: &Value) -> Result<Value, String> {
        let mut r = self.sb_get(id)?;
        if r["stage"] == "released" {
            return self.send_back_status_now(id);
        }
        if r["settle_id"].is_string() && r["settle_failed"] != true {
            return self.send_back_status_now(id);
        }
        if r["root"].is_null() {
            return Err("Ethereum hasn't recorded this burn yet: the bridge's update records it first.".into());
        }
        let d = self.sb_dep(&r)?;
        // Check Ethereum before handing over a receipt or exit secret: if already released on
        // Ethereum (e.g. a previous settle finished before a restart), never send again.
        let eth_err = |e: String| -> String {
            if crate::retry::is_eth_outage(&e) {
                crate::retry::plain_outage_note(crate::retry::ETH_NETWORK, None)
            } else {
                e
            }
        };
        if let Ok(nf) = hex32(r["release_nullifier"].as_str().unwrap_or_default()) {
            let spent = {
                let eth = self.eth_for(d.chain_id).map_err(&eth_err)?;
                Words(&eth.call(&d.vault, &eth::calldata("releaseNullifierSpent(bytes32)", &[nf])).map_err(&eth_err)?)
                    .boolean(0)
                    .map_err(&eth_err)?
            };
            if spent {
                Self::clear_settle_ambiguous(&mut r);
                r["settle_ambiguous_capped"] = Value::Null;
                r["settle_ambiguous_rounds"] = Value::Null;
                self.sb_put(&r)?;
                // Delegate to send_back_status_now so sb_advance marks stage="released" AND
                // records released_tx from Ethereum's Released event log.
                let st = self.send_back_status_now(id)?;
                if st["stage"] == "released" {
                    return Ok(st);
                }
                r["stage"] = json!("released");
                self.sb_put(&r)?;
                return self.send_back_status_now(id);
            }
        }
        // If an earlier bridge_settle call failed ambiguously (timeout, 5xx, garbage, or crash
        // before settle_id was saved), wait until Ethereum shows bounded block + time confirm
        // patience has passed from the ambiguous return (or restart, with a floor of call timeout
        // + SETTLE_PATIENCE_MS since settle_posted_at) without the release nullifier being spent.
        if r["settle_may_have_posted"] == true {
            if r["settle_ambiguous_capped"] == true {
                // Full patience already elapsed and releaseNullifierSpent was just checked unspent:
                // explicit "Try again" starts a fresh round count instead of staying capped forever.
                Self::clear_settle_ambiguous(&mut r);
                r["settle_ambiguous_capped"] = Value::Null;
                r["settle_ambiguous_rounds"] = json!(0);
                self.sb_put(&r)?;
            } else {
                let eth_latest = {
                    let eth = self.eth_for(d.chain_id).map_err(&eth_err)?;
                    eth.block("latest").map_err(&eth_err)?.number
                };
                let now = crate::retry::clock::now_ms();
                let Some(amb_at) = r["settle_ambiguous_at"].as_u64() else {
                    // Restart mid-post: start patience from restart with call-timeout + 75 s floor.
                    r["settle_ambiguous_at"] = json!(now);
                    r["settle_ambiguous_block"] = json!(eth_latest);
                    r["settle_ambiguous_from_restart"] = json!(true);
                    if r["settle_ambiguous_rounds"].as_u64().unwrap_or(0) == 0 {
                        r["settle_ambiguous_rounds"] = json!(1);
                    }
                    self.sb_put(&r)?;
                    return Err(SETTLE_AMBIGUOUS_WAIT_TEXT.to_owned());
                };
                let Some(amb_block) = r["settle_ambiguous_block"].as_u64() else {
                    r["settle_ambiguous_block"] = json!(eth_latest);
                    self.sb_put(&r)?;
                    return Err(SETTLE_AMBIGUOUS_WAIT_TEXT.to_owned());
                };
                let blocks_passed = eth_latest.saturating_sub(amb_block);
                let since_amb_ms = now.saturating_sub(amb_at);
                let restart_floor_ok = if r["settle_ambiguous_from_restart"] == true {
                    r["settle_posted_at"]
                        .as_u64()
                        .map_or(true, |posted| now.saturating_sub(posted) >= crate::lez::RELAY_CALL_TIMEOUT_MS + SETTLE_PATIENCE_MS)
                } else {
                    true
                };
                if blocks_passed < SETTLE_PATIENCE_BLOCKS || since_amb_ms < SETTLE_PATIENCE_MS || !restart_floor_ok {
                    return Err(SETTLE_AMBIGUOUS_WAIT_TEXT.to_owned());
                }
                if r["settle_ambiguous_rounds"].as_u64().unwrap_or(0) as u32 >= MAX_SETTLE_AMBIGUOUS_ROUNDS {
                    r["settle_ambiguous_capped"] = json!(true);
                    self.sb_put(&r)?;
                    return Err(SETTLE_AMBIGUOUS_CAPPED_TEXT.to_owned());
                }
                Self::clear_settle_ambiguous(&mut r);
                self.sb_put(&r)?;
            }
        }
        let info = self.settle_info_raw(&d).map_err(|p| {
            if crate::retry::is_lez_outage(&p) {
                crate::retry::plain_outage_note(crate::retry::LEZ_NETWORK, p.retry_after)
            } else if p.code == "refused" {
                "This bridge has no settlement service.".to_owned()
            } else {
                crate::retry::plain_lez_problem(&p)
            }
        })?;
        if info["available"] != true {
            return Err(info["reason"].as_str().unwrap_or("The bridge's settlement service is not available now.").to_owned());
        }
        let now_s = crate::delay::now_s();
        let rel_at = r["releasable_at"].as_u64().unwrap_or(0);
        if rel_at == 0 && r["root"].is_string() {
            return Err(VAULT_ROOT_UNKNOWN_WAIT_TEXT.to_owned());
        }
        let (delay_state, changed) = crate::delay::ensure_exit_release_after(&mut r, rel_at, now_s)?;
        if changed {
            self.sb_put(&r)?;
        }
        let used_early = if delay_state.early_override {
            false
        } else {
            crate::delay::check_release_gate(&delay_state, options, now_s)?
        };
        let vault = eth::addr_hex(&d.vault);
        let receipt = self.sb_receipt(&r);
        let body = if let Some(p) = receipt["path"].as_str() {
            let rb = std::fs::read(p).map_err(|e| format!("cannot read the receipt: {e}"))?;
            let jh = std::fs::read_to_string(receipt["journal"].as_str().unwrap_or_default()).map_err(|e| format!("cannot read the journal: {e}"))?;
            json!({ "vault": vault, "receipt_hex": to_hex(&rb), "journal_hex": jh.trim().trim_start_matches("0x") })
        } else {
            if !self.cfg.release_prover.is_empty() {
                // A wallet with the helper sends only its receipt: the secret never leaves.
                return Err("This computer has the proof helper: make the proof here first (\"Make the proof\"), then finish on Ethereum.".into());
            }
            if options["consent"] != true {
                return Ok(json!({ "needs": "consent", "request": null, "message": SETTLE_CONSENT }));
            }
            let (k, inputs, leaves) = match self.sb_witness(&r)? {
                Ok(x) => x,
                Err(needs) => return Ok(needs),
            };
            json!({ "vault": vault, "exit": {
                "secret": hex0x(&k), "eth_dest": inputs["eth_dest"], "token": inputs["token"], "denom": inputs["denom"],
                "max_relay_fee": inputs["max_relay_fee"], "cfg_id": inputs["cfg_id"], "index": inputs["index"],
                "leaves": leaves.iter().map(|l| hex0x(l)).collect::<Vec<_>>() } })
        };
        if used_early {
            crate::delay::record_exit_release_early(&mut r, now_s);
        }
        let eth_latest = {
            let eth = self.eth_for(d.chain_id).map_err(&eth_err)?;
            eth.block("latest").map_err(&eth_err)?.number
        };
        // Persist the ambiguous-post marker BEFORE calling bridge_settle so a crash or timeout
        // before settle_id is saved never triggers a blind duplicate hand-off.
        r["settle_may_have_posted"] = json!(true);
        r["settle_posted_at"] = json!(crate::retry::clock::now_ms());
        r["settle_post_block"] = json!(eth_latest);
        r["settle_ambiguous_at"] = Value::Null;
        r["settle_ambiguous_block"] = Value::Null;
        r["settle_ambiguous_from_restart"] = Value::Null;
        self.sb_put(&r)?;
        let rpc = self.lez_rpc_for(&d).map_err(|e| {
            Self::clear_settle_ambiguous(&mut r);
            let _ = self.sb_put(&r);
            e.message
        })?;
        let record_settle_ambiguous = |this: &Self, r: &mut Value| {
            let rounds = r["settle_ambiguous_rounds"].as_u64().unwrap_or(0) as u32 + 1;
            r["settle_ambiguous_rounds"] = json!(rounds);
            r["settle_may_have_posted"] = json!(true);
            r["settle_ambiguous_at"] = json!(crate::retry::clock::now_ms());
            r["settle_ambiguous_from_restart"] = Value::Null;
            r["settle_ambiguous_block"] = this
                .eth_for(d.chain_id)
                .ok()
                .and_then(|eth| eth.block("latest").ok().map(|b| json!(b.number)))
                .unwrap_or(Value::Null);
            let _ = this.sb_put(r);
        };
        let v = match rpc.call("bridge_settle", json!([body])) {
            Ok(v) => v,
            Err(p) => {
                if p.is_not_sent() {
                    Self::clear_settle_ambiguous(&mut r);
                    let _ = self.sb_put(&r);
                    return Err(if p.code == "rate_limited" {
                        lez::BUSY_TEXT.to_owned()
                    } else {
                        crate::retry::plain_outage_note(crate::retry::LEZ_NETWORK, p.retry_after)
                    });
                }
                if crate::retry::is_lez_outage(&p) {
                    // Ambiguous failure: record return time & tip and keep settle_may_have_posted=true.
                    record_settle_ambiguous(self, &mut r);
                    return Err(SETTLE_AMBIGUOUS_WAIT_TEXT.to_owned());
                }
                Self::clear_settle_ambiguous(&mut r);
                let _ = self.sb_put(&r);
                return Err("The LEZ settlement service refused the request. Nothing was handed over.".into());
            }
        };
        let Some(ok) = v.get("ok").and_then(Value::as_bool) else {
            // Unreadable JSON shape: keep settle_may_have_posted=true.
            record_settle_ambiguous(self, &mut r);
            return Err(SETTLE_AMBIGUOUS_WAIT_TEXT.to_owned());
        };
        if !ok {
            Self::clear_settle_ambiguous(&mut r);
            let _ = self.sb_put(&r);
            return Err(format!("{} Nothing was handed over.", v["reason"].as_str().unwrap_or("The settlement service refused it.")));
        }
        let Some(sid) = v["id"].as_str().filter(|s| !s.is_empty()) else {
            // ok:true without settle_id: ambiguous, keep settle_may_have_posted=true.
            record_settle_ambiguous(self, &mut r);
            return Err(SETTLE_AMBIGUOUS_WAIT_TEXT.to_owned());
        };
        Self::clear_settle_ambiguous(&mut r);
        r["settle_ambiguous_capped"] = Value::Null;
        r["settle_ambiguous_rounds"] = Value::Null;
        r["settle_id"] = json!(sid);
        r["settle_failed"] = Value::Null;
        r["settle"] = json!({ "stage": v["stage"], "text": null });
        r["settle_mode"] = json!(if receipt.is_null() { "exit" } else { "receipt" });
        self.sb_put(&r)?;
        self.send_back_status_now(id)
    }

    /// Whether a burn can be signed and paid for now: the Names Wallet lists `relayed_bridge_burn`
    /// in its public config's features, and the bridge's relay says it serves burns.
    fn burn_signable(&self, d: &Deployment) -> Value {
        let names = wallet::names_config().map(|c| c["features"].as_array().is_some_and(|f| f.iter().any(|x| x == "relayed_bridge_burn")));
        let relay = self.relay_info_raw(d).map(|v| v["burns"] == true);
        let why = match (&names, &relay) {
            (Ok(true), Ok(true)) => Value::Null,
            (Ok(false), _) => json!("Your Names Wallet can't sign a burn yet: update the Names app to a version that can send back to Ethereum."),
            (Err(e), _) => json!(format!("Your Names Wallet can't be asked now ({e}).")),
            (_, Ok(false)) => json!("The bridge's relay doesn't pay for burns yet; try again later."),
            (_, Err(p)) => {
                let msg = if p.code == "no_relay" {
                    p.message.clone()
                } else if crate::retry::is_lez_outage(p) {
                    crate::retry::plain_outage_note(crate::retry::LEZ_NETWORK, p.retry_after)
                } else {
                    crate::retry::plain_lez_problem(p)
                };
                json!(format!("The bridge's relay can't be reached now: {msg}"))
            }
        };
        json!({ "can_sign": why.is_null(), "why": why })
    }

    /// The relay's `bridge_relayInfo`, read at most once a minute per module data folder (the
    /// endpoint counts it in the relay's own small bucket).
    fn relay_info_raw(&self, d: &Deployment) -> Result<Value, lez::Problem> {
        static CACHE: std::sync::Mutex<Option<std::collections::HashMap<String, (u64, Value)>>> = std::sync::Mutex::new(None);
        let key = format!("{}|{}", self.data.display(), d.name);
        let now = now_ms();
        if let Some((at, v)) = CACHE.lock().ok().and_then(|g| g.as_ref().and_then(|m| m.get(&key).cloned())) {
            if now.saturating_sub(at) < 60_000 {
                return Ok(v);
            }
        }
        let rpc = self.lez_rpc_for(d).map_err(|r| lez::Problem::new(r.code, r.message))?;
        let v = rpc.call("bridge_relayInfo", json!([]))?;
        if let Ok(mut g) = CACHE.lock() {
            g.get_or_insert_with(Default::default).insert(key, (now, v.clone()));
        }
        Ok(v)
    }

    pub(crate) fn secret_needs_exit(req: &Value) -> Result<Value, String> {
        wallet::needs("secret", req, "Approve \"RFP022/exit\" in the Names app: your wallet makes this app's exit secrets from your account, so a send-back can be released after you restore the wallet.")
    }

    /// Reads `releaseNullifierSpent(bytes32)` on the deployment's Ethereum vault.
    pub(crate) fn release_nullifier_spent(&self, d: &Deployment, nf: &[u8; 32]) -> Result<bool, String> {
        let eth = self.eth_for(d.chain_id)?;
        let raw = eth.call(&d.vault, &eth::calldata("releaseNullifierSpent(bytes32)", &[*nf]))?;
        Words(&raw).boolean(0)
    }

    /// What every reply shows of a send-back (public facts only).
    fn sb_view(&self, r: &Value) -> Value {
        let dec = r["decimals"].as_u64().unwrap_or(18) as u8;
        let n = |k: &str| units(r[k].as_str().unwrap_or("0")).unwrap_or(0);
        let receive = n("denom").saturating_sub(n("withdraw_fee")).saturating_sub(n("max_relay_fee"));
        let sym = r["symbol"].as_str().unwrap_or("");
        let stage = r["stage"].as_str().unwrap_or("planned");
        let now_s = crate::delay::now_s();
        let delay_state = crate::delay::read_exit_release_delay(r);
        let overridden = r["claim_early"] == true;
        let vault_at = r["releasable_at"].as_u64().filter(|&t| t > 0);
        let text = if stage == "checking" {
            let no_receipt_lookup = r["burn_receipt_unsupported"] == true
                || !r["burn_tx"].as_str().is_some_and(|s| !s.is_empty());
            match (r["burn_block"].as_u64(), r["burn_check_vault"] == true, no_receipt_lookup) {
                (Some(b), true, true) => format!(
                    "Burn is in block {b}; checking its result (waiting for Ethereum's next bridge update)."
                ),
                (Some(b), true, false) => format!(
                    "Burn is in block {b}; checking its result (waiting for the receipt or Ethereum's next bridge update)."
                ),
                (Some(b), false, _) => format!("Burn is in block {b}; checking its result."),
                (None, true, true) => {
                    "Burn is in a block; checking its result (waiting for Ethereum's next bridge update).".to_owned()
                }
                (None, true, false) => "Burn is in a block; checking its result (waiting for the receipt or Ethereum's next bridge update).".to_owned(),
                (None, false, _) => stage_text(stage).to_owned(),
            }
        } else if stage == "wrapped" && vault_at.is_none() {
            "Proof ready. The Ethereum vault has not seen this exit root yet.".to_owned()
        } else if stage == "wrapped" && !overridden {
            if let Some(st) = &delay_state {
                if vault_at.is_some_and(|va| now_s >= va) && st.waiting(now_s) {
                    format!(
                        "Proof ready. Waiting random privacy delay until {} (in {}). {}",
                        crate::delay::format_utc_time(st.ready_at),
                        util::duration_text(st.remaining_s(now_s)),
                        crate::delay::RELEASE_DELAY_WHY
                    )
                } else {
                    stage_text(stage).to_owned()
                }
            } else {
                stage_text(stage).to_owned()
            }
        } else {
            stage_text(stage).to_owned()
        };
        let mut pchoices = json!({ "flow": "redeem", "public_account": true });
        if n("max_relay_fee") == 0 {
            pchoices["self_relay"] = Value::from(true);
        }
        if overridden {
            pchoices["claim_early"] = Value::from(true);
        }
        let privacy_report = crate::privacy::report(&pchoices).unwrap_or(Value::Null);
        let mut out = json!({
            "id": r["id"], "stage": stage, "text": text, "account": r["account"], "symbol": sym,
            "amount_text": format!("{} {sym}", format_amount(n("denom"), dec)), "receive_text": format!("{} {sym}", format_amount(receive, dec)),
            "relay_fee_text": format!("{} {sym}", format_amount(n("max_relay_fee"), dec)), "fee_from": r.get("fee_from").cloned().unwrap_or(Value::Null), "recipient": r["recipient"], "words_text": r["words_text"], "words_note": r.get("words_note").cloned().unwrap_or(Value::Null),
            "exit_commitment": r["exit_commitment"], "burn_tx": r["burn_tx"], "burn_block": r["burn_block"], "leaf_index": r["leaf_index"],
            "root": r["root"], "releasable_at": vault_at,
            "release_after": delay_state.as_ref().map(|s| s.ready_at),
            "release_delay": delay_state.as_ref().map_or(Value::Null, |s| s.to_release_json(now_s)),
            "claim_early_override": overridden,
            "seal": r["seal"].is_string(), "released_tx": r["released_tx"],
            "fee_payer": "The bridge's relay pays the LEZ fee: your account needs no LEZ.", "privacy": PRIVACY_LINE, "privacy_report": privacy_report, "created": r["created"],
            "prover_set": !self.cfg.release_prover.is_empty(), "prove_error": r["prove_error"], "receipt": self.sb_receipt(r),
            "settle_id": r["settle_id"], "settle": r["settle"], "settle_note": r["settle_note"],
            // The bridge this send-back was made on, which it keeps (Settings → Bridge chooses only new ones).
            "deployment": self.sb_dep(r).ok().map(|d| self.deployment_view(&d)),
        });
        if stage == "checking" {
            if let Some(msg) = r["burn_check_note"].as_str().filter(|s| !s.is_empty()) {
                out["note"] = json!(msg);
            }
        }
        out
    }

    /// The release receipt this computer holds for a send-back (the wrap's input; no secret in it),
    /// with the release digest, or null.
    fn sb_receipt(&self, r: &Value) -> Value {
        let dir = self.sb_dir(r["id"].as_str().unwrap_or_default());
        for d in [dir.clone(), dir.join("run/prove")] {
            if d.join("receipt.bin").exists() {
                let digest = std::fs::read_to_string(d.join("journal.sha256")).ok().map(|s| s.trim().to_owned());
                return json!({ "path": d.join("receipt.bin").display().to_string(), "journal": d.join("journal.hex").display().to_string(), "digest": digest });
            }
        }
        Value::Null
    }

    /// `send_back_build(id)`: the relayed call the Names Wallet signs (pure apart from the relay's caps).
    pub(crate) fn send_back_build_now(&self, id: &str) -> Result<Value, String> {
        let r = self.sb_get(id)?;
        let d = self.sb_dep(&r)?;
        self.sb_ready(&d)?;
        let rpc = self.lez_rpc_for(&d).map_err(|e| e.message)?;
        let raw_info = self
            .relay_info_raw(&d)
            .map_err(|p| crate::retry::plain_lez_problem(&p))?;
        let info = lez::parse_relay_info(&raw_info).map_err(|p| crate::retry::plain_lez_problem(&p))?;
        let (bridge, tp, def) = (util::lez_account(&d.bridge_program)?, util::lez_account(&d.token_program)?, util::lez_account(r["definition"].as_str().unwrap_or_default())?);
        let e = hex32(r["exit_commitment"].as_str().unwrap_or_default())?;
        let message = burn_message(&def, units(r["denom"].as_str().unwrap_or("0"))?, &bridge, &e);
        // The relay's own caps, as for a claim: the gas limit is its max_gas, and the reserve at
        // today's base fees must fit under its max fee.
        let (exec, stor) = crate::relayed::fee_state(rpc.as_ref())
            .map_err(|p| crate::retry::plain_lez_problem(&p))?;
        let reserve = u128::from(info.max_gas) * exec + u128::from(message.len() as u64 + WIRE_OVERHEAD) * stor;
        if reserve > info.max_fee {
            return Err(format!("The network's fees are above what the relay pays per burn right now (about {reserve} needed, at most {}); try again later.", info.max_fee));
        }
        let mut call = burn_call(&tp, &def, &bridge, &message, &info.payer, info.max_gas, info.max_fee);
        if let Some(nk) = info.payer_next_key.as_deref() {
            call["fee"]["payer_next_key"] = json!(nk);
        }
        let v = self.sb_view(&r);
        let summary = format!("Send back {} to {} on Ethereum (exit {}…). The bridge's relay sends it and pays the fee.", v["amount_text"].as_str().unwrap_or(""), r["recipient"].as_str().unwrap_or(""), &r["exit_commitment"].as_str().unwrap_or("")[..10]);
        Ok(json!({ "id": id, "account": r["account"], "call": call, "summary": summary, "network": d.network, "deployment": d.name,
                   "message_len": message.len(), "wire_estimate": message.len() as u64 + WIRE_OVERHEAD, "privacy": PRIVACY_LINE }))
    }

    /// `send_back_burn(id)`: proposes the burn to the Names Wallet (`propose_relayed_call`).
    pub(crate) fn send_back_burn_now(&mut self, id: &str, options: &Value) -> Result<Value, String> {
        let mut r = self.sb_get(id)?;
        if r["stage"] == "reverted" {
            return Err(Self::reverted_burn_err(r["burn_block"].as_u64()));
        }
        if r["stage"] == "checking" {
            let b = r["burn_block"].as_u64().unwrap_or(0);
            return Err(format!("This exit's burn is in block {b}; checking that it applied."));
        }
        if let Some(b) = r["burn_block"].as_u64() {
            return Err(format!("This exit was burned already (block {b}): nothing was proposed."));
        }
        if matches!(r["stage"].as_str(), Some("burned" | "recorded" | "proving" | "proved" | "wrapped" | "releasable" | "released")) {
            return Err("This exit was burned already: nothing was proposed.".into());
        }
        if r["burn_tx"].is_string() {
            return self.send_back_status_now(id);
        }
        if r["request"].is_string() {
            // If an earlier burn hit its ambiguous round cap (patience already elapsed), an
            // explicit "Try again" checks LEZ once more and starts a fresh round count.
            if r["burn_may_have_posted"] == true && r["burn_ambiguous_capped"] == true {
                match self.sb_check_ambiguous_burn(&mut r) {
                    Ok(BurnAmbiguity::Landed(b)) => {
                        return Err(format!("This exit was burned already (block {b}): nothing was proposed."));
                    }
                    Ok(BurnAmbiguity::Checking(b)) => {
                        return Err(format!("This exit's burn is in block {b}; checking that it applied."));
                    }
                    Ok(BurnAmbiguity::Reverted(b)) => {
                        Self::mark_burn_reverted(&mut r);
                        self.sb_put(&r)?;
                        self.relayed.backoff.reset(&format!("sb_status:{id}"));
                        return Err(Self::reverted_burn_err(Some(b)));
                    }
                    Ok(BurnAmbiguity::Capped) => {
                        Self::clear_burn_ambiguous(&mut r);
                        r["burn_ambiguous_capped"] = Value::Null;
                        r["burn_ambiguous_rounds"] = json!(0);
                        self.sb_put(&r)?;
                        self.relayed.backoff.reset(&format!("sb_status:{id}"));
                    }
                    Ok(BurnAmbiguity::Wait) => {
                        return Err(crate::retry::plain_burn_ambiguous_wait_note(None));
                    }
                    Ok(BurnAmbiguity::ClearToRetry) => {
                        self.relayed.backoff.reset(&format!("sb_status:{id}"));
                    }
                    Err(e) => return Err(e.into_user_err()),
                }
            }
            if r["request"].is_string() {
                return self.send_back_status_now(id);
            }
        }
        let d = self.sb_dep(&r)?;
        let can = self.burn_signable(&d);
        if can["can_sign"] != true {
            return Ok(json!({ "needs": "names_update", "request": null, "message": can["why"] }));
        }
        // Never a second burn of this exit: if an earlier burn post failed ambiguously, wait for
        // LEZ to confirm whether it landed or cannot land any more; otherwise scan up to tip first.
        if r["burn_may_have_posted"] == true {
            match self.sb_check_ambiguous_burn(&mut r) {
                Ok(BurnAmbiguity::Landed(b)) => {
                    return Err(format!("This exit was burned already (block {b}): nothing was proposed."));
                }
                Ok(BurnAmbiguity::Checking(b)) => {
                    return Err(format!("This exit's burn is in block {b}; checking that it applied."));
                }
                Ok(BurnAmbiguity::Reverted(b)) => {
                    Self::mark_burn_reverted(&mut r);
                    self.sb_put(&r)?;
                    self.relayed.backoff.reset(&format!("sb_status:{id}"));
                    return Err(Self::reverted_burn_err(Some(b)));
                }
                Ok(BurnAmbiguity::Wait) => {
                    return Err(crate::retry::plain_burn_ambiguous_wait_note(None));
                }
                Ok(BurnAmbiguity::Capped) => {
                    if r["burn_ambiguous_capped"] == true {
                        // Full patience elapsed and LEZ just scanned clean: start a fresh count.
                        Self::clear_burn_ambiguous(&mut r);
                        r["burn_ambiguous_capped"] = Value::Null;
                        r["burn_ambiguous_rounds"] = json!(0);
                        self.sb_put(&r)?;
                        self.relayed.backoff.reset(&format!("sb_status:{id}"));
                    } else {
                        if let Some(note) = r["burn_watch_note"].as_str() {
                            return Err(note.to_owned());
                        }
                        return Err(crate::retry::plain_burn_ambiguous_capped_note(None));
                    }
                }
                Ok(BurnAmbiguity::ClearToRetry) => {}
                Err(e) => return Err(e.into_user_err()),
            }
        } else {
            let before_seen = r.clone();
            match self.sb_seen(&mut r) {
                Ok(BurnSeen::Burned(b)) => {
                    self.sb_put(&r)?;
                    return Err(format!("This exit was burned already (block {b}): nothing was proposed."));
                }
                Ok(BurnSeen::Checking(b)) => {
                    self.sb_put(&r)?;
                    return Err(format!("This exit's burn is in block {b}; checking that it applied."));
                }
                Ok(BurnSeen::Reverted(b)) => {
                    Self::mark_burn_reverted(&mut r);
                    self.sb_put(&r)?;
                    return Err(Self::reverted_burn_err(Some(b)));
                }
                Ok(BurnSeen::NotSeen) => {
                    if r != before_seen {
                        self.sb_put(&r)?;
                    }
                }
                Err(e) => {
                    if r != before_seen {
                        self.sb_put(&r)?;
                    }
                    return Err(e.into_user_err());
                }
            }
        }
        let built = self.send_back_build_now(id)?;
        let account = r["account"].as_str().unwrap_or_default().trim_start_matches("Public/").to_owned();
        if let Some(n) = self.relayed_gates(&account, &d.bridge_program, &d.token_program, options)? {
            return Ok(n);
        }
        // Persist request="unanswered" and stage="approve" BEFORE proposing so a crash mid-call
        // never proposes the same burn a second time after a restart.
        r["request"] = json!("unanswered");
        r["stage"] = json!("approve");
        self.sb_put(&r)?;
        match wallet::names_try("propose_relayed_call", json!([r["account"], built["call"].to_string(), built["summary"]])) {
            Ok(req) => {
                r["request"] = req["request"].clone();
                r["stage"] = json!("approve");
                self.sb_put(&r)?;
                self.send_back_status_now(id)
            }
            // Names' own words for a Config it couldn't read: a wait, not a refusal.
            Err(wallet::Fail::Refused { error, .. }) if error.contains("couldn't read the Config") => {
                r["request"] = Value::Null;
                r["stage"] = json!("planned");
                let _ = self.sb_put(&r);
                Err(format!("{error}. Nothing was signed or sent; try again in a moment."))
            }
            Err(wallet::Fail::Refused { error, .. }) => {
                r["request"] = Value::Null;
                r["stage"] = json!("planned");
                let _ = self.sb_put(&r);
                Err(format!("Your Names Wallet refused the burn: {error}. Nothing was signed or sent."))
            }
            Err(wallet::Fail::NoAnswer) => {
                // Already written on disk before the call.
                Err("Your Names Wallet didn't answer in time, so the burn may be waiting in the Names app: reject it in the Names app, then start a new send-back. This app won't propose it again (that could burn twice).".into())
            }
            Err(f) => {
                r["request"] = Value::Null;
                r["stage"] = json!("planned");
                let _ = self.sb_put(&r);
                Err(f.text())
            }
        }
    }

    /// `send_back_submit(id, tx)`: hands the burn the Names app signed to the relay.
    pub(crate) fn send_back_submit_now(&mut self, id: &str, transaction: &str) -> Result<Value, String> {
        let mut r = self.sb_get(id)?;
        if r["stage"] == "reverted" {
            return Err(Self::reverted_burn_err(r["burn_block"].as_u64()));
        }
        if r["stage"] == "checking" {
            let b = r["burn_block"].as_u64().unwrap_or(0);
            return Err(format!("This exit's burn is in block {b}; checking that it applied."));
        }
        if let Some(b) = r["burn_block"].as_u64() {
            return Err(format!("This exit was burned already (block {b}): nothing was sent."));
        }
        if matches!(r["stage"].as_str(), Some("burned" | "recorded" | "proving" | "proved" | "wrapped" | "releasable" | "released")) {
            return Err("This exit was burned already: nothing was sent.".into());
        }
        if r["burn_tx"].is_string() {
            return self.send_back_status_now(id);
        }
        let tx = transaction.trim().trim_start_matches("0x");
        if tx.is_empty() || tx.len() % 2 != 0 || !tx.bytes().all(|b| b.is_ascii_hexdigit()) || tx.len() > 2 * 16 * 1024 {
            return Err("give the signed transaction as hex, as the Names Wallet returned it".into());
        }
        if r["burn_may_have_posted"] == true {
            match self.sb_check_ambiguous_burn(&mut r) {
                Ok(BurnAmbiguity::Landed(b)) => {
                    return Err(format!("This exit was burned already (block {b}): nothing was sent."));
                }
                Ok(BurnAmbiguity::Checking(b)) => {
                    return Err(format!("This exit's burn is in block {b}; checking that it applied."));
                }
                Ok(BurnAmbiguity::Reverted(b)) => {
                    Self::mark_burn_reverted(&mut r);
                    self.sb_put(&r)?;
                    self.relayed.backoff.reset(&format!("sb_status:{id}"));
                    return Err(Self::reverted_burn_err(Some(b)));
                }
                Ok(BurnAmbiguity::Wait) => {
                    return Err(crate::retry::plain_burn_ambiguous_wait_note(None));
                }
                Ok(BurnAmbiguity::Capped) => {
                    if r["burn_ambiguous_capped"] == true {
                        // Full patience elapsed and LEZ just scanned clean: explicit "Try again"
                        // starts a fresh round count.
                        Self::clear_burn_ambiguous(&mut r);
                        r["burn_ambiguous_capped"] = Value::Null;
                        r["burn_ambiguous_rounds"] = json!(0);
                        self.sb_put(&r)?;
                        self.relayed.backoff.reset(&format!("sb_status:{id}"));
                    } else {
                        if let Some(note) = r["burn_watch_note"].as_str() {
                            return Err(note.to_owned());
                        }
                        return Err(crate::retry::plain_burn_ambiguous_capped_note(None));
                    }
                }
                Ok(BurnAmbiguity::ClearToRetry) => {}
                Err(e) => return Err(e.into_user_err()),
            }
        } else {
            let before_seen = r.clone();
            match self.sb_seen(&mut r) {
                Ok(BurnSeen::Burned(b)) => {
                    self.sb_put(&r)?;
                    return Err(format!("This exit was burned already (block {b}): nothing was sent."));
                }
                Ok(BurnSeen::Checking(b)) => {
                    self.sb_put(&r)?;
                    return Err(format!("This exit's burn is in block {b}; checking that it applied."));
                }
                Ok(BurnSeen::Reverted(b)) => {
                    Self::mark_burn_reverted(&mut r);
                    self.sb_put(&r)?;
                    return Err(Self::reverted_burn_err(Some(b)));
                }
                Ok(BurnSeen::NotSeen) => {
                    if r != before_seen {
                        self.sb_put(&r)?;
                    }
                }
                Err(e) => {
                    if r != before_seen {
                        self.sb_put(&r)?;
                    }
                    return Err(e.into_user_err());
                }
            }
        }
        self.sb_post_burn(&mut r, tx).map_err(SendBackOutage::into_user_err)?;
        self.send_back_status_now(id)
    }

    fn reverted_burn_err(block: Option<u64>) -> String {
        match block {
            Some(b) => format!("This exit's burn was included in block {b} but did not apply, and the same exit can't be sent again. Start a new send-back."),
            None => "This exit's burn was included but did not apply, and the same exit can't be sent again. Start a new send-back.".into(),
        }
    }

    fn mark_burn_reverted(r: &mut Value) {
        Self::clear_burn_ambiguous(r);
        r["burn_had_ambiguous"] = Value::Null;
        r["burn_ambiguous_capped"] = Value::Null;
        r["burn_watch_only"] = Value::Null;
        r["burn_watch_note"] = Value::Null;
        r["burn_ambiguous_rounds"] = Value::Null;
        r["burn_check_vault"] = Value::Null;
        r["burn_receipt_unsupported"] = Value::Null;
        r["burn_check_note"] = Value::Null;
        r["stage"] = json!("reverted");
    }

    fn mark_burn_included(r: &mut Value, block: u64) {
        Self::clear_burn_ambiguous(r);
        r["burn_had_ambiguous"] = Value::Null;
        r["burn_ambiguous_capped"] = Value::Null;
        r["burn_watch_only"] = Value::Null;
        r["burn_watch_note"] = Value::Null;
        r["burn_ambiguous_rounds"] = Value::Null;
        r["burn_block"] = json!(block);
        r["burn_check_vault"] = Value::Null;
        r["burn_receipt_unsupported"] = Value::Null;
        r["burn_check_note"] = Value::Null;
        if r["scanned_to"].as_u64().is_none_or(|s| s < block) {
            r["scanned_to"] = json!(block);
        }
        r["stage"] = json!("checking");
    }

    /// Decides an included burn's result from its LEZ transaction receipt when `burn_tx` is known,
    /// or delegates immediately to the Ethereum vault/gate check when `burn_tx` is absent, when the
    /// endpoint returns `null` or a malformed receipt, or when the endpoint does not serve
    /// `getTransactionReceipt` (remembered in-process per endpoint URL for one hour). Returns
    /// `true` when `getTransactionReceipt` was actually called. Transient, busy, rate-limited, and
    /// outage problems still return `Err` to back off and retry later. The account's token balance
    /// is never used to decide whether a burn applied.
    fn sb_check_burn_result(
        &self,
        r: &mut Value,
        d: &Deployment,
    ) -> Result<bool, SendBackOutage> {
        if let Some(tx) = r["burn_tx"].as_str().filter(|s| !s.is_empty()) {
            let rpc = self.lez_rpc_for(d).map_err(|e| SendBackOutage::Other(e.message))?;
            let (outcome, called) =
                lez::tx_receipt_cached(rpc.as_ref(), tx).map_err(SendBackOutage::from_lez_problem)?;
            match outcome {
                lez::TxReceipt::Applied => {
                    r["stage"] = json!("burned");
                    r["burn_check_vault"] = Value::Null;
                    r["burn_receipt_unsupported"] = Value::Null;
                    r["burn_check_note"] = Value::Null;
                }
                lez::TxReceipt::Reverted => {
                    Self::mark_burn_reverted(r);
                }
                lez::TxReceipt::Missing | lez::TxReceipt::Malformed => {
                    r["burn_check_vault"] = json!(true);
                    r["burn_receipt_unsupported"] = Value::Null;
                    r["burn_check_note"] = Value::Null;
                }
                lez::TxReceipt::NotServed => {
                    r["burn_check_vault"] = json!(true);
                    r["burn_receipt_unsupported"] = json!(true);
                }
            }
            Ok(called)
        } else {
            r["burn_check_vault"] = json!(true);
            r["burn_receipt_unsupported"] = Value::Null;
            Ok(false)
        }
    }

    fn clear_burn_ambiguous(r: &mut Value) {
        r["burn_may_have_posted"] = Value::Null;
        r["burn_posted_at"] = Value::Null;
        r["burn_post_block"] = Value::Null;
        r["burn_ambiguous_at"] = Value::Null;
        r["burn_ambiguous_block"] = Value::Null;
        r["burn_ambiguous_from_restart"] = Value::Null;
        r["burn_nonce_account"] = Value::Null;
    }

    fn clear_settle_ambiguous(r: &mut Value) {
        r["settle_may_have_posted"] = Value::Null;
        r["settle_posted_at"] = Value::Null;
        r["settle_post_block"] = Value::Null;
        r["settle_ambiguous_at"] = Value::Null;
        r["settle_ambiguous_block"] = Value::Null;
        r["settle_ambiguous_from_restart"] = Value::Null;
    }

    fn record_burn_ambiguous(&self, r: &mut Value, rpc: &dyn lez::LezRpc, watch_only: bool) {
        let rounds = r["burn_ambiguous_rounds"].as_u64().unwrap_or(0) as u32 + 1;
        r["burn_ambiguous_rounds"] = json!(rounds);
        r["burn_had_ambiguous"] = json!(true);
        r["burn_may_have_posted"] = json!(true);
        r["burn_ambiguous_at"] = json!(crate::retry::clock::now_ms());
        r["burn_ambiguous_from_restart"] = Value::Null;
        r["burn_ambiguous_block"] = rpc
            .call("getLastBlockId", json!([]))
            .and_then(|v| lez::parse_tip_height(&v))
            .ok()
            .map(|b| json!(b))
            .unwrap_or(Value::Null);
        if watch_only {
            r["burn_watch_only"] = json!(true);
        }
        let _ = self.sb_put(r);
    }

    fn watch_burn_after_ambiguous_refusal(&self, r: &mut Value, msg: &str) {
        r["burn_had_ambiguous"] = json!(true);
        r["burn_may_have_posted"] = json!(true);
        r["burn_watch_only"] = json!(true);
        r["burn_watch_note"] = json!(msg);
        if r["burn_ambiguous_at"].is_null() {
            r["burn_ambiguous_at"] = json!(crate::retry::clock::now_ms());
        }
        let _ = self.sb_put(r);
    }

    /// Checks whether an ambiguous `bridge_relayBurn` post landed on LEZ, is still within its
    /// confirm patience window, hit its ambiguous round cap (watch-only), or can be safely
    /// re-posted (signing account's nonce moved past the signed nonce, or [`BURN_PATIENCE_BLOCKS`]
    /// blocks AND [`BURN_PATIENCE_MS`] elapsed from the ambiguous return / restart floor).
    fn sb_check_ambiguous_burn(&mut self, r: &mut Value) -> Result<BurnAmbiguity, SendBackOutage> {
        let before_seen = r.clone();
        match self.sb_seen(r) {
            Ok(BurnSeen::Burned(b)) => {
                self.sb_put(r).map_err(SendBackOutage::Other)?;
                return Ok(BurnAmbiguity::Landed(b));
            }
            Ok(BurnSeen::Checking(b)) => {
                self.sb_put(r).map_err(SendBackOutage::Other)?;
                return Ok(BurnAmbiguity::Checking(b));
            }
            Ok(BurnSeen::Reverted(b)) => {
                self.sb_put(r).map_err(SendBackOutage::Other)?;
                return Ok(BurnAmbiguity::Reverted(b));
            }
            Ok(BurnSeen::NotSeen) => {
                if *r != before_seen {
                    self.sb_put(r).map_err(SendBackOutage::Other)?;
                }
            }
            Err(e) => {
                if *r != before_seen {
                    let _ = self.sb_put(r);
                }
                return Err(e);
            }
        }
        if r["burn_watch_only"] == true || r["burn_ambiguous_capped"] == true {
            return Ok(BurnAmbiguity::Capped);
        }
        // Check whether the signing account's nonce moved past the signed nonce.
        if let Some(before_a) = r["burn_nonce_account"].as_str().and_then(|s| s.parse::<u128>().ok()) {
            let d = self.sb_dep(r).map_err(SendBackOutage::Other)?;
            let rpc = self.lez_rpc_for(&d).map_err(|e| SendBackOutage::Other(e.message))?;
            let acct = r["account"].as_str().unwrap_or_default().trim_start_matches("Public/").to_owned();
            let n = lez::nonces(rpc.as_ref(), &[acct]).map_err(SendBackOutage::from_lez_problem)?;
            if n.first().is_some_and(|&cur| cur > before_a) {
                // Re-scan once to close any race between the block scan and the nonce read.
                match self.sb_seen(r)? {
                    BurnSeen::Burned(b) => {
                        self.sb_put(r).map_err(SendBackOutage::Other)?;
                        return Ok(BurnAmbiguity::Landed(b));
                    }
                    BurnSeen::Checking(b) => {
                        self.sb_put(r).map_err(SendBackOutage::Other)?;
                        return Ok(BurnAmbiguity::Checking(b));
                    }
                    BurnSeen::Reverted(b) => {
                        self.sb_put(r).map_err(SendBackOutage::Other)?;
                        return Ok(BurnAmbiguity::Reverted(b));
                    }
                    BurnSeen::NotSeen => {}
                }
                if r["burn_ambiguous_rounds"].as_u64().unwrap_or(0) as u32 >= MAX_BURN_AMBIGUOUS_ROUNDS {
                    r["burn_ambiguous_capped"] = json!(true);
                    self.sb_put(r).map_err(SendBackOutage::Other)?;
                    return Ok(BurnAmbiguity::Capped);
                }
                Self::clear_burn_ambiguous(r);
                self.sb_put(r).map_err(SendBackOutage::Other)?;
                return Ok(BurnAmbiguity::ClearToRetry);
            }
        }
        // Check bounded wait: BOTH LEZ blocks AND wall-time confirm patience counted from the
        // ambiguous return (or restart, with a floor of call timeout + 75 s since burn_posted_at).
        let tip = r["scanned_to"].as_u64().unwrap_or(0);
        let now = crate::retry::clock::now_ms();
        let Some(amb_at) = r["burn_ambiguous_at"].as_u64() else {
            r["burn_ambiguous_at"] = json!(now);
            r["burn_ambiguous_block"] = json!(tip);
            r["burn_ambiguous_from_restart"] = json!(true);
            r["burn_had_ambiguous"] = json!(true);
            if r["burn_ambiguous_rounds"].as_u64().unwrap_or(0) == 0 {
                r["burn_ambiguous_rounds"] = json!(1);
            }
            self.sb_put(r).map_err(SendBackOutage::Other)?;
            return Ok(BurnAmbiguity::Wait);
        };
        let Some(amb_block) = r["burn_ambiguous_block"].as_u64() else {
            r["burn_ambiguous_block"] = json!(tip);
            self.sb_put(r).map_err(SendBackOutage::Other)?;
            return Ok(BurnAmbiguity::Wait);
        };
        let blocks_passed = tip.saturating_sub(amb_block);
        let since_amb_ms = now.saturating_sub(amb_at);
        let restart_floor_ok = if r["burn_ambiguous_from_restart"] == true {
            r["burn_posted_at"]
                .as_u64()
                .map_or(true, |posted| now.saturating_sub(posted) >= crate::lez::RELAY_CALL_TIMEOUT_MS + BURN_PATIENCE_MS)
        } else {
            true
        };
        if blocks_passed >= BURN_PATIENCE_BLOCKS && since_amb_ms >= BURN_PATIENCE_MS && restart_floor_ok {
            if r["burn_ambiguous_rounds"].as_u64().unwrap_or(0) as u32 >= MAX_BURN_AMBIGUOUS_ROUNDS {
                r["burn_ambiguous_capped"] = json!(true);
                self.sb_put(r).map_err(SendBackOutage::Other)?;
                return Ok(BurnAmbiguity::Capped);
            }
            Self::clear_burn_ambiguous(r);
            self.sb_put(r).map_err(SendBackOutage::Other)?;
            return Ok(BurnAmbiguity::ClearToRetry);
        }
        Ok(BurnAmbiguity::Wait)
    }

    fn sb_post_burn(&mut self, r: &mut Value, tx: &str) -> Result<(), SendBackOutage> {
        let d = self.sb_dep(r).map_err(SendBackOutage::Other)?;
        let rpc = self.lez_rpc_for(&d).map_err(|e| SendBackOutage::Other(e.message))?;
        let post_block = rpc
            .call("getLastBlockId", json!([]))
            .and_then(|v| lez::parse_tip_height(&v))
            .ok()
            .or_else(|| r["scanned_to"].as_u64());
        if r["burn_nonce_account"].is_null() {
            let acct = r["account"].as_str().unwrap_or_default().trim_start_matches("Public/").to_owned();
            if let Ok(n) = lez::nonces(rpc.as_ref(), &[acct]) {
                if let Some(&nonce) = n.first() {
                    r["burn_nonce_account"] = json!(nonce.to_string());
                }
            }
        }
        // Persist the ambiguous-post marker BEFORE the post leaves so a restart or crash during
        // bridge_relayBurn sees it and never blindly re-posts.
        r["burn_may_have_posted"] = json!(true);
        r["burn_posted_at"] = json!(crate::retry::clock::now_ms());
        if let Some(blk) = post_block {
            r["burn_post_block"] = json!(blk);
        } else {
            r["burn_post_block"] = Value::Null;
        }
        r["burn_ambiguous_at"] = Value::Null;
        r["burn_ambiguous_block"] = Value::Null;
        r["burn_ambiguous_from_restart"] = Value::Null;
        self.sb_put(r).map_err(SendBackOutage::Other)?;
        let v = match rpc.call("bridge_relayBurn", json!([tx, false])) {
            Ok(v) => v,
            Err(p) => {
                if p.is_not_sent() {
                    // Provably never left (connection refused, 429, 503 busy, 502 "nothing was sent"):
                    // clear the marker so the next poll after backoff re-posts the same signed burn.
                    Self::clear_burn_ambiguous(r);
                    let _ = self.sb_put(r);
                    return Err(SendBackOutage::from_lez_problem(p));
                }
                if crate::retry::is_lez_outage(&p) {
                    // Ambiguous failure: record return time & tip and keep burn_may_have_posted=true.
                    self.record_burn_ambiguous(r, rpc.as_ref(), false);
                    return Err(SendBackOutage::BurnAmbiguous);
                }
                let had_amb = r["burn_had_ambiguous"] == true
                    || r["burn_ambiguous_rounds"].as_u64().unwrap_or(0) > 0;
                if had_amb {
                    let msg = format!(
                        "{} {EARLIER_BURN_MAY_LAND}",
                        crate::retry::plain_lez_problem(&p)
                    );
                    self.watch_burn_after_ambiguous_refusal(r, &msg);
                    return Err(SendBackOutage::BurnAmbiguousWatch(msg));
                }
                Self::clear_burn_ambiguous(r);
                let _ = self.sb_put(r);
                return Err(SendBackOutage::from_lez_problem(p));
            }
        };
        let Some(ok) = v.get("ok").and_then(Value::as_bool) else {
            self.record_burn_ambiguous(r, rpc.as_ref(), false);
            return Err(SendBackOutage::BurnAmbiguous);
        };
        if !ok {
            let reason = v["reason"].as_str().unwrap_or("no reason given");
            let had_amb = r["burn_had_ambiguous"] == true
                || r["burn_ambiguous_rounds"].as_u64().unwrap_or(0) > 0;
            let (in_flight, watch_only) = Bridge::relay_in_flight_reason(reason, had_amb);
            if in_flight {
                self.record_burn_ambiguous(r, rpc.as_ref(), watch_only);
                return Err(SendBackOutage::BurnAmbiguous);
            }
            if had_amb {
                let msg = format!(
                    "The bridge's relay refused the burn: {reason}. {EARLIER_BURN_MAY_LAND}"
                );
                self.watch_burn_after_ambiguous_refusal(r, &msg);
                return Err(SendBackOutage::BurnAmbiguousWatch(msg));
            }
            Self::clear_burn_ambiguous(r);
            let _ = self.sb_put(r);
            return Err(SendBackOutage::Other(format!(
                "The bridge's relay refused the burn: {reason}. Nothing was sent."
            )));
        }
        let Some(h) = v["tx_hash"]
            .as_str()
            .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            self.record_burn_ambiguous(r, rpc.as_ref(), false);
            return Err(SendBackOutage::BurnAmbiguous);
        };
        Self::clear_burn_ambiguous(r);
        r["burn_had_ambiguous"] = Value::Null;
        r["burn_ambiguous_capped"] = Value::Null;
        r["burn_watch_only"] = Value::Null;
        r["burn_watch_note"] = Value::Null;
        r["burn_ambiguous_rounds"] = Value::Null;
        r["burn_tx"] = json!(h);
        r["stage"] = json!("burning");
        self.sb_put(r).map_err(SendBackOutage::Other)?;
        // Approved and handed over: this address is offered first next time (public data).
        if let Ok(to) = util::eth_address(r["recipient"].as_str().unwrap_or_default()) {
            let _ = self.remember_recipient(r["account"].as_str().unwrap_or_default(), d.chain_id, &to);
        }
        Ok(())
    }

    fn sb_scan_range(r: &Value) -> u64 {
        r["scan_range"]
            .as_u64()
            .unwrap_or(lez::MAX_RANGE)
            .clamp(lez::MIN_SCAN_RANGE, lez::MAX_RANGE)
    }

    fn sb_update_scan_range(r: &mut Value, scan: &lez::ScanResult, tip_fast: bool) {
        if scan.reads == 0 {
            return;
        }
        let next = if scan.problem.is_none() && tip_fast && scan.all_fast {
            scan.range_size.saturating_mul(2).min(lez::MAX_RANGE)
        } else {
            scan.range_size
        }
        .clamp(lez::MIN_SCAN_RANGE, lez::MAX_RANGE);
        if next != lez::MAX_RANGE || r.get("scan_range").is_some() {
            r["scan_range"] = json!(next);
        }
    }

    /// Reads the LEZ blocks not read yet for this exit's `E`, up to the tip (at most
    /// [`SCAN_MAX`] blocks; past that it refuses rather than guess).
    fn sb_seen(&self, r: &mut Value) -> Result<BurnSeen, SendBackOutage> {
        let d = self.sb_dep(r).map_err(SendBackOutage::Other)?;
        let rpc = self.lez_rpc_for(&d).map_err(|e| SendBackOutage::Other(e.message))?;
        let raw_rpc = self.lez_raw_rpc_for(&d).map_err(|e| SendBackOutage::Other(e.message))?;
        let tip_started = wallet::clock::now_ms();
        let tip = rpc
            .call("getLastBlockId", json!([]))
            .and_then(|v| lez::parse_tip_height(&v))
            .map_err(SendBackOutage::from_lez_problem)?;
        let tip_fast = wallet::clock::now_ms().saturating_sub(tip_started) < lez::SCAN_FAST_READ_MS;
        let scanned_to = r["scanned_to"].as_u64().unwrap_or(tip);
        let Some(from) = scanned_to.checked_add(1) else {
            return Err(SendBackOutage::Other(format!("send-back record has an out-of-range scanned_to block height ({scanned_to})")));
        };
        if tip.saturating_sub(scanned_to) > SCAN_MAX {
            return Err(SendBackOutage::Other("This app hasn't read the bridge test network's newest blocks for this send-back yet; open it again in a minute, then send.".into()));
        }
        let e = hex32(r["exit_commitment"].as_str().unwrap_or_default()).map_err(SendBackOutage::Other)?;
        let scan = lez::scan_blocks(raw_rpc.as_ref(), &self.data, &e, from, tip, Self::sb_scan_range(r));
        r["scanned_to"] = json!(scanned_to.max(scan.last));
        Self::sb_update_scan_range(r, &scan, tip_fast);
        if let Some(b) = scan.found {
            Self::mark_burn_included(r, b);
            let _ = self.sb_check_burn_result(r, &d)?;
            return Ok(match r["stage"].as_str() {
                Some("burned") => BurnSeen::Burned(b),
                Some("reverted") => BurnSeen::Reverted(b),
                _ => BurnSeen::Checking(b),
            });
        }
        match scan.problem {
            Some(p) => Err(SendBackOutage::from_lez_problem(p)),
            None => Ok(BurnSeen::NotSeen),
        }
    }

    pub(crate) fn send_backs_now(&self) -> Result<Value, String> {
        let mut l: Vec<Value> = self.sb_all()?.iter().map(|r| self.sb_view(r)).collect();
        l.reverse();
        Ok(json!({ "send_backs": l }))
    }

    /// `send_back_status(id)`: moves the record on as far as the chains say. For a 60 s poll.
    pub(crate) fn send_back_status_now(&mut self, id: &str) -> Result<Value, String> {
        let mut r = self.sb_get(id)?;
        let before = r.clone();
        let mut reads = json!({ "lez": 0, "sepolia": 0 });
        let status_key = format!("sb_status:{id}");
        let retry_now = crate::retry::clock::now_ms();
        let eth_net = if self.cfg.eth_source == "logos_module" {
            crate::retry::ETH_MODULE_NETWORK
        } else {
            crate::retry::ETH_NETWORK
        };
        let backed_off = self.relayed.backoff.active(&status_key, retry_now);
        let res = if let Some((ref net, rem)) = backed_off {
            Err(SendBackOutage::BackedOff { net: net.clone(), wait_s: rem })
        } else {
            match self.sb_advance(&mut r, &mut reads) {
                Ok(()) => {
                    self.relayed.backoff.reset(&status_key);
                    Ok(())
                }
                Err(outage) => Err(outage),
            }
        };
        if r != before {
            self.sb_put(&r)?;
        }
        let mut v = self.sb_view(&r);
        v["reads"] = reads;
        v["wait"] = self.sb_wait(&r);
        // Committee-route bridge (L1SigGate): read gate state (paced) for active withdrawal stages
        // and dispute/halted notices. Final reverted send-backs make 0 chain reads.
        if backed_off.is_none() && r["stage"] != "reverted" {
            if let Ok(d) = self.sb_dep(&r) {
                if d.release == "proof" {
                    if let Ok(Some(gate)) = self.committee_gate(&d) {
                        if let Ok((state, fetched)) = self.committee_gate_state(&d, &gate) {
                            if fetched {
                                v["reads"]["sepolia"] = json!(v["reads"]["sepolia"].as_u64().unwrap_or(0) + 1);
                            }
                            let now_s = now_ms() / 1000;
                            v["gate"] = state.to_json(now_s);
                            if let Some(notice) = state.notice() {
                                v["gate_notice"] = json!(notice);
                            }
                            if r["stage"] == "burned" {
                                let status = crate::vault::committee_exit_status(&state, r["burn_block"].as_u64(), now_s);
                                match status["stage"].as_str() {
                                    Some("pending") | Some("finalizable") => {
                                        v["text"] = status["text"].clone();
                                        v["wait"] = json!({
                                            "what": "finalization on Ethereum",
                                            "until": status["finalize_at"],
                                            "seconds": status["remaining_s"],
                                            "can_finalize": status["can_finalize"],
                                        });
                                    }
                                    Some("waiting") => {
                                        v["text"] = status["text"].clone();
                                        v["wait"] = json!({
                                            "what": format!("the next bridge update (about once a day, then wait {})", crate::vault::hours_text(gate.contest_window_s)),
                                            "seconds": null,
                                        });
                                    }
                                    _ => {}
                                }
                                v["update_status"] = status;
                            }
                        }
                    }
                }
            }
        }
        // The settlement service's offer, once the burn is recorded and no settlement runs.
        if backed_off.is_none()
            && matches!(r["stage"].as_str(), Some("recorded" | "proved" | "wrapped" | "releasable"))
            && (r["settle_id"].is_null() || r["settle_failed"] == true)
        {
            if let Ok(d) = self.sb_dep(&r) {
                v["settle_offer"] = self.settle_offer(&d);
            }
        }
        if let Err(err) = res {
            let fail_now = crate::retry::clock::now_ms();
            match err {
                SendBackOutage::BackedOff { net, wait_s } => {
                    v["busy"] = json!(true);
                    if r["burn_watch_only"] == true {
                        if let Some(msg) = r["burn_watch_note"].as_str() {
                            v["note"] = json!(format!("{msg} Checking LEZ again in {} s.", wait_s.max(1)));
                        } else {
                            v["note"] = json!(crate::retry::plain_outage_note(&net, Some(wait_s)));
                        }
                    } else if r["root"].is_string()
                        && r["releasable_at"].as_u64().unwrap_or(0) == 0
                        && matches!(r["stage"].as_str(), Some("recorded" | "proving" | "proved" | "wrapped"))
                    {
                        v["note"] = json!(format!(
                            "The Ethereum vault has not seen this exit root yet; checking again in {} s.",
                            wait_s.max(1)
                        ));
                    } else {
                        v["note"] = json!(crate::retry::plain_outage_note(&net, Some(wait_s)));
                    }
                }
                SendBackOutage::LezSlow => {
                    self.relayed.backoff.record_failure(&status_key, fail_now, crate::retry::LEZ_NETWORK, None);
                    v["busy"] = json!(true);
                    v["note"] = json!(SLOW_ENDPOINT_NOTE);
                }
                SendBackOutage::LezBusy(retry_after) => {
                    self.relayed.backoff.record_failure(&status_key, fail_now, crate::retry::LEZ_NETWORK, retry_after);
                    v["busy"] = json!(true);
                    v["note"] = json!(lez::BUSY_TEXT);
                }
                SendBackOutage::LezOutage(retry_after) => {
                    let (_, wait_s) = self.relayed.backoff.record_failure(&status_key, fail_now, crate::retry::LEZ_NETWORK, retry_after);
                    v["busy"] = json!(true);
                    v["note"] = json!(crate::retry::plain_outage_note(crate::retry::LEZ_NETWORK, Some(wait_s)));
                }
                SendBackOutage::BurnAmbiguous => {
                    let (_, wait_s) = self.relayed.backoff.record_failure(&status_key, fail_now, crate::retry::LEZ_NETWORK, None);
                    v["busy"] = json!(true);
                    v["note"] = json!(crate::retry::plain_burn_ambiguous_wait_note(Some(wait_s)));
                }
                SendBackOutage::BurnAmbiguousCapped => {
                    let (_, wait_s) = self.relayed.backoff.record_failure(&status_key, fail_now, crate::retry::LEZ_NETWORK, None);
                    v["busy"] = json!(true);
                    v["note"] = json!(crate::retry::plain_burn_ambiguous_capped_note(Some(wait_s)));
                }
                SendBackOutage::BurnAmbiguousWatch(msg) => {
                    let (_, wait_s) = self.relayed.backoff.record_failure(&status_key, fail_now, crate::retry::LEZ_NETWORK, None);
                    v["busy"] = json!(true);
                    v["note"] = json!(format!("{msg} Checking LEZ again in {} s.", wait_s.max(1)));
                }
                SendBackOutage::EthOutage => {
                    let (_, wait_s) = self.relayed.backoff.record_failure(&status_key, fail_now, eth_net, None);
                    v["busy"] = json!(true);
                    v["note"] = json!(crate::retry::plain_outage_note(eth_net, Some(wait_s)));
                }
                SendBackOutage::VaultRootUnknown => {
                    let (_, wait_s) = self.relayed.backoff.record_failure(&status_key, fail_now, eth_net, None);
                    v["busy"] = json!(true);
                    v["note"] = json!(format!(
                        "The Ethereum vault has not seen this exit root yet; checking again in {} s.",
                        wait_s.max(1)
                    ));
                }
                SendBackOutage::Other(e) => {
                    v["busy"] = json!(e == lez::BUSY_TEXT || e == SLOW_ENDPOINT_NOTE);
                    v["note"] = json!(e);
                }
            }
        } else if r["burn_watch_only"] == true
            && matches!(r["stage"].as_str(), Some("planned" | "approve"))
        {
            if let Some(msg) = r["burn_watch_note"].as_str() {
                v["note"] = json!(msg);
            }
        }
        Ok(v)
    }

    fn sb_wait(&self, r: &Value) -> Value {
        let now = crate::delay::now_s();
        match r["stage"].as_str().unwrap_or("") {
            "burning" => json!({ "what": "its block on the bridge test network", "seconds": 15 }),
            "checking" => {
                let no_receipt_lookup = r["burn_receipt_unsupported"] == true
                    || !r["burn_tx"].as_str().is_some_and(|s| !s.is_empty());
                if no_receipt_lookup {
                    json!({ "what": "the next bridge update on Ethereum to confirm the burn's result", "seconds": null })
                } else if r["burn_check_vault"] == true {
                    json!({ "what": "the receipt or the next bridge update on Ethereum to confirm the burn's result", "seconds": null })
                } else {
                    json!({ "what": "the burn transaction's receipt on the bridge test network", "seconds": 15 })
                }
            }
            "burned" => json!({ "what": "the next update on Ethereum (the bridge operator, by hand today)", "seconds": null }),
            "recorded" | "proving" | "proved" | "wrapped" => {
                let vault_at = r["releasable_at"].as_u64().unwrap_or(0);
                let priv_at = r["release_after"].as_u64().unwrap_or(vault_at);
                let overridden = r["claim_early"] == true;
                if vault_at == 0 {
                    json!({ "what": "the Ethereum vault to see this exit root", "until": null, "seconds": null })
                } else if now < vault_at {
                    json!({ "what": "the vault's one-hour delay", "until": vault_at, "seconds": vault_at.saturating_sub(now), "release_after": priv_at })
                } else if !overridden && now < priv_at {
                    json!({
                        "what": format!("random privacy delay ({})", crate::delay::RELEASE_DELAY_WHY),
                        "until": priv_at,
                        "seconds": priv_at.saturating_sub(now),
                        "privacy_delay": true,
                    })
                } else {
                    json!({ "what": "the vault's one-hour delay", "until": vault_at, "seconds": 0 })
                }
            }
            _ => Value::Null,
        }
    }

    fn sb_advance(&mut self, r: &mut Value, reads: &mut Value) -> Result<(), SendBackOutage> {
        let d = self.sb_dep(r).map_err(SendBackOutage::Other)?;
        let mut releasable_at_unknown = false;
        let bump = |reads: &mut Value, k: &str, n: u64| reads[k] = json!(reads[k].as_u64().unwrap_or(0) + n);
        let map_lez = SendBackOutage::from_lez_problem;
        let map_eth = |e: String| -> SendBackOutage {
            if crate::retry::is_eth_outage(&e) {
                SendBackOutage::EthOutage
            } else {
                SendBackOutage::Other(e)
            }
        };
        // Part A: the wallet's request, then the relay.
        if r["stage"] == "approve" {
            if let Some(rid) = r["request"].as_str().filter(|x| *x != "unanswered").map(str::to_owned) {
                let s = wallet::names_once("request_status", json!([rid])).map_err(|f| SendBackOutage::Other(f.text()))?;
                match s["state"].as_str() {
                    Some("done") => {
                        let tx = s["transaction"].as_str().ok_or_else(|| SendBackOutage::Other("the Names Wallet signed but gave no transaction".into()))?.to_owned();
                        // Check LEZ blocks first: if an earlier relay post landed before a restart,
                        // advance cleanly to `burned` without posting a second time or returning an error.
                        // If an earlier post failed ambiguously, wait for bounded block/nonce patience
                        // before re-posting the same signed burn.
                        let ready_to_post = if r["burn_may_have_posted"] == true {
                            match self.sb_check_ambiguous_burn(r)? {
                                BurnAmbiguity::Landed(_) | BurnAmbiguity::Checking(_) | BurnAmbiguity::Reverted(_) => false,
                                BurnAmbiguity::Wait => return Err(SendBackOutage::BurnAmbiguous),
                                BurnAmbiguity::Capped => {
                                    if let Some(note) = r["burn_watch_note"].as_str() {
                                        return Err(SendBackOutage::BurnAmbiguousWatch(note.to_owned()));
                                    }
                                    return Err(SendBackOutage::BurnAmbiguousCapped);
                                }
                                BurnAmbiguity::ClearToRetry => true,
                            }
                        } else {
                            let seen = self.sb_seen(r)?;
                            self.sb_put(r).map_err(SendBackOutage::Other)?;
                            matches!(seen, BurnSeen::NotSeen)
                        };
                        if ready_to_post {
                            let tx_clean = tx.trim().trim_start_matches("0x");
                            if tx_clean.is_empty()
                                || tx_clean.len() % 2 != 0
                                || !tx_clean.bytes().all(|b| b.is_ascii_hexdigit())
                                || tx_clean.len() > 2 * 16 * 1024
                            {
                                return Err(SendBackOutage::Other(
                                    "give the signed transaction as hex, as the Names Wallet returned it".into(),
                                ));
                            }
                            self.sb_post_burn(r, tx_clean)?;
                        }
                    }
                    Some("rejected") | Some("expired") | Some("cancelled") => {
                        r["request"] = Value::Null;
                        r["stage"] = json!("planned");
                    }
                    _ => {}
                }
            }
        }
        // The settlement service, when it has this send-back: its stage, its seal, its release.
        if let Some(sid) = r["settle_id"].as_str().map(str::to_owned) {
            if r["stage"] != "released" && r["settle_failed"] != true {
                let settle_key = format!("sb_settle:{}", r["id"].as_str().unwrap_or_default());
                let retry_now = crate::retry::clock::now_ms();
                if let Some((_net, rem)) = self.relayed.backoff.active(&settle_key, retry_now) {
                    r["settle_note"] = json!(format!(
                        "The LEZ settlement service can't be asked right now; the app will keep trying (next check in {} s).",
                        rem.max(1)
                    ));
                } else {
                    bump(reads, "lez", 1);
                    // Never fatal: a stopped or rolled-back service must not stop the chain reads below
                    // (the release seen on Sepolia, the manual fallbacks).
                    let raw = self
                        .lez_rpc_for(&d)
                        .map_err(|e| lez::Problem::new(e.code, e.message))
                        .and_then(|rpc| rpc.call("bridge_settleStatus", json!([sid])));
                    let v = match raw {
                        Ok(v) if v.get("ok").and_then(Value::as_bool).is_some() => {
                            self.relayed.backoff.reset(&settle_key);
                            v
                        }
                        Ok(_) => {
                            let (_, wait_s) = self.relayed.backoff.record_failure(&settle_key, retry_now, crate::retry::LEZ_NETWORK, None);
                            r["settle_note"] = json!(format!(
                                "The LEZ settlement service can't be asked right now; the app will keep trying (next check in {} s).",
                                wait_s.max(1)
                            ));
                            json!({ "ok": null })
                        }
                        Err(p) => {
                            let (_, wait_s) = self.relayed.backoff.record_failure(&settle_key, retry_now, crate::retry::LEZ_NETWORK, p.retry_after);
                            r["settle_note"] = json!(format!(
                                "The LEZ settlement service can't be asked right now; the app will keep trying (next check in {} s).",
                                wait_s.max(1)
                            ));
                            json!({ "ok": null })
                        }
                    };
                    if v["ok"] == false && v["code"] == "unknown" {
                        // The service lost it (a reset): it can be handed over again.
                        r["settle_failed"] = json!(true);
                        r["settle"] = json!({ "stage": "failed", "error": "The settlement service no longer has this send-back; finish it again." });
                    }
                    if v["ok"] == true {
                        r["settle_note"] = Value::Null;
                        r["settle"] = json!({ "stage": v["stage"], "text": v["text"], "releasable_at": v["releasable_at"], "run": v["run"] });
                        if let Some(seal) = v["seal"].as_str() {
                            r["seal"] = json!(seal);
                        }
                        match v["stage"].as_str() {
                            Some("released") => {
                                Self::clear_settle_ambiguous(r);
                                r["released_tx"] = v["tx"].clone();
                                r["stage"] = json!("released");
                                return Ok(());
                            }
                            Some("failed") => {
                                r["settle_failed"] = json!(true);
                                r["settle"]["error"] = v["error"].clone();
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if matches!(r["stage"].as_str(), Some("planned") | Some("approve") | Some("burning")) {
            // Found by its exit commitment in the bridge test network's blocks, whoever sent it.
            let rpc = self.lez_rpc_for(&d).map_err(|e| SendBackOutage::Other(e.message))?;
            let raw_rpc = self.lez_raw_rpc_for(&d).map_err(|e| SendBackOutage::Other(e.message))?;
            let e = hex32(r["exit_commitment"].as_str().unwrap_or_default()).map_err(SendBackOutage::Other)?;
            bump(reads, "lez", 1);
            let tip_started = wallet::clock::now_ms();
            let tip = rpc
                .call("getLastBlockId", json!([]))
                .and_then(|v| lez::parse_tip_height(&v))
                .map_err(map_lez)?;
            let tip_fast = wallet::clock::now_ms().saturating_sub(tip_started) < lez::SCAN_FAST_READ_MS;
            let scanned_to = r["scanned_to"].as_u64().unwrap_or(tip);
            let Some(from) = scanned_to.checked_add(1) else {
                return Err(SendBackOutage::Other(format!("send-back record has an out-of-range scanned_to block height ({scanned_to})")));
            };
            let to = tip.min(from.saturating_add(SCAN_PER_POLL - 1));
            if from <= to {
                // Resumes where it stopped: `scanned_to` and `scan_range` are kept even when a read fails.
                let scan = lez::scan_blocks(raw_rpc.as_ref(), &self.data, &e, from, to, Self::sb_scan_range(r));
                bump(reads, "lez", scan.reads);
                r["scanned_to"] = json!(scanned_to.max(scan.last));
                Self::sb_update_scan_range(r, &scan, tip_fast);
                if let Some(b) = scan.found {
                    Self::mark_burn_included(r, b);
                } else if let Some(p) = scan.problem {
                    return Err(map_lez(p));
                }
            }
        }
        if r["stage"] == "burning" {
            let rpc = self.lez_rpc_for(&d).map_err(|e| SendBackOutage::Other(e.message))?;
            bump(reads, "lez", 1);
            let blk = lez::tx_block(rpc.as_ref(), r["burn_tx"].as_str().unwrap_or_default()).map_err(map_lez)?;
            if let Some(b) = blk {
                Self::mark_burn_included(r, b);
            }
        }
        if r["stage"] == "checking" {
            let burn_block = r["burn_block"].as_u64();
            if self.sb_check_burn_result(r, &d)? {
                bump(reads, "lez", 1);
            }
            if r["stage"] == "checking" && r["burn_check_vault"] == true {
                let gate_tip = match self.committee_gate(&d) {
                    Ok(Some(gate)) => {
                        bump(reads, "sepolia", 1);
                        let eth = self.eth_for(d.chain_id).map_err(&map_eth)?;
                        let state = crate::vault::read_committee_gate_state(eth.as_ref(), &gate)
                            .map_err(&map_eth)?;
                        Some(state.checkpoint_tip_id)
                    }
                    Ok(None) => None,
                    Err(e) => return Err(map_eth(e)),
                };
                let has_gate = gate_tip.is_some();
                bump(reads, "sepolia", 4);
                let (ups, _) = self.sb_updates_typed(&d).map_err(|e| {
                    if e.transient {
                        SendBackOutage::EthOutage
                    } else {
                        SendBackOutage::Other(e.message)
                    }
                })?;
                let leaf = hex32(r["exit_leaf"].as_str().unwrap_or_default()).map_err(SendBackOutage::Other)?;
                if let Some(u) = ups.iter().find(|u| u.leaves.contains(&leaf)) {
                    let pos = u.leaves.iter().position(|l| *l == leaf).unwrap() as u64;
                    let token = util::eth_address(r["eth_token"].as_str().unwrap_or_default()).map_err(SendBackOutage::Other)?;
                    let at = {
                        let eth = self.eth_for(d.chain_id).map_err(&map_eth)?;
                        Words(&eth.call(&d.vault, &eth::calldata("releasableAt(address,bytes32)", &[eth::word_address(&token), u.exit_root])).map_err(&map_eth)?)
                            .u64(0)
                            .map_err(&map_eth)?
                    };
                    r["burn_check_vault"] = Value::Null;
                    r["burn_receipt_unsupported"] = Value::Null;
                    r["burn_check_note"] = Value::Null;
                    r["leaf_index"] = json!(u.first + pos);
                    r["root"] = json!(hex0x(&u.exit_root));
                    r["root_leaves"] = json!(u.first + u.leaves.len() as u64);
                    r["update_tx"] = json!(u.tx);
                    if at > 0 {
                        r["releasable_at"] = json!(at);
                        let _ = crate::delay::ensure_exit_release_after(r, at, crate::delay::now_s());
                    } else {
                        r["releasable_at"] = Value::Null;
                        releasable_at_unknown = true;
                    }
                    r["stage"] = json!("recorded");
                } else if let (Some(ct), Some(bb)) = (gate_tip, burn_block) {
                    if ct >= bb {
                        Self::mark_burn_reverted(r);
                    }
                }
                if r["stage"] == "checking" {
                    let has_burn_tx = r["burn_tx"].as_str().is_some_and(|s| !s.is_empty());
                    if r["burn_receipt_unsupported"] == true {
                        r["burn_check_note"] = json!(if has_gate {
                            RECEIPT_UNSUPPORTED_NOTE_GATE
                        } else {
                            RECEIPT_UNSUPPORTED_NOTE_NO_GATE
                        });
                    } else if !has_burn_tx {
                        r["burn_check_note"] = json!(if has_gate {
                            NO_BURN_TX_NOTE_GATE
                        } else {
                            NO_BURN_TX_NOTE_NO_GATE
                        });
                    } else {
                        r["burn_check_note"] = Value::Null;
                    }
                }
            }
        }
        if r["stage"] == "burned" {
            bump(reads, "sepolia", 4);
            let (ups, _) = self.sb_updates_typed(&d).map_err(|e| {
                if e.transient {
                    SendBackOutage::EthOutage
                } else {
                    SendBackOutage::Other(e.message)
                }
            })?;
            let leaf = hex32(r["exit_leaf"].as_str().unwrap_or_default()).map_err(SendBackOutage::Other)?;
            if let Some(u) = ups.iter().find(|u| u.leaves.contains(&leaf)) {
                let pos = u.leaves.iter().position(|l| *l == leaf).unwrap() as u64;
                let token = util::eth_address(r["eth_token"].as_str().unwrap_or_default()).map_err(SendBackOutage::Other)?;
                let at = {
                    let eth = self.eth_for(d.chain_id).map_err(&map_eth)?;
                    Words(&eth.call(&d.vault, &eth::calldata("releasableAt(address,bytes32)", &[eth::word_address(&token), u.exit_root])).map_err(&map_eth)?)
                        .u64(0)
                        .map_err(&map_eth)?
                };
                // Save all recorded fields together only after every read succeeded (never half-written).
                r["leaf_index"] = json!(u.first + pos);
                r["root"] = json!(hex0x(&u.exit_root));
                r["root_leaves"] = json!(u.first + u.leaves.len() as u64);
                r["update_tx"] = json!(u.tx);
                if at > 0 {
                    r["releasable_at"] = json!(at);
                    let _ = crate::delay::ensure_exit_release_after(r, at, crate::delay::now_s());
                } else {
                    // Vault returns 0 while the root is still unknown: never store 0 as a timestamp.
                    r["releasable_at"] = Value::Null;
                    releasable_at_unknown = true;
                }
                r["stage"] = json!("recorded");
            }
        }
        let dir = self.sb_dir(r["id"].as_str().unwrap_or_default());
        if matches!(r["stage"].as_str(), Some("recorded") | Some("proving")) {
            if dir.join("receipt.bin").exists() || dir.join("run/prove/receipt.bin").exists() {
                r["stage"] = json!("proved");
                // The proof is made: the exit secret's file (the stand-in's) is not needed any more.
                let _ = std::fs::remove_file(dir.join("k"));
            } else if let Some(j) = r["prove_job"].as_str() {
                let s = self.runner().state(j).unwrap_or(Value::Null);
                r["stage"] = json!(if s["state"] == "running" { "proving" } else { "recorded" });
                if s["state"] == "failed" {
                    r["prove_error"] = s["error"].clone();
                    r["prove_job"] = Value::Null;
                }
            }
        }
        if matches!(r["stage"].as_str(), Some("recorded") | Some("proving") | Some("proved") | Some("wrapped")) {
            // Read again until it has passed (or while the vault does not know the root yet):
            // a lowered delay brings it forward (never later).
            let now = crate::delay::now_s();
            if !releasable_at_unknown && r["releasable_at"].as_u64().is_none_or(|a| a == 0 || now < a) {
                let token = util::eth_address(r["eth_token"].as_str().unwrap_or_default()).map_err(SendBackOutage::Other)?;
                let root = hex32(r["root"].as_str().unwrap_or_default()).map_err(SendBackOutage::Other)?;
                bump(reads, "sepolia", 1);
                let at = {
                    let eth = self.eth_for(d.chain_id).map_err(&map_eth)?;
                    Words(&eth.call(&d.vault, &eth::calldata("releasableAt(address,bytes32)", &[eth::word_address(&token), root])).map_err(&map_eth)?)
                        .u64(0)
                        .map_err(&map_eth)?
                };
                if at > 0 {
                    r["releasable_at"] = json!(at);
                } else if r["releasable_at"].as_u64().is_none_or(|a| a == 0) {
                    // Vault still does not know the root: never store 0, keep re-reading with backoff.
                    r["releasable_at"] = Value::Null;
                    releasable_at_unknown = true;
                }
            }
            if let Some(at) = r["releasable_at"].as_u64().filter(|&t| t > 0) {
                let _ = crate::delay::ensure_exit_release_after(r, at, now);
            }
        }
        if matches!(r["stage"].as_str(), Some("proved") | Some("wrapped") | Some("releasable")) {
            let now = crate::delay::now_s();
            if let Some(at) = r["releasable_at"].as_u64().filter(|&t| t > 0) {
                let _ = crate::delay::ensure_exit_release_after(r, at, now);
            }
            if r["seal"].is_string() {
                let vault_ready = r["releasable_at"].as_u64().is_some_and(|a| a > 0 && now >= a);
                let privacy_ready = r["release_after"].as_u64().is_some_and(|a| now >= a) || r["claim_early"] == true;
                r["stage"] = json!(if vault_ready && privacy_ready { "releasable" } else { "wrapped" });
            }
        }
        if matches!(r["stage"].as_str(), Some("recorded") | Some("proving") | Some("proved") | Some("wrapped") | Some("releasable")) {
            let nf = hex32(r["release_nullifier"].as_str().unwrap_or_default()).map_err(SendBackOutage::Other)?;
            bump(reads, "sepolia", 1);
            let mut span_hints = self.relayed.log_reader.chain_span_hints(d.chain_id);
            let (spent, tx_hash, primary_key, has_fb, learned_spans) = {
                let eth = self.eth_for(d.chain_id).map_err(&map_eth)?;
                let primary_key = eth.provider_key();
                let has_fb = eth.has_fallbacks();
                let spent = Words(&eth.call(&d.vault, &eth::calldata("releaseNullifierSpent(bytes32)", &[nf])).map_err(&map_eth)?)
                    .boolean(0)
                    .map_err(&map_eth)?;
                if spent {
                    let latest = eth.block("latest").map_err(&map_eth)?.number;
                    let from = latest.saturating_sub(40_000).max(d.vault_create_block);
                    match eth::read_logs_range_with_spans(eth.as_ref(), &d.vault, &released_topic(), from, latest, &mut span_hints) {
                        Ok((logs, learned)) => {
                            let tx_hash = logs
                                .iter()
                                .find(|l| l["topics"][1].as_str().is_some_and(|t| t.eq_ignore_ascii_case(&hex0x(&nf))))
                                .map(|l| l["transactionHash"].clone());
                            (true, tx_hash, primary_key, has_fb, learned)
                        }
                        Err(_) => (true, None, primary_key, has_fb, Vec::new()),
                    }
                } else {
                    (false, None, primary_key, has_fb, Vec::new())
                }
            };
            for (owner, span) in learned_spans {
                self.relayed.log_reader.record_provider_span(d.chain_id, &owner, &primary_key, has_fb, span);
            }
            if spent {
                Self::clear_settle_ambiguous(r);
                r["stage"] = json!("released");
                if let Some(tx) = tx_hash {
                    r["released_tx"] = tx;
                }
            }
        }
        if releasable_at_unknown && r["stage"] != "released" {
            return Err(SendBackOutage::VaultRootUnknown);
        }
        Ok(())
    }

    /// The release witness, for a prover: the exit secret (from the wallet, by index), the public
    /// inputs and the leaves up to the root that recorded the exit.
    fn sb_witness(&mut self, r: &Value) -> Result<Result<([u8; 32], Value, Vec<[u8; 32]>), Value>, String> {
        if r["root"].is_null() {
            return Err("Ethereum hasn't recorded this send-back yet: the release proof can be made once it has".into());
        }
        let d = self.sb_dep(r)?;
        let cfg = hex32(&d.cfg_id)?;
        let token = util::eth_address(r["eth_token"].as_str().unwrap_or_default())?;
        let recipient = util::eth_address(r["recipient"].as_str().unwrap_or_default())?;
        let denom = units(r["denom"].as_str().unwrap_or("0"))?;
        let fee = units(r["max_relay_fee"].as_str().unwrap_or("0"))?;
        let ctx = wallet::exit_context(&cfg, &token, denom, &recipient, fee);
        let k = match wallet::app_secret(r["account"].as_str().unwrap_or_default(), wallet::SCOPE_EXIT, &ctx, wallet::TAG_EXIT, r["key_index"].as_u64().unwrap_or(0), 1)? {
            Values::Pending(req) => return Ok(Err(Self::secret_needs_exit(&req)?)),
            Values::Granted(v) => v[0],
        };
        if hex0x(&wallet::exit_commitment(&k, &recipient, &token, denom, fee, &cfg)) != r["exit_commitment"].as_str().unwrap_or_default() {
            return Err("the Names Wallet gives another exit secret than this send-back was made with (another account or wallet?)".into());
        }
        let (_, leaves) = self.sb_updates(&d)?;
        let n = r["root_leaves"].as_u64().unwrap_or(0) as usize;
        let leaves = leaves.get(..n).ok_or("the vault's exit tree is shorter than when this send-back was recorded")?.to_vec();
        if hex0x(&root_of(&leaves)) != r["root"].as_str().unwrap_or_default() {
            return Err("the exit leaves read now don't give the recorded root".into());
        }
        // Self-release: no relay fee, no relayer (the person sends `release` from the page).
        let inputs = json!({
            "eth_dest": r["recipient"], "token": r["eth_token"], "denom": r["denom"], "denom_index": r["denom_index"], "max_relay_fee": r["max_relay_fee"],
            "cfg_id": d.cfg_id, "index": r["leaf_index"], "relayer": eth::addr_hex(&[0; 20]), "relay_fee": "0", "vault": eth::addr_hex(&d.vault), "root": r["root"],
            "release_nullifier": r["release_nullifier"], "leaves": "leaves.txt",
        });
        Ok(Ok((k, inputs, leaves)))
    }

    fn release_args(inputs: &Value, leaves: &std::path::Path, out: &std::path::Path, image: &str) -> Vec<String> {
        let s = |k: &str| inputs[k].as_str().map(str::to_owned).unwrap_or_else(|| inputs[k].to_string());
        vec![
            "release".into(), "--secret-file".into(), "/dev/stdin".into(), "--eth-dest".into(), s("eth_dest"), "--token".into(), s("token"), "--denom".into(), s("denom"),
            "--max-relay-fee".into(), s("max_relay_fee"), "--cfg-id".into(), s("cfg_id"), "--leaves".into(), leaves.display().to_string(), "--index".into(), s("index"),
            "--relayer".into(), s("relayer"), "--relay-fee".into(), s("relay_fee"), "--out".into(), out.display().to_string(), "--image-id".into(), image.to_owned(), "--prove".into(),
        ]
    }

    /// `send_back_witness(id)`: today's stand-in for the helper: the files a prover run reads.
    pub(crate) fn send_back_witness_now(&mut self, id: &str) -> Result<Value, String> {
        let r = self.sb_get(id)?;
        let (k, inputs, leaves) = match self.sb_witness(&r)? {
            Ok(x) => x,
            Err(needs) => return Ok(needs),
        };
        let dir = self.sb_dir(id);
        util::private_dir(&dir).map_err(|e| e.to_string())?;
        util::write_private(&dir.join("k"), hex0x(&k).as_bytes()).map_err(|e| e.to_string())?;
        util::write_private(&dir.join("leaves.txt"), leaves.iter().map(|l| hex0x(l) + "\n").collect::<String>().as_bytes()).map_err(|e| e.to_string())?;
        util::write_private(&dir.join("inputs.json"), serde_json::to_vec_pretty(&inputs).unwrap_or_default().as_slice()).map_err(|e| e.to_string())?;
        let s = |k: &str| inputs[k].as_str().map(str::to_owned).unwrap_or_else(|| inputs[k].to_string());
        let command = format!(
            "prove-release-rc3.sh --out {} --secret-file {} --eth-dest {} --token {} --denom {} --denom-index {} --max-relay-fee {} --leaves {} --index {} --relayer {} --relay-fee 0 --vault {}",
            dir.join("run").display(), dir.join("k").display(), s("eth_dest"), s("token"), s("denom"), s("denom_index"), s("max_relay_fee"),
            dir.join("leaves.txt").display(), s("index"), s("relayer"), s("vault")
        );
        Ok(json!({ "id": id, "dir": dir.display().to_string(), "secret_file": dir.join("k").display().to_string(), "inputs": dir.join("inputs.json").display().to_string(),
                   "leaves": dir.join("leaves.txt").display().to_string(), "receipt": dir.join("run/prove/receipt.bin").display().to_string(), "command": command,
                   "note": "The file k holds this exit's secret (mode 600). It can only release to the recipient fixed in the burn; it shows which burn pays which address. Delete it after the proof." }))
    }

    /// `send_back_prove(id)`: starts the release prover (the helper) when one is set.
    pub(crate) fn send_back_prove_now(&mut self, id: &str) -> Result<Value, String> {
        let mut r = self.sb_get(id)?;
        if r["stage"] == "released" {
            return Err("This exit is already released on Ethereum; nothing was started.".into());
        }
        if !self.sb_receipt(&r).is_null() {
            return self.send_back_status_now(id);
        }
        if self.cfg.release_prover.is_empty() {
            return Ok(json!({ "needs": "prover", "request": null,
                "message": "This computer has no release prover set up yet. Until the helper ships with the bridge module, use \"Write the proof inputs\" and run the proof with the bridge operator's script." }));
        }
        let (k, inputs, leaves) = match self.sb_witness(&r)? {
            Ok(x) => x,
            Err(needs) => return Ok(needs),
        };
        let dir = self.sb_dir(id);
        util::private_dir(&dir).map_err(|e| e.to_string())?;
        util::write_private(&dir.join("leaves.txt"), leaves.iter().map(|l| hex0x(l) + "\n").collect::<String>().as_bytes()).map_err(|e| e.to_string())?;
        let mut argv = self.cfg.release_prover.clone();
        let image = {
            let d = self.sb_dep(&r)?;
            let eth = self.eth_for(d.chain_id)?;
            Words(&eth.call(&d.vault, &eth::calldata("releaseImageId()", &[]))?).word(0)?
        };
        argv.extend(Self::release_args(&inputs, &dir.join("leaves.txt"), &dir, &hex0x(&image)));
        let mut cmd = std::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]).env("RISC0_PROVER", "local").env("RAYON_NUM_THREADS", "4");
        let job = self.start_job(Spec {
            kind: "release_proof".into(), subject: id.to_owned(), steps: vec![cmd], dry_run: false, guarded: false,
            prove_estimate_s: PROOF_S, peak_estimate_mb: PROOF_PEAK_MB, meta: json!({ "send_back": id }), inputs: vec![Some(hex0x(&k).into_bytes())],
        })?;
        r["prove_job"] = job["id"].clone();
        r["stage"] = json!("proving");
        self.sb_put(&r)?;
        Ok(json!({ "id": id, "job": job, "stage": "proving", "text": stage_text("proving") }))
    }

    /// `send_back_seal(id, seal)`: attaches the Groth16 seal once Sepolia's verifier accepts it.
    pub(crate) fn send_back_seal_now(&mut self, id: &str, seal: &str) -> Result<Value, String> {
        let mut r = self.sb_get(id)?;
        if r["root"].is_null() {
            return Err("Ethereum hasn't recorded this send-back yet".into());
        }
        let seal = util::hex_bytes(seal.trim())?;
        if seal.len() != withdraw::SEAL_LEN || seal[..4] != withdraw::SELECTOR {
            return Err("that is not a 260-byte seal for RISC Zero's Groth16 verifier 3.1.0 (it starts 0xe71e6620)".into());
        }
        let d = self.sb_dep(&r)?;
        let journal = self.sb_journal(&r)?;
        let digest = sha256(&[&journal]);
        {
            let eth = self.eth_for(d.chain_id)?;
            let gate = Words(&eth.call(&d.vault, &eth::calldata("verifier()", &[]))?).address(0)?;
            let image = Words(&eth.call(&d.vault, &eth::calldata("releaseImageId()", &[]))?).word(0)?;
            if let Err(e) = eth.call(&gate, &verify_calldata(&seal, &image, &digest)) {
                return Err(format!("Sepolia's verifier refused this proof for this send-back ({e}); nothing was kept"));
            }
        }
        r["seal"] = json!(hex0x(&seal));
        self.sb_put(&r)?;
        self.send_back_status_now(id)
    }

    fn sb_journal(&self, r: &Value) -> Result<Vec<u8>, String> {
        let d = self.sb_dep(r)?;
        Ok(release_journal(
            &hex32(&d.cfg_id)?,
            &hex32(r["root"].as_str().unwrap_or_default())?,
            &hex32(r["release_nullifier"].as_str().unwrap_or_default())?,
            &util::eth_address(r["eth_token"].as_str().unwrap_or_default())?,
            units(r["denom"].as_str().unwrap_or("0"))?,
            &util::eth_address(r["recipient"].as_str().unwrap_or_default())?,
            &[0; 20],
            0,
        ))
    }

    /// `send_back_release_code(id)`: the code the bridge page sends `release` with.
    pub(crate) fn send_back_release_code_now(&self, id: &str) -> Result<Value, String> {
        let mut r = self.sb_get(id)?;
        let seal = r["seal"].as_str().ok_or("there is no proof for this send-back yet")?.to_owned();
        let now_s = crate::delay::now_s();
        let rel_at = r["releasable_at"].as_u64().unwrap_or(0);
        if rel_at == 0 && r["root"].is_string() {
            return Err(VAULT_ROOT_UNKNOWN_WAIT_TEXT.to_owned());
        }
        let (delay_state, changed) = crate::delay::ensure_exit_release_after(&mut r, rel_at, now_s)?;
        if changed {
            self.sb_put(&r)?;
        }
        crate::delay::check_release_ready_or_recorded(&delay_state, now_s)?;
        let d = self.sb_dep(&r)?;
        let code = ReleaseCode {
            chain_id: d.chain_id,
            vault: d.vault,
            root: hex32(r["root"].as_str().unwrap_or_default())?,
            nullifier: hex32(r["release_nullifier"].as_str().unwrap_or_default())?,
            token: util::eth_address(r["eth_token"].as_str().unwrap_or_default())?,
            denom_index: r["denom_index"].as_u64().unwrap_or(0) as u32,
            recipient: util::eth_address(r["recipient"].as_str().unwrap_or_default())?,
            relayer: [0; 20],
            relay_fee: 0,
            seal: util::hex_bytes(&seal)?,
        }
        .encode()
        .map_err(|e| e.message)?;
        let mut v = self.sb_view(&r);
        v["release_code"] = json!(code);
        v["release_link"] = json!(format!("https://nameswallet.app/bridge/#{code}"));
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTOR: &str = include_str!("../testdata/public-burn-v1.json");
    const PRIVATE_VECTOR: &str = include_str!("../testdata/private-burn-call-v1.json");

    #[test]
    fn the_module_builds_the_golden_vector_s_burn() {
        let v: Value = serde_json::from_str(VECTOR).unwrap();
        let (i, e) = (&v["inputs"], &v["expected"]);
        let id = |x: &Value| util::lez_account(x.as_str().unwrap().trim_start_matches("Public/")).unwrap();
        let h = |x: &Value| hex32(x.as_str().unwrap()).unwrap();
        let (cfg, k) = (h(&i["cfg_id"]), h(&i["exit_secret"]));
        let dest = util::eth_address(i["eth_dest"].as_str().unwrap()).unwrap();
        let token = util::eth_address(i["eth_token"].as_str().unwrap()).unwrap();
        let denom: u128 = i["denom"].as_str().unwrap().parse().unwrap();
        let fee: u128 = i["max_relay_fee"].as_str().unwrap().parse().unwrap();
        let ex = wallet::exit_commitment(&k, &dest, &token, denom, fee, &cfg);
        assert_eq!(hex0x(&ex), e["exit_commitment"]);
        assert_eq!(hex0x(&wallet::release_nullifier(&k)), e["release_nullifier"]);
        assert_eq!(hex0x(&exit_leaf(&cfg, &token, denom, &ex)), e["exit_leaf"]);
        let bridge = id(&i["bridge_program"]);
        assert_eq!(lez::b58(&lez::pda(&bridge, &lez::CONFIG_SEED)), e["config_pda"]);
        let m = burn_message(&id(&i["definition"]), denom, &bridge, &ex);
        assert_eq!(m.len() as u64, e["message_len"].as_u64().unwrap());
        let call = burn_call(&id(&i["token_program"]), &id(&i["definition"]), &bridge, &m, i["payer"].as_str().unwrap(), i["gas_limit"].as_u64().unwrap(), i["max_fee"].as_str().unwrap().parse().unwrap());
        assert_eq!(call, e["call"]);
    }

    #[test]
    fn the_module_builds_the_golden_vector_s_private_burn() {
        let v: Value = serde_json::from_str(PRIVATE_VECTOR).unwrap();
        let (i, e) = (&v["inputs"], &v["expected"]);
        let id = |x: &Value| util::lez_account(x.as_str().unwrap()).unwrap();
        let h = |x: &Value| hex32(x.as_str().unwrap()).unwrap();
        let (cfg, k) = (h(&i["cfg_id"]), h(&i["exit_secret"]));
        let dest = util::eth_address(i["eth_dest"].as_str().unwrap()).unwrap();
        let token = util::eth_address(i["eth_token"].as_str().unwrap()).unwrap();
        let denom: u128 = i["denom"].as_str().unwrap().parse().unwrap();
        let fee: u128 = i["max_relay_fee"].as_str().unwrap().parse().unwrap();
        let ex = wallet::exit_commitment(&k, &dest, &token, denom, fee, &cfg);
        assert_eq!(hex0x(&ex), e["exit_commitment"]);
        let bridge = id(&i["bridge_program"]);
        let tp = id(&i["token_program"]);
        let def = id(&i["definition"]);
        assert_eq!(lez::b58(&lez::pda(&bridge, &lez::CONFIG_SEED)), e["config_pda"]);
        let m = burn_message(&def, denom, &bridge, &ex);
        assert_eq!(m.len() as u64, e["message_len"].as_u64().unwrap());
        let call = private_burn_call(&tp, &def, &bridge, denom, &ex, crate::config::DEFAULT_MAX_FEE);
        assert_eq!(call, e["call"]);
    }

    fn log(first: u64, root: [u8; 32], leaves: &[[u8; 32]], block: u64) -> Value {
        let mut d = Vec::new();
        d.extend([0u8; 32]);
        d.extend([1u8; 32]);
        d.extend(root);
        d.extend(eth::word_u64(first));
        d.extend(eth::word_u64(0xa0));
        d.extend(eth::word_u64(leaves.len() as u64));
        for l in leaves {
            d.extend(l);
        }
        json!({ "data": hex0x(&d), "blockNumber": format!("0x{block:x}"), "transactionHash": "0xab" })
    }

    #[test]
    fn the_exit_tree_is_rebuilt_from_the_update_logs_and_a_short_set_is_refused() {
        let l: Vec<[u8; 32]> = (1..=5u8).map(|x| [x; 32]).collect();
        let a = parse_update(&log(0, root_of(&l[..2]), &l[..2], 10)).unwrap();
        let b = parse_update(&log(2, root_of(&l), &l[2..], 20)).unwrap();
        assert_eq!(b.first, 2);
        assert_eq!(b.leaves.len(), 3);
        assert_eq!(exit_tree(&[b.clone(), a.clone()], 5, &root_of(&l)).unwrap(), l);
        assert!(exit_tree(&[b.clone()], 5, &root_of(&l)).unwrap_err().contains("skip"));
        assert!(exit_tree(&[a.clone()], 5, &root_of(&l)).is_err(), "fewer leaves than exitCount()");
        let mut bad = b.clone();
        bad.exit_root = [9; 32];
        assert!(exit_tree(&[a, bad], 5, &root_of(&l)).is_err());
        assert_eq!(root_of(&[]), crate::relayed::zero_hashes()[32]);
    }

    #[test]
    fn the_release_digest_and_verify_call_are_the_vault_s() {
        let j = release_journal(&[1; 32], &[2; 32], &[3; 32], &[4; 20], 5, &[6; 20], &[0; 20], 0);
        assert_eq!(j.len(), 256);
        assert_eq!(&j[96 + 12..128], &[4u8; 20]);
        let seal = [withdraw::SELECTOR.to_vec(), vec![7u8; 256]].concat();
        let c = verify_calldata(&seal, &[8; 32], &[9; 32]);
        assert_eq!(&c[..4], &util::selector("verify(bytes,bytes32,bytes32)"));
        assert_eq!(c.len(), 4 + 32 * 4 + 288);
        assert_eq!(Words(&c[4..]).u64(3).unwrap(), 260);
    }

    #[test]
    fn the_topics_are_the_vault_s_events() {
        assert_eq!(update_topic(), util::keccak(b"StateUpdated(bytes32,bytes32,bytes32,uint64,bytes32[])"));
        assert_eq!(EXIT_LEAF_TAG, util::keccak(b"RFP022/exit-leaf/v1"));
    }
}
