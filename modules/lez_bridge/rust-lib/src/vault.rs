//! What the Ethereum vault says: per-token config, caps and usage, relay-fee menus, delay,
//! freezes, roles, counters and the deposit tree. All reads (`eth_call`).

use crate::eth::{addr_hex, calldata, word_address, word_u64, EthSource, Words};
use crate::util::{checksum_address, hex0x, keccak};
use serde_json::{json, Value};

/// `updateImageId` of the Sepolia demo vaults: a placeholder, so no exit can ever be released.
pub fn demo_update_image() -> [u8; 32] {
    keccak(b"RFP022/demo/no-update-image")
}

/// The calls one registry read makes, in a fixed order: the globals, then per token.
pub fn registry_calls(tokens: &[[u8; 20]], denoms_per_token: &[usize]) -> Vec<(String, Vec<u8>)> {
    let mut calls: Vec<(String, Vec<u8>)> = [
        "depositCount()",
        "depositRoot()",
        "globalDepositsFrozen()",
        "globalReleasesFrozen()",
        "globalCapState()",
        "minReleaseDelay()",
        "cfgId()",
        "admin()",
        "freezer()",
        "feeRecipient()",
        "pendingAdmin()",
        "updateImageId()",
        "exitCount()",
        "adminDelay()",
        "reclaimsFrozen()",
    ]
    .iter()
    .map(|s| (s.to_string(), calldata(s, &[])))
    .collect();
    for (t, n) in tokens.iter().zip(denoms_per_token) {
        let a = word_address(t);
        for s in ["tokenConfig(address)", "capState(address)", "releaseDelayState(address)", "capWeight(address)"] {
            calls.push((format!("{s}@{}", addr_hex(t)), calldata(s, &[a])));
        }
        for i in 0..*n {
            calls.push((format!("relayFeeMenu(address,uint32)@{}#{i}", addr_hex(t)), calldata("relayFeeMenu(address,uint32)", &[a, word_u64(i as u64)])));
            calls.push((format!("counters(address,uint256)@{}#{i}", addr_hex(t)), calldata("counters(address,uint256)", &[a, word_u64(i as u64)])));
        }
    }
    calls
}

/// The vault's state for the registry view. `tokens` are the bridge's registered tokens and how
/// many denominations each has (from the LEZ config), so the relay-fee menus can be read.
pub fn read(eth: &dyn EthSource, vault: &[u8; 20], tokens: &[[u8; 20]], denoms_per_token: &[usize]) -> Result<Value, String> {
    let calls = registry_calls(tokens, denoms_per_token);
    let data: Vec<Vec<u8>> = calls.iter().map(|(_, d)| d.clone()).collect();
    let answers = eth.calls(vault, &data)?;
    let get = |key: &str| -> Result<Vec<u8>, String> {
        let i = calls.iter().position(|(k, _)| k == key).ok_or_else(|| format!("no call {key}"))?;
        answers[i].clone().map_err(|e| format!("the vault's {}: {e}", key.split('@').next().unwrap_or(key)))
    };
    let g = |key: &str| get(key);
    let count = Words(&g("depositCount()")?).u64(0)?;
    let global_cap = g("globalCapState()")?;
    let gc = Words(&global_cap);
    let update_image = Words(&g("updateImageId()")?).word(0)?;
    let admin_delay_s = g("adminDelay()").ok().and_then(|b| Words(&b).u64(0).ok());
    let reclaims_frozen = g("reclaimsFrozen()").ok().and_then(|b| Words(&b).boolean(0).ok());
    let mut out_tokens = Vec::new();
    for (t, n) in tokens.iter().zip(denoms_per_token) {
        let a = addr_hex(t);
        let cfg = get(&format!("tokenConfig(address)@{a}"))?;
        let c = Words(&cfg);
        let cap = get(&format!("capState(address)@{a}"))?;
        let cs = Words(&cap);
        let delay = get(&format!("releaseDelayState(address)@{a}"))?;
        let ds = Words(&delay);
        let weight = Words(&get(&format!("capWeight(address)@{a}"))?).dec(0)?;
        let mut menus = Vec::new();
        let mut counters = Vec::new();
        for i in 0..*n {
            let m = get(&format!("relayFeeMenu(address,uint32)@{a}#{i}"))?;
            // A bare `uint256[]` return: head word 0 is the offset.
            menus.push(Value::from(Words(&m).dec_array(0)?));
            let k = get(&format!("counters(address,uint256)@{a}#{i}"))?;
            let kw = Words(&k);
            counters.push(json!({ "deposits": kw.u64(0)?, "claims": kw.u64(1)?, "burns": kw.u64(2)?, "releases": kw.u64(3)? }));
        }
        out_tokens.push(json!({
            "eth_token": a,
            "registered": c.boolean(0)?,
            "deposits_frozen": c.boolean(1)?,
            "releases_frozen": c.boolean(2)?,
            "decimals": c.u64(3)?,
            "release_delay_s": c.u64(4)?,
            "denoms": c.dec_array(5)?,
            "deposit_fees": c.dec_array(6)?,
            "withdraw_fees": c.dec_array(7)?,
            "accrued_fees": c.dec(8)?,
            "cap": { "window_s": cs.u64(0)?, "deposit_cap": cs.dec(1)?, "release_cap": cs.dec(2)?, "deposit_used": cs.dec(3)?, "release_used": cs.dec(4)? },
            "delay": { "delay_s": ds.u64(0)?, "changed_at": ds.u64(1)?, "steps": ds.u64(2)? },
            "cap_weight": weight,
            "relay_fee_menu": menus,
            "counters": counters,
        }));
    }
    Ok(json!({
        "vault": addr_hex(vault),
        "deposit_count": count,
        "deposit_root": hex0x(&Words(&g("depositRoot()")?).word(0)?),
        "exit_count": Words(&g("exitCount()")?).u64(0)?,
        "deposits_frozen": Words(&g("globalDepositsFrozen()")?).boolean(0)?,
        "releases_frozen": Words(&g("globalReleasesFrozen()")?).boolean(0)?,
        "reclaims_frozen": reclaims_frozen,
        "admin_delay_s": admin_delay_s,
        "global_cap": { "window_s": gc.u64(0)?, "deposit_cap": gc.dec(1)?, "release_cap": gc.dec(2)?, "deposit_used": gc.dec(3)?, "release_used": gc.dec(4)? },
        "min_release_delay_s": Words(&g("minReleaseDelay()")?).u64(0)?,
        "cfg_id": hex0x(&Words(&g("cfgId()")?).word(0)?),
        "admin": checksum_address(&Words(&g("admin()")?).address(0)?),
        "freezer": checksum_address(&Words(&g("freezer()")?).address(0)?),
        "fee_recipient": checksum_address(&Words(&g("feeRecipient()")?).address(0)?),
        "pending_admin": checksum_address(&Words(&g("pendingAdmin()")?).address(0)?),
        "update_image_id": hex0x(&update_image),
        "exits_possible": update_image != demo_update_image(),
        "tokens": out_tokens,
    }))
}

/// Call data for a deposit: `deposit(token, denomIndex, C)`, or `depositETH(denomIndex, C)` for ETH.
pub fn deposit_calldata(token: &[u8; 20], denom_index: u32, commitment: &[u8; 32]) -> Vec<u8> {
    if token == &[0u8; 20] {
        calldata("depositETH(uint32,bytes32)", &[word_u64(denom_index as u64), *commitment])
    } else {
        calldata("deposit(address,uint32,bytes32)", &[word_address(token), word_u64(denom_index as u64), *commitment])
    }
}

/// Call data for a deposit through the deposit desk (`vault/src/desk/DepositDesk.sol`, the bridge
/// fee): `depositWithFee(token, denomIndex, C, lezPublicKey)`, or `depositETHWithFee(denomIndex, C,
/// lezPublicKey)` for ETH. `lezPublicKey` is always zero, as the page sends it (a public claim's fee
/// is paid by the relay; the desk names no account).
pub fn desk_deposit_calldata(token: &[u8; 20], denom_index: u32, commitment: &[u8; 32]) -> Vec<u8> {
    if token == &[0u8; 20] {
        calldata("depositETHWithFee(uint32,bytes32,bytes32)", &[word_u64(denom_index as u64), *commitment, [0; 32]])
    } else {
        calldata("depositWithFee(address,uint32,bytes32,bytes32)", &[word_address(token), word_u64(denom_index as u64), *commitment, [0; 32]])
    }
}

/// `quote(token, denomIndex)` on the desk: answers `(denom, vaultFee, bridgeFee, total)`.
pub fn desk_quote_calldata(token: &[u8; 20], denom_index: u32) -> Vec<u8> {
    calldata("quote(address,uint32)", &[word_address(token), word_u64(denom_index as u64)])
}

/// `approve(vault, amount)` on an ERC-20.
pub fn approve_calldata(vault: &[u8; 20], amount: u128) -> Vec<u8> {
    let mut w = [0u8; 32];
    w[16..].copy_from_slice(&amount.to_be_bytes());
    calldata("approve(address,uint256)", &[word_address(vault), w])
}

// ── RelayFeeMenuSet event history (RFP-022 Reliability 5) ───────────────

/// One `RelayFeeMenuSet(address indexed token, uint256[][] menus)` log from the vault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayFeeMenuEvent {
    pub token: [u8; 20],
    pub menus: Vec<Vec<u128>>,
    pub block: u64,
    pub log_index: u64,
    pub tx: String,
}

/// One distinct fee value seen in `RelayFeeMenuSet` history for a `(token, denom_index)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoricalMenuFee {
    pub fee: u128,
    /// When every `RelayFeeMenuSet` event that listed `fee` for this `(token, denom_index)` placed
    /// it at the same 0-based menu position `pos`, this is `Some(pos)`; when it appeared at more
    /// than one position across events, this is `None`.
    pub unique_position: Option<usize>,
}

/// Aggregated `RelayFeeMenuSet` log history for one token, built from chronologically sorted events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenMenuHistory {
    /// The `menus` payload of the latest chronological `RelayFeeMenuSet` event for this token.
    pub latest_menus: Vec<Vec<u128>>,
    /// Per denomination index, every distinct fee value seen across all events for this token,
    /// ordered from newest event to oldest event (preserving menu order within each event).
    pub by_denom_newest: Vec<Vec<HistoricalMenuFee>>,
}

impl TokenMenuHistory {
    /// Returns `Some(unique_position)` if `fee` appeared in any event for `denom_index`, or `None`
    /// if `fee` never appeared for `denom_index`.
    pub fn unique_position_for(&self, denom_index: usize, fee: u128) -> Option<Option<usize>> {
        self.by_denom_newest
            .get(denom_index)?
            .iter()
            .find(|e| e.fee == fee)
            .map(|e| e.unique_position)
    }

    /// Whether any event listed a non-zero fee for `denom_index`.
    pub fn has_any_fee(&self, denom_index: usize) -> bool {
        self.by_denom_newest
            .get(denom_index)
            .is_some_and(|fs| fs.iter().any(|e| e.fee != 0))
    }
}

/// Aggregates decoded `RelayFeeMenuSet` events by token after sorting chronologically by
/// `(block, log_index)`.
pub fn build_relay_fee_menu_history(
    mut events: Vec<RelayFeeMenuEvent>,
) -> std::collections::HashMap<[u8; 20], TokenMenuHistory> {
    events.sort_by_key(|ev| (ev.block, ev.log_index));
    let mut grouped: std::collections::HashMap<[u8; 20], Vec<RelayFeeMenuEvent>> =
        std::collections::HashMap::new();
    for ev in events {
        grouped.entry(ev.token).or_default().push(ev);
    }
    let mut out = std::collections::HashMap::with_capacity(grouped.len());
    for (token, token_events) in grouped {
        let latest_menus = token_events
            .last()
            .map(|ev| ev.menus.clone())
            .unwrap_or_default();
        let max_denoms = token_events.iter().map(|ev| ev.menus.len()).max().unwrap_or(0);
        let mut by_denom_newest = Vec::with_capacity(max_denoms);
        for denom_index in 0..max_denoms {
            let mut pos_by_fee: std::collections::HashMap<u128, Option<usize>> =
                std::collections::HashMap::new();
            for ev in &token_events {
                if let Some(menu) = ev.menus.get(denom_index) {
                    for (pos, &fee) in menu.iter().enumerate() {
                        pos_by_fee
                            .entry(fee)
                            .and_modify(|existing| {
                                if *existing != Some(pos) {
                                    *existing = None;
                                }
                            })
                            .or_insert(Some(pos));
                    }
                }
            }
            let mut seen = std::collections::HashSet::new();
            let mut newest = Vec::new();
            for ev in token_events.iter().rev() {
                if let Some(menu) = ev.menus.get(denom_index) {
                    for &fee in menu {
                        if seen.insert(fee) {
                            newest.push(HistoricalMenuFee {
                                fee,
                                unique_position: pos_by_fee.get(&fee).copied().flatten(),
                            });
                        }
                    }
                }
            }
            by_denom_newest.push(newest);
        }
        out.insert(token, TokenMenuHistory { latest_menus, by_denom_newest });
    }
    out
}

/// Topic0 of `event RelayFeeMenuSet(address indexed token, uint256[][] menus)`.
pub fn relay_fee_menu_set_topic() -> [u8; 32] {
    keccak(b"RelayFeeMenuSet(address,uint256[][])")
}

/// Decodes the ABI encoding of a single dynamic `uint256[][]` parameter (the data payload of
/// `RelayFeeMenuSet(address indexed token, uint256[][] menus)`).
///
/// Word 0 is the byte offset of the outer array (`0x20`); at that offset sits the outer length `n`,
/// followed by `n` byte offsets counted from the first of those offset words; at each offset sits
/// the inner length `m` followed by `m` `uint256` words. Any truncated, misaligned, overflowing,
/// or out-of-bounds offset/length is refused as an error (never silently skipped).
pub fn decode_relay_fee_menus(data: &[u8]) -> Result<Vec<Vec<u128>>, String> {
    const MAX_DIM: usize = 1024;
    /// Maximum relay-fee choices per denomination allowed by `BridgeVaultLib.validateRelayFeeMenu`.
    const MAX_RELAY_FEES: usize = 4;
    const MAX_TOTAL_VALUES: usize = 4096;

    if data.len() < 64 || data.len() % 32 != 0 {
        return Err("RelayFeeMenuSet data is truncated or misaligned".to_owned());
    }

    let word_at = |pos: usize| -> Result<[u8; 32], String> {
        let end = pos
            .checked_add(32)
            .ok_or_else(|| "RelayFeeMenuSet offset overflow".to_owned())?;
        let slice = data
            .get(pos..end)
            .ok_or_else(|| "RelayFeeMenuSet data runs past its end".to_owned())?;
        Ok(slice.try_into().unwrap())
    };
    let usize_at = |pos: usize| -> Result<usize, String> {
        let w = word_at(pos)?;
        if w[..24].iter().any(|&b| b != 0) {
            return Err("RelayFeeMenuSet offset or length overflows u64".to_owned());
        }
        let v = u64::from_be_bytes(w[24..].try_into().unwrap());
        usize::try_from(v).map_err(|_| "RelayFeeMenuSet offset or length overflows usize".to_owned())
    };
    let u128_at = |pos: usize| -> Result<u128, String> {
        let w = word_at(pos)?;
        if w[..16].iter().any(|&b| b != 0) {
            return Err("RelayFeeMenuSet fee value exceeds u128".to_owned());
        }
        Ok(u128::from_be_bytes(w[16..].try_into().unwrap()))
    };

    let outer_off = usize_at(0)?;
    if outer_off < 32 || outer_off % 32 != 0 {
        return Err("RelayFeeMenuSet outer offset is misaligned".to_owned());
    }
    let n = usize_at(outer_off)?;
    if n > MAX_DIM {
        return Err("RelayFeeMenuSet outer array is too long".to_owned());
    }
    let elems_base = outer_off
        .checked_add(32)
        .ok_or_else(|| "RelayFeeMenuSet outer offset overflow".to_owned())?;
    let offsets_bytes = n
        .checked_mul(32)
        .ok_or_else(|| "RelayFeeMenuSet outer length overflow".to_owned())?;
    let offsets_end = elems_base
        .checked_add(offsets_bytes)
        .ok_or_else(|| "RelayFeeMenuSet outer length overflow".to_owned())?;
    if offsets_end > data.len() {
        return Err("RelayFeeMenuSet outer length runs past data end".to_owned());
    }

    let mut out = Vec::with_capacity(n);
    let mut total_values = 0usize;
    for i in 0..n {
        let inner_rel_off = usize_at(elems_base + i * 32)?;
        if inner_rel_off % 32 != 0 || inner_rel_off < offsets_bytes {
            return Err("RelayFeeMenuSet inner offset is misaligned or overlaps offset table".to_owned());
        }
        let inner_abs = elems_base
            .checked_add(inner_rel_off)
            .ok_or_else(|| "RelayFeeMenuSet inner offset overflow".to_owned())?;
        let m = usize_at(inner_abs)?;
        if m > MAX_RELAY_FEES {
            return Err("RelayFeeMenuSet inner menu has more than 4 fee choices".to_owned());
        }
        total_values = total_values.saturating_add(m);
        if total_values > MAX_TOTAL_VALUES {
            return Err("RelayFeeMenuSet has too many fee entries".to_owned());
        }
        let vals_start = inner_abs
            .checked_add(32)
            .ok_or_else(|| "RelayFeeMenuSet inner offset overflow".to_owned())?;
        let vals_bytes = m
            .checked_mul(32)
            .ok_or_else(|| "RelayFeeMenuSet inner length overflow".to_owned())?;
        let vals_end = vals_start
            .checked_add(vals_bytes)
            .ok_or_else(|| "RelayFeeMenuSet inner length overflow".to_owned())?;
        if vals_end > data.len() {
            return Err("RelayFeeMenuSet inner length runs past data end".to_owned());
        }
        let mut inner = Vec::with_capacity(m);
        for j in 0..m {
            let v = u128_at(vals_start + j * 32)?;
            if v == 0 {
                return Err("RelayFeeMenuSet menu contains fee 0".to_owned());
            }
            if inner.contains(&v) {
                return Err("RelayFeeMenuSet menu lists a fee value more than once".to_owned());
            }
            inner.push(v);
        }
        out.push(inner);
    }
    Ok(out)
}

/// Parses one JSON-RPC log entry for `RelayFeeMenuSet(address indexed token, uint256[][] menus)`.
pub fn parse_relay_fee_menu_log(log: &Value) -> Result<RelayFeeMenuEvent, String> {
    let topics = log["topics"]
        .as_array()
        .ok_or_else(|| "a RelayFeeMenuSet log without topics".to_owned())?;
    let t0 = topics
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| "a RelayFeeMenuSet log without topic0".to_owned())?;
    if crate::util::hex32(t0)? != relay_fee_menu_set_topic() {
        return Err("log topic0 is not RelayFeeMenuSet".to_owned());
    }
    let token_word = crate::util::hex32(
        topics
            .get(1)
            .and_then(Value::as_str)
            .ok_or_else(|| "a RelayFeeMenuSet log without its token topic".to_owned())?,
    )?;
    if token_word[..12].iter().any(|&b| b != 0) {
        return Err("a RelayFeeMenuSet log has a malformed token address topic".to_owned());
    }
    let data_hex = log["data"]
        .as_str()
        .ok_or_else(|| "a RelayFeeMenuSet log without data".to_owned())?;
    let data = crate::util::hex_bytes(data_hex)?;
    let menus = decode_relay_fee_menus(&data)?;
    let block = crate::eth::quantity(&log["blockNumber"])
        .ok_or_else(|| "a RelayFeeMenuSet log without a block number".to_owned())?;
    let log_index = crate::eth::quantity(&log["logIndex"]).unwrap_or(0);
    let tx = log["transactionHash"].as_str().unwrap_or_default().to_owned();
    Ok(RelayFeeMenuEvent {
        token: token_word[12..].try_into().unwrap(),
        menus,
        block,
        log_index,
        tx,
    })
}

// ── L1SigGate (committee-route bridge, RFP-022 v8) ──────────────────────

/// A vault's `L1SigGate` (identified from the chain by answering `CONTEST_WINDOW()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitteeGate {
    pub address: [u8; 20],
    pub contest_window_s: u64,
}

/// The 14-word static tuple returned by `L1SigGate.pending()`.
/// `accepted_at == 0` means no update is pending; otherwise it covers LEZ blocks up to `block_id`
/// and can be finalized at `accepted_at + contest_window_s`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingUpdate {
    pub journal_digest: [u8; 32],
    pub prev_state: [u8; 32],
    pub new_state: [u8; 32],
    pub anchor_msg_id: [u8; 32],
    pub block_hash: [u8; 32],
    pub epoch: u64,
    pub block_id: u64,
    pub accepted_at: u64,
    pub signers: u64,
    pub run_hash: [u8; 32],
    pub committee: [u8; 32],
    pub start_parent: [u8; 32],
    pub new_era: [u8; 32],
    pub era_change: bool,
}

/// The 4-word static tuple returned by `L1SigGate.dispute()`. `at == 0` means no dispute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateDispute {
    pub at: u64,
    pub block_id: u64,
    pub pending_hash: [u8; 32],
    pub kind: String,
}

/// Current state of an `L1SigGate` read from Ethereum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitteeGateState {
    pub gate: CommitteeGate,
    pub checkpoint_tip_id: u64,
    pub halted: bool,
    pub usable: bool,
    /// Its committee can't sign any more; `None`: the gate didn't say.
    pub dead: Option<bool>,
    pub pending: PendingUpdate,
    pub dispute: GateDispute,
}

/// Format a contest window in hours when it is whole hours (e.g. `86400 -> "24 h"`, `3600 -> "1 h"`),
/// falling back to `util::duration_text` for sub-hour or non-integer durations.
pub fn hours_text(secs: u64) -> String {
    if secs >= 3600 && secs % 3600 == 0 {
        format!("{} h", secs / 3600)
    } else {
        crate::util::duration_text(secs)
    }
}

/// Whether `needle` appears in `haystack` as a standalone alphanumeric token (so HTTP status
/// codes like `429` or `502` match, but hex revert selectors like `0x82b42900` do not).
fn contains_token(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return false;
    }
    let mut i = 0;
    while i + nb.len() <= hb.len() {
        if &hb[i..i + nb.len()] == nb {
            let before_ok = i == 0 || !hb[i - 1].is_ascii_alphanumeric();
            let after_ok = i + nb.len() == hb.len() || !hb[i + nb.len()].is_ascii_alphanumeric();
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Whether an `eth_call` error looks like a transient RPC/network problem (so a negative gate
/// probe must not be cached) rather than a contract revert or empty return.
pub fn is_transient_rpc_error(err: &str) -> bool {
    let s = err.to_ascii_lowercase();
    let phrase_match = [
        "did not answer in time",
        "timed out",
        "timeout",
        "could not reach",
        "connection",
        "dns",
        "rate limit",
        "rate-limit",
        "too many",
        "is busy",
        "status code 5",
        "http 5",
        "not wired in this build",
        "isn't json",
        "unexpected non-json",
        "unexpected reply",
        "non-hex",
        "short abi answer",
        "the logos ethereum module failed on",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
        "internal server error",
        "missing trie node",
        "pruned",
    ]
    .iter()
    .any(|k| s.contains(k));
    phrase_match || ["429", "500", "502", "503", "504", "530"].iter().any(|code| contains_token(&s, code))
}

/// Probes a known verifier/gate address for `CONTEST_WINDOW() -> uint64`.
/// Returns `Ok(Some(CommitteeGate))` if it answers with a uint64, `Ok(None)` if the contract does
/// not implement `CONTEST_WINDOW()` (e.g. v4/v5 `UpdateGate` returning empty `0x` or reverting),
/// or `Err` on a transient RPC failure or truncated/garbage ABI answer (so it is never cached as None).
pub fn probe_committee_gate_at(eth: &dyn EthSource, gate: &[u8; 20]) -> Result<Option<CommitteeGate>, String> {
    if *gate == [0; 20] {
        return Ok(None);
    }
    match eth.call(gate, &calldata("CONTEST_WINDOW()", &[])) {
        Ok(raw) if raw.is_empty() => Ok(None),
        Ok(raw) => match Words(&raw).u64(0) {
            Ok(window_s) => Ok(Some(CommitteeGate { address: *gate, contest_window_s: window_s })),
            Err(e) => Err(e),
        },
        Err(e) if is_transient_rpc_error(&e) || crate::eth::is_eth_module_setup_error(&e) => Err(e),
        Err(_) => Ok(None),
    }
}

/// Tells an `L1SigGate` deployment apart from the chain: reads `vault.verifier()`, then checks
/// whether that gate answers `CONTEST_WINDOW() -> uint64`.
pub fn probe_committee_gate(eth: &dyn EthSource, vault: &[u8; 20]) -> Result<Option<CommitteeGate>, String> {
    let verifier_raw = eth.call(vault, &calldata("verifier()", &[]))?;
    let verifier = Words(&verifier_raw).address(0)?;
    probe_committee_gate_at(eth, &verifier)
}

/// Decodes `L1SigGate.pending()` (one static 14-word tuple).
pub fn decode_pending(raw: &[u8]) -> Result<PendingUpdate, String> {
    let w = Words(raw);
    Ok(PendingUpdate {
        journal_digest: w.word(0)?,
        prev_state: w.word(1)?,
        new_state: w.word(2)?,
        anchor_msg_id: w.word(3)?,
        block_hash: w.word(4)?,
        epoch: w.u64(5)?,
        block_id: w.u64(6)?,
        accepted_at: w.u64(7)?,
        signers: w.u64(8)?,
        run_hash: w.word(9)?,
        committee: w.word(10)?,
        start_parent: w.word(11)?,
        new_era: w.word(12)?,
        era_change: w.boolean(13)?,
    })
}

/// Decodes `L1SigGate.dispute()` (one static 4-word tuple).
pub fn decode_dispute(raw: &[u8]) -> Result<GateDispute, String> {
    let w = Words(raw);
    Ok(GateDispute {
        at: w.u64(0)?,
        block_id: w.u64(1)?,
        pending_hash: w.word(2)?,
        kind: w.dec(3)?,
    })
}

/// Reads the dynamic views of an `L1SigGate` in one batched `eth_call` request:
/// `checkpointTipId()`, `halted()`, `usable()`, `pending()`, `dispute()`.
pub fn read_committee_gate_state(eth: &dyn EthSource, gate: &CommitteeGate) -> Result<CommitteeGateState, String> {
    let sigs = ["checkpointTipId()", "halted()", "usable()", "pending()", "dispute()", "dead()"];
    let data: Vec<Vec<u8>> = sigs.iter().map(|s| calldata(s, &[])).collect();
    let answers = eth.calls(&gate.address, &data)?;
    let get = |idx: usize| -> Result<&[u8], String> {
        answers
            .get(idx)
            .ok_or_else(|| format!("missing answer for {}", sigs[idx]))?
            .as_deref()
            .map_err(|e| format!("the gate's {}: {e}", sigs[idx]))
    };
    let checkpoint_tip_id = Words(get(0)?).u64(0)?;
    let halted = Words(get(1)?).boolean(0)?;
    let usable = Words(get(2)?).boolean(0)?;
    let pending = decode_pending(get(3)?)?;
    let dispute = decode_dispute(get(4)?)?;
    let dead = get(5).and_then(|a| Words(a).boolean(0)).ok();
    Ok(CommitteeGateState { gate: gate.clone(), checkpoint_tip_id, halted, usable, dead, pending, dispute })
}

impl CommitteeGateState {
    /// Plain, non-error notice when updates are paused for a dispute or have stopped.
    pub fn notice(&self) -> Option<&'static str> {
        if self.halted {
            Some("Bridge updates have stopped on Ethereum.")
        } else if self.dispute.at != 0 {
            Some("Bridge updates are paused while a dispute is checked.")
        } else {
            None
        }
    }

    pub fn to_json(&self, now_s: u64) -> Value {
        let pending = if self.pending.accepted_at != 0 {
            let finalize_at = self.pending.accepted_at.saturating_add(self.gate.contest_window_s);
            let remaining_s = finalize_at.saturating_sub(now_s);
            json!({
                "block_id": self.pending.block_id,
                "accepted_at": self.pending.accepted_at,
                "finalize_at": finalize_at,
                "remaining_s": remaining_s,
                "can_finalize": now_s >= finalize_at,
                "epoch": self.pending.epoch,
                "signers": self.pending.signers,
                "era_change": self.pending.era_change,
            })
        } else {
            Value::Null
        };
        let dispute = if self.dispute.at != 0 {
            json!({
                "at": self.dispute.at,
                "block_id": self.dispute.block_id,
                "pending_hash": hex0x(&self.dispute.pending_hash),
                "kind": self.dispute.kind,
            })
        } else {
            Value::Null
        };
        json!({
            "committee": true,
            "address": checksum_address(&self.gate.address),
            "contest_window_s": self.gate.contest_window_s,
            "contest_window_text": hours_text(self.gate.contest_window_s),
            "checkpoint_tip_id": self.checkpoint_tip_id,
            "halted": self.halted,
            "usable": self.usable,
            "dead": self.dead,
            "pending": pending,
            "dispute": dispute,
            "notice": self.notice(),
        })
    }
}

/// Withdrawal stage on a committee-route (`L1SigGate`) bridge for an exit burned in LEZ block `b`.
/// - `checkpointTipId() >= b`: `"recorded"` (the vault has it; keep existing ready-to-release logic)
/// - else `pending().acceptedAt != 0 && pending().blockId >= b`:
///   - before `acceptedAt + CONTEST_WINDOW`: `"pending"` with countdown
///   - at/after `acceptedAt + CONTEST_WINDOW`: `"finalizable"` ("its wait is over")
/// - else: `"waiting"` ("Waiting for the next bridge update. Updates have no fixed times yet. ...")
/// Always carries `gate_notice` (and `dispute` / `halted` flags) when a dispute or halt is active.
pub fn committee_exit_status(state: &CommitteeGateState, burn_block: Option<u64>, now_s: u64) -> Value {
    let notice = state.notice();
    let window_text = hours_text(state.gate.contest_window_s);
    if let Some(b) = burn_block {
        if state.checkpoint_tip_id >= b {
            return json!({
                "stage": "recorded",
                "text": Value::Null,
                "checkpoint_tip_id": state.checkpoint_tip_id,
                "contest_window_s": state.gate.contest_window_s,
                "contest_window_text": window_text,
                "halted": state.halted,
                "dispute": state.dispute.at != 0,
                "gate_notice": notice,
            });
        }
        if state.pending.accepted_at != 0 && state.pending.block_id >= b {
            let finalize_at = state.pending.accepted_at.saturating_add(state.gate.contest_window_s);
            let can_finalize = now_s >= finalize_at;
            let remaining_s = finalize_at.saturating_sub(now_s);
            let text = if can_finalize {
                "In a bridge update; its wait is over, and it applies when the bridge operator finalizes it on Ethereum.".to_owned()
            } else {
                format!("In a bridge update; final on Ethereum in {}.", crate::util::duration_text(remaining_s))
            };
            return json!({
                "stage": if can_finalize { "finalizable" } else { "pending" },
                "text": text,
                "pending_block_id": state.pending.block_id,
                "accepted_at": state.pending.accepted_at,
                "finalize_at": finalize_at,
                "remaining_s": remaining_s,
                "can_finalize": can_finalize,
                "checkpoint_tip_id": state.checkpoint_tip_id,
                "contest_window_s": state.gate.contest_window_s,
                "contest_window_text": window_text,
                "halted": state.halted,
                "dispute": state.dispute.at != 0,
                "gate_notice": notice,
            });
        }
    }
    let text = format!("Waiting for the next bridge update. Updates have no fixed times yet. After it comes a planned {window_text} check.");
    json!({
        "stage": "waiting",
        "text": text,
        "checkpoint_tip_id": state.checkpoint_tip_id,
        "contest_window_s": state.gate.contest_window_s,
        "contest_window_text": window_text,
        "halted": state.halted,
        "dispute": state.dispute.at != 0,
        "gate_notice": notice,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::to_hex;

    #[test]
    fn deposit_calldata_has_the_vaults_selectors() {
        let c = [7u8; 32];
        let eth = deposit_calldata(&[0; 20], 2, &c);
        assert_eq!(to_hex(&eth[..4]), to_hex(&crate::util::selector("depositETH(uint32,bytes32)")));
        assert_eq!(eth.len(), 4 + 64);
        let usdc = crate::util::eth_address("0xAc207b9Bfebf3eF7C26297eA6AbaDeEcCC4Aa71e").unwrap();
        let erc = deposit_calldata(&usdc, 0, &c);
        assert_eq!(erc.len(), 4 + 96);
        assert_eq!(&erc[4 + 12..4 + 32], &usdc);
    }

    /// The desk's selectors, as vault/test/DepositDesk.t.sol pins them.
    #[test]
    fn desk_calldata_has_the_desks_selectors() {
        let c = [7u8; 32];
        let usdc = crate::util::eth_address("0xAc207b9Bfebf3eF7C26297eA6AbaDeEcCC4Aa71e").unwrap();
        let eth = desk_deposit_calldata(&[0; 20], 2, &c);
        assert_eq!(to_hex(&eth[..4]), "03321b04");
        assert_eq!(eth.len(), 4 + 96);
        assert_eq!(&eth[4 + 64..], &[0u8; 32], "no LEZ key: always zero");
        let erc = desk_deposit_calldata(&usdc, 0, &c);
        assert_eq!(to_hex(&erc[..4]), "a93bf283");
        assert_eq!(erc.len(), 4 + 128);
        assert_eq!(to_hex(&desk_quote_calldata(&usdc, 1)[..4]), "ea48dc6c");
    }

    #[test]
    fn committee_gate_pending_and_dispute_tuples_decode_all_words() {
        let mut p = Vec::new();
        p.extend([0x01u8; 32]); // 0 journalDigest
        p.extend([0x02u8; 32]); // 1 prevState
        p.extend([0x03u8; 32]); // 2 newState
        p.extend([0x04u8; 32]); // 3 anchorMsgId
        p.extend([0x05u8; 32]); // 4 blockHash
        p.extend(word_u64(7)); // 5 epoch
        p.extend(word_u64(25_100)); // 6 blockId
        p.extend(word_u64(1_800_000_000)); // 7 acceptedAt
        p.extend(word_u64(0b11101)); // 8 signers
        p.extend([0x09u8; 32]); // 9 runHash
        p.extend([0x0au8; 32]); // 10 committee
        p.extend([0x0bu8; 32]); // 11 startParent
        p.extend([0x0cu8; 32]); // 12 newEra
        p.extend(word_u64(1)); // 13 eraChange
        assert_eq!(p.len(), 14 * 32);
        let decoded = decode_pending(&p).unwrap();
        assert_eq!(decoded.journal_digest, [0x01; 32]);
        assert_eq!(decoded.epoch, 7);
        assert_eq!(decoded.block_id, 25_100);
        assert_eq!(decoded.accepted_at, 1_800_000_000);
        assert_eq!(decoded.signers, 0b11101);
        assert_eq!(decoded.new_era, [0x0c; 32]);
        assert!(decoded.era_change);

        let mut d = Vec::new();
        d.extend(word_u64(1_800_010_000)); // 0 at
        d.extend(word_u64(25_100)); // 1 blockId
        d.extend([0xdeu8; 32]); // 2 pendingHash
        d.extend(word_u64(4)); // 3 kind
        assert_eq!(d.len(), 4 * 32);
        let disp = decode_dispute(&d).unwrap();
        assert_eq!(disp.at, 1_800_010_000);
        assert_eq!(disp.block_id, 25_100);
        assert_eq!(disp.pending_hash, [0xde; 32]);
        assert_eq!(disp.kind, "4");

        assert_eq!(hours_text(86_400), "24 h");
        assert_eq!(hours_text(3_600), "1 h");
        assert_eq!(hours_text(43_200), "12 h");
        assert_eq!(hours_text(600), "10 min");
    }

    #[test]
    fn relay_fee_menu_set_topic_pinned_to_keccak_literal() {
        assert_eq!(
            hex0x(&relay_fee_menu_set_topic()),
            "0xa2ddd0ed6114dd390b140e3c3c23a7395068ba87a1642603afa839ca8102926f"
        );
    }

    #[test]
    fn relay_fee_menu_decoder_reads_hand_built_nested_arrays() {
        // Hand-built ABI encoding of uint256[][] `[[5, 10], [50, 100, 7]]`:
        // word 0: 0x20 (outer array offset)
        // word 1: 2    (outer length n)
        // word 2: 0x40 (offset of menus[0] from word 2 = 2 words = 64 bytes -> word 4)
        // word 3: 0xa0 (offset of menus[1] from word 2 = 5 words = 160 bytes -> word 7)
        // word 4: 2    (inner length m_0)
        // word 5: 5
        // word 6: 10
        // word 7: 3    (inner length m_1)
        // word 8: 50
        // word 9: 100
        // word 10: 7
        let words: &[u64] = &[0x20, 2, 0x40, 0xa0, 2, 5, 10, 3, 50, 100, 7];
        let mut data = Vec::with_capacity(words.len() * 32);
        for &w in words {
            data.extend_from_slice(&word_u64(w));
        }
        assert_eq!(
            decode_relay_fee_menus(&data).unwrap(),
            vec![vec![5u128, 10], vec![50, 100, 7]]
        );

        // Parse as a full RelayFeeMenuSet log for ETH (address(0)).
        let log = json!({
            "topics": [
                hex0x(&relay_fee_menu_set_topic()),
                hex0x(&word_address(&[0u8; 20])),
            ],
            "data": hex0x(&data),
            "blockNumber": "0x2a",
            "logIndex": "0x3",
            "transactionHash": format!("0x{}", "ab".repeat(32)),
        });
        let ev = parse_relay_fee_menu_log(&log).unwrap();
        assert_eq!(ev.token, [0u8; 20]);
        assert_eq!(ev.menus, vec![vec![5u128, 10], vec![50, 100, 7]]);
        assert_eq!(ev.block, 42);
        assert_eq!(ev.log_index, 3);

        // Empty outer array `[]` and mixed empty inner array `[[], [7]]`.
        let empty: Vec<u8> = [word_u64(0x20), word_u64(0)].concat();
        assert_eq!(decode_relay_fee_menus(&empty).unwrap(), Vec::<Vec<u128>>::new());
        let mixed: Vec<u8> = [0x20u64, 2, 0x40, 0x60, 0, 1, 7]
            .into_iter()
            .flat_map(word_u64)
            .collect();
        assert_eq!(decode_relay_fee_menus(&mixed).unwrap(), vec![vec![], vec![7u128]]);
    }

    #[test]
    fn relay_fee_menu_decoder_refuses_malformed_offsets_and_lengths() {
        let pack = |ws: &[u64]| -> Vec<u8> { ws.iter().copied().flat_map(word_u64).collect() };

        // Truncated or misaligned payload.
        assert!(decode_relay_fee_menus(&[]).is_err());
        assert!(decode_relay_fee_menus(&word_u64(0x20)).is_err());
        let mut misaligned = pack(&[0x20, 0]);
        misaligned.push(0);
        assert!(decode_relay_fee_menus(&misaligned).is_err());

        // Outer offset bad (0, misaligned, past end).
        assert!(decode_relay_fee_menus(&pack(&[0, 0])).is_err());
        assert!(decode_relay_fee_menus(&pack(&[0x21, 0])).is_err());
        assert!(decode_relay_fee_menus(&pack(&[0x60, 0])).is_err());

        // Outer length runs past end.
        assert!(decode_relay_fee_menus(&pack(&[0x20, 5, 0xa0])).is_err());

        // Inner offset overlaps offset table, misaligned, or runs past end.
        assert!(decode_relay_fee_menus(&pack(&[0x20, 2, 0x20, 0x40, 0])).is_err());
        assert!(decode_relay_fee_menus(&pack(&[0x20, 1, 0x21, 0])).is_err());
        assert!(decode_relay_fee_menus(&pack(&[0x20, 1, 0x80, 0])).is_err());

        // Inner length runs past end.
        assert!(decode_relay_fee_menus(&pack(&[0x20, 1, 0x20, 3, 5, 10])).is_err());

        // Fee value > u128::MAX is refused.
        let mut huge = pack(&[0x20, 1, 0x20, 1]);
        let mut big = [0u8; 32];
        big[0] = 1;
        huge.extend_from_slice(&big);
        assert!(decode_relay_fee_menus(&huge).is_err());

        // Vault invariants: inner list longer than 4, fee 0 in a menu, and repeated values are refused.
        assert!(decode_relay_fee_menus(&pack(&[0x20, 1, 0x20, 5, 1, 2, 3, 4, 5])).is_err());
        assert!(decode_relay_fee_menus(&pack(&[0x20, 1, 0x20, 2, 0, 5])).is_err());
        assert!(decode_relay_fee_menus(&pack(&[0x20, 1, 0x20, 2, 5, 5])).is_err());
        // Exactly 4 distinct non-zero fees is valid.
        assert_eq!(
            decode_relay_fee_menus(&pack(&[0x20, 1, 0x20, 4, 1, 2, 3, 4])).unwrap(),
            vec![vec![1u128, 2, 3, 4]]
        );

        // Malformed log topics are refused.
        let valid_data = hex0x(&pack(&[0x20, 0]));
        assert!(parse_relay_fee_menu_log(&json!({
            "topics": [hex0x(&relay_fee_menu_set_topic())],
            "data": valid_data,
            "blockNumber": "0x1",
        }))
        .is_err());
        let mut bad_token_topic = [0u8; 32];
        bad_token_topic[0] = 1;
        assert!(parse_relay_fee_menu_log(&json!({
            "topics": [hex0x(&relay_fee_menu_set_topic()), hex0x(&bad_token_topic)],
            "data": valid_data,
            "blockNumber": "0x1",
        }))
        .is_err());
    }
}
