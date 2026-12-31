//! Ethereum vault admin planning (`admin_eth_plan`): builds transaction steps `{step, to, value,
//! data, text}` for the person to send from their own Ethereum wallet. This module never holds an
//! Ethereum key and never signs or sends a transaction.
//!
//! Instant vs. timelocked actions are decided against the vault itself via `eth_call` with
//! `from` set to the vault's role address; a `TimelockRequired()` revert automatically switches
//! to `schedule(uint8 action, bytes params)` and includes the action id, expected ETA, and the
//! later `execute(uint8 action, bytes params)` step.

use crate::config::Deployment;
use crate::eth::{self, calldata, word_address, word_u64, EthSource, Words};
use crate::util::{self, checksum_address, duration_text, hex0x, keccak, selector};
use crate::vault;
use serde_json::{json, Value};
use std::collections::HashMap;

/// Native ETH sentinel address on the v8 vault (`0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE`).
pub const ETH_SENTINEL: [u8; 20] = [0xee; 20];
/// Zero address.
pub const ZERO_ADDRESS: [u8; 20] = [0u8; 20];
/// Timelock grace period after `eta` (7 days).
pub const GRACE_PERIOD_S: u64 = 7 * 86_400;
/// Decimals used for USD global caps (`globalCapState()` / `setGlobalCaps`).
pub const GLOBAL_CAP_DECIMALS: u8 = 6;
/// Maximum allowed decimal places for token amounts (`10^36` comfortably fits in uint256).
const MAX_DECIMALS: u8 = 36;

/// Every supported Ethereum vault admin action id (canonical form, without the `eth_` prefix).
pub const ALL_OPS: &[&str] = &[
    "register_token",
    "deregister_token",
    "add_denomination",
    "set_fees",
    "set_relay_menu",
    "set_caps",
    "set_global_caps",
    "set_cap_weight",
    "set_release_delay",
    "freeze",
    "freeze_all",
    "freeze_reclaims",
    "unfreeze",
    "unfreeze_all",
    "unfreeze_reclaims",
    "set_freezer",
    "propose_admin",
    "accept_admin",
    "set_fee_recipient",
    "withdraw_fees",
    "cancel",
];

/// Plain user-facing title for an Ethereum vault admin action, matching the Admin screen's
/// `Option` titles (`modules/lez_bridge_ui/qml/logic.mjs` `ETH_ADMIN_GROUPS`).
/// Accepts canonical ids, `eth_`-prefixed ids, and the legacy `set_delay` alias.
pub fn action_title(op: &str) -> Option<&'static str> {
    let canonical = match op.strip_prefix("eth_").unwrap_or(op) {
        "set_delay" => "set_release_delay",
        other => other,
    };
    Some(match canonical {
        "register_token" => "Register token",
        "deregister_token" => "Delist token",
        "add_denomination" => "Add amount",
        "set_fees" => "Fees",
        "set_relay_menu" => "Relay menu",
        "set_caps" => "Token caps",
        "set_global_caps" => "Global caps",
        "set_cap_weight" => "Cap weight",
        "set_release_delay" => "Release delay",
        "freeze" => "Freeze token",
        "freeze_all" => "Freeze all",
        "freeze_reclaims" => "Freeze reclaims",
        "unfreeze" => "Unfreeze token",
        "unfreeze_all" => "Unfreeze all",
        "unfreeze_reclaims" => "Unfreeze reclaims",
        "set_freezer" => "Set freezer",
        "propose_admin" => "Propose admin",
        "accept_admin" => "Accept admin",
        "set_fee_recipient" => "Fee recipient",
        "withdraw_fees" => "Withdraw fees",
        "cancel" => "Cancel action",
        _ => return None,
    })
}

fn action_label(op: &str) -> &'static str {
    action_title(op).unwrap_or("this action")
}

fn quoted_action_label(op: &str) -> String {
    match action_title(op) {
        Some(title) => format!("\"{title}\""),
        None => "this action".to_owned(),
    }
}

/// Timelock `Action` enum order on the v8 vault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TimelockAction {
    Unfreeze = 0,
    UnfreezeAll = 1,
    SetFreezer = 2,
    ProposeAdmin = 3,
    SetFeeRecipient = 4,
    SetCaps = 5,
    SetGlobalCaps = 6,
    SetCapWeight = 7,
    SetReleaseDelay = 8,
    SetFees = 9,
    UnfreezeReclaims = 10,
}

impl TimelockAction {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Unfreeze),
            1 => Some(Self::UnfreezeAll),
            2 => Some(Self::SetFreezer),
            3 => Some(Self::ProposeAdmin),
            4 => Some(Self::SetFeeRecipient),
            5 => Some(Self::SetCaps),
            6 => Some(Self::SetGlobalCaps),
            7 => Some(Self::SetCapWeight),
            8 => Some(Self::SetReleaseDelay),
            9 => Some(Self::SetFees),
            10 => Some(Self::UnfreezeReclaims),
            _ => None,
        }
    }

    pub fn op(self) -> &'static str {
        match self {
            Self::Unfreeze => "unfreeze",
            Self::UnfreezeAll => "unfreeze_all",
            Self::SetFreezer => "set_freezer",
            Self::ProposeAdmin => "propose_admin",
            Self::SetFeeRecipient => "set_fee_recipient",
            Self::SetCaps => "set_caps",
            Self::SetGlobalCaps => "set_global_caps",
            Self::SetCapWeight => "set_cap_weight",
            Self::SetReleaseDelay => "set_release_delay",
            Self::SetFees => "set_fees",
            Self::UnfreezeReclaims => "unfreeze_reclaims",
        }
    }

    pub fn name(self) -> &'static str {
        action_title(self.op()).expect("every TimelockAction has a plain title")
    }
}

// ── 256-bit arithmetic & decimal amount parsing ─────────────────────────

pub fn u256_is_zero(w: &[u8; 32]) -> bool {
    w.iter().all(|&b| b == 0)
}

fn u256_mul_u32(w: &mut [u8; 32], factor: u32) -> bool {
    let mut carry = 0u64;
    for b in w.iter_mut().rev() {
        let cur = (*b as u64) * (factor as u64) + carry;
        *b = (cur & 0xff) as u8;
        carry = cur >> 8;
    }
    carry == 0
}

fn u256_add_u32(w: &mut [u8; 32], add: u32) -> bool {
    let mut carry = add as u64;
    for b in w.iter_mut().rev() {
        if carry == 0 {
            break;
        }
        let cur = (*b as u64) + carry;
        *b = (cur & 0xff) as u8;
        carry = cur >> 8;
    }
    carry == 0
}

fn u256_div_u32(w: &mut [u8; 32], divisor: u32) -> u32 {
    let mut rem = 0u64;
    let d = divisor as u64;
    for b in w.iter_mut() {
        let cur = (rem << 8) | (*b as u64);
        *b = (cur / d) as u8;
        rem = cur % d;
    }
    rem as u32
}

/// Validates decimal amount syntax before any RPC read (used when token decimals are read from chain).
pub fn check_decimal_syntax(text: &str, field: &str) -> Result<(), String> {
    let t: String = text.trim().chars().filter(|c| *c != ',' && *c != '_' && *c != ' ').collect();
    if t.is_empty() {
        return Err(format!("Enter a value for {field}."));
    }
    if t.starts_with('-') {
        return Err(format!("{field} cannot be negative."));
    }
    let parts: Vec<&str> = t.split('.').collect();
    if parts.len() > 2 {
        return Err(format!("Invalid decimal amount for {field}."));
    }
    let whole = parts[0];
    let frac = parts.get(1).copied().unwrap_or("");
    if (whole.is_empty() && frac.is_empty())
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!("Invalid decimal amount for {field}: use digits and at most one decimal point."));
    }
    Ok(())
}

/// Parses a non-negative whole decimal number into a 256-bit big-endian word.
pub fn parse_u256_int(text: &str, field: &str) -> Result<[u8; 32], String> {
    let t: String = text.trim().chars().filter(|c| *c != ',' && *c != '_' && *c != ' ').collect();
    if t.is_empty() {
        return Err(format!("Enter a whole number for {field}."));
    }
    if !t.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{field} must be a non-negative whole number."));
    }
    let mut acc = [0u8; 32];
    for b in t.bytes() {
        if !u256_mul_u32(&mut acc, 10) || !u256_add_u32(&mut acc, (b - b'0') as u32) {
            return Err(format!("{field} is too large to fit in uint256."));
        }
    }
    Ok(acc)
}

/// Parses a human decimal amount (e.g. `"1,250.5"`, `"0.01"`) scaled by `10^decimals` into a
/// 256-bit big-endian word.
pub fn parse_u256_amount(text: &str, decimals: u8, field: &str) -> Result<[u8; 32], String> {
    check_decimal_syntax(text, field)?;
    let t: String = text.trim().chars().filter(|c| *c != ',' && *c != '_' && *c != ' ').collect();
    let (whole, frac) = t.split_once('.').unwrap_or((&t, ""));
    if frac.len() > decimals as usize {
        return Err(format!("{field} has more than {decimals} decimal places."));
    }
    let mut acc = [0u8; 32];
    for b in whole.bytes().chain(frac.bytes()) {
        if !u256_mul_u32(&mut acc, 10) || !u256_add_u32(&mut acc, (b - b'0') as u32) {
            return Err(format!("{field} is too large to fit in uint256."));
        }
    }
    for _ in 0..(decimals as usize - frac.len()) {
        if !u256_mul_u32(&mut acc, 10) {
            return Err(format!("{field} is too large to fit in uint256."));
        }
    }
    Ok(acc)
}

/// Converts a USD-per-token decimal string (6 decimals) into the vault's `capWeight`
/// (`usd_6 * 1e18 / 10^token_decimals`).
pub fn usd_per_token_to_weight(usd_text: &str, token_decimals: u8) -> Result<[u8; 32], String> {
    let mut w = parse_u256_amount(usd_text, GLOBAL_CAP_DECIMALS, "usd_per_token")?;
    if token_decimals <= 18 {
        for _ in 0..(18 - token_decimals) {
            if !u256_mul_u32(&mut w, 10) {
                return Err("cap weight overflows uint256.".to_owned());
            }
        }
    } else {
        for _ in 0..(token_decimals - 18) {
            let rem = u256_div_u32(&mut w, 10);
            if rem != 0 {
                return Err("usd_per_token cannot be represented exactly as a cap weight for this token's decimals; pass weight directly.".to_owned());
            }
        }
    }
    Ok(w)
}

/// Formats a 256-bit base-unit value with `decimals` places and thousands separators.
pub fn format_u256_amount(word: &[u8; 32], decimals: u8) -> String {
    let dec = eth::u256_dec(word);
    let d = decimals as usize;
    if d == 0 {
        return group_digits(&dec);
    }
    let (whole, frac) = if dec.len() <= d {
        ("0".to_owned(), format!("{}{dec}", "0".repeat(d - dec.len())))
    } else {
        let split = dec.len() - d;
        (dec[..split].to_owned(), dec[split..].to_owned())
    };
    let frac_trimmed = frac.trim_end_matches('0');
    let w = group_digits(&whole);
    if frac_trimmed.is_empty() {
        w
    } else {
        format!("{w}.{frac_trimmed}")
    }
}

fn group_digits(digits: &str) -> String {
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

// ── ABI encoding helpers ────────────────────────────────────────────────

pub fn word_bool(b: bool) -> [u8; 32] {
    word_u64(u64::from(b))
}

pub fn word_u8(v: u8) -> [u8; 32] {
    word_u64(u64::from(v))
}

fn encode_u256_array(items: &[[u8; 32]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 * (1 + items.len()));
    out.extend_from_slice(&word_u64(items.len() as u64));
    for w in items {
        out.extend_from_slice(w);
    }
    out
}

fn encode_bytes(data: &[u8]) -> Vec<u8> {
    let padded = (data.len() + 31) / 32 * 32;
    let mut out = Vec::with_capacity(32 + padded);
    out.extend_from_slice(&word_u64(data.len() as u64));
    out.extend_from_slice(data);
    out.resize(32 + padded, 0);
    out
}

fn encode_u256_matrix(menus: &[Vec<[u8; 32]>]) -> Vec<u8> {
    let encoded_rows: Vec<Vec<u8>> = menus.iter().map(|r| encode_u256_array(r)).collect();
    let head_bytes = menus.len() * 32;
    let mut out = Vec::new();
    out.extend_from_slice(&word_u64(menus.len() as u64));
    let mut offset = head_bytes;
    for row in &encoded_rows {
        out.extend_from_slice(&word_u64(offset as u64));
        offset += row.len();
    }
    for row in encoded_rows {
        out.extend_from_slice(&row);
    }
    out
}

pub fn encode_register_token(
    token: &[u8; 20],
    decimals: u8,
    denoms: &[[u8; 32]],
    deposit_fees: &[[u8; 32]],
    withdraw_fees: &[[u8; 32]],
    release_delay: u64,
) -> Vec<u8> {
    let d_tail = encode_u256_array(denoms);
    let df_tail = encode_u256_array(deposit_fees);
    let wf_tail = encode_u256_array(withdraw_fees);
    let head_bytes = 6 * 32;
    let off_d = head_bytes;
    let off_df = off_d + d_tail.len();
    let off_wf = off_df + df_tail.len();
    let mut out = selector("registerToken(address,uint8,uint256[],uint256[],uint256[],uint64)").to_vec();
    out.extend_from_slice(&word_address(token));
    out.extend_from_slice(&word_u8(decimals));
    out.extend_from_slice(&word_u64(off_d as u64));
    out.extend_from_slice(&word_u64(off_df as u64));
    out.extend_from_slice(&word_u64(off_wf as u64));
    out.extend_from_slice(&word_u64(release_delay));
    out.extend_from_slice(&d_tail);
    out.extend_from_slice(&df_tail);
    out.extend_from_slice(&wf_tail);
    out
}

pub fn encode_deregister_token(token: &[u8; 20]) -> Vec<u8> {
    calldata("deregisterToken(address)", &[word_address(token)])
}

pub fn encode_add_denomination(token: &[u8; 20], denom: &[u8; 32], deposit_fee: &[u8; 32], withdraw_fee: &[u8; 32]) -> Vec<u8> {
    calldata("addDenomination(address,uint256,uint256,uint256)", &[word_address(token), *denom, *deposit_fee, *withdraw_fee])
}

pub fn encode_set_fees_params(token: &[u8; 20], deposit_fees: &[[u8; 32]], withdraw_fees: &[[u8; 32]]) -> Vec<u8> {
    let df_tail = encode_u256_array(deposit_fees);
    let wf_tail = encode_u256_array(withdraw_fees);
    let off_df = 3 * 32;
    let off_wf = off_df + df_tail.len();
    let mut out = Vec::with_capacity(off_wf + wf_tail.len());
    out.extend_from_slice(&word_address(token));
    out.extend_from_slice(&word_u64(off_df as u64));
    out.extend_from_slice(&word_u64(off_wf as u64));
    out.extend_from_slice(&df_tail);
    out.extend_from_slice(&wf_tail);
    out
}

pub fn encode_set_fees(token: &[u8; 20], deposit_fees: &[[u8; 32]], withdraw_fees: &[[u8; 32]]) -> Vec<u8> {
    let mut out = selector("setFees(address,uint256[],uint256[])").to_vec();
    out.extend_from_slice(&encode_set_fees_params(token, deposit_fees, withdraw_fees));
    out
}

pub fn encode_set_relay_menu(token: &[u8; 20], menus: &[Vec<[u8; 32]>]) -> Vec<u8> {
    let tail = encode_u256_matrix(menus);
    let mut out = selector("setRelayFeeMenu(address,uint256[][])").to_vec();
    out.extend_from_slice(&word_address(token));
    out.extend_from_slice(&word_u64(64));
    out.extend_from_slice(&tail);
    out
}

pub fn encode_set_caps_params(token: &[u8; 20], window: u64, deposit_cap: &[u8; 32], release_cap: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(&word_address(token));
    out.extend_from_slice(&word_u64(window));
    out.extend_from_slice(deposit_cap);
    out.extend_from_slice(release_cap);
    out
}

pub fn encode_set_caps(token: &[u8; 20], window: u64, deposit_cap: &[u8; 32], release_cap: &[u8; 32]) -> Vec<u8> {
    let mut out = selector("setCaps(address,uint64,uint256,uint256)").to_vec();
    out.extend_from_slice(&encode_set_caps_params(token, window, deposit_cap, release_cap));
    out
}

pub fn encode_set_global_caps_params(window: u64, deposit_cap: &[u8; 32], release_cap: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(&word_u64(window));
    out.extend_from_slice(deposit_cap);
    out.extend_from_slice(release_cap);
    out
}

pub fn encode_set_global_caps(window: u64, deposit_cap: &[u8; 32], release_cap: &[u8; 32]) -> Vec<u8> {
    let mut out = selector("setGlobalCaps(uint64,uint256,uint256)").to_vec();
    out.extend_from_slice(&encode_set_global_caps_params(window, deposit_cap, release_cap));
    out
}

pub fn encode_set_cap_weight_params(token: &[u8; 20], weight: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&word_address(token));
    out.extend_from_slice(weight);
    out
}

pub fn encode_set_cap_weight(token: &[u8; 20], weight: &[u8; 32]) -> Vec<u8> {
    let mut out = selector("setCapWeight(address,uint256)").to_vec();
    out.extend_from_slice(&encode_set_cap_weight_params(token, weight));
    out
}

pub fn encode_set_release_delay_params(token: &[u8; 20], delay: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&word_address(token));
    out.extend_from_slice(&word_u64(delay));
    out
}

pub fn encode_set_release_delay(token: &[u8; 20], delay: u64) -> Vec<u8> {
    let mut out = selector("setReleaseDelay(address,uint64)").to_vec();
    out.extend_from_slice(&encode_set_release_delay_params(token, delay));
    out
}

pub fn encode_freeze(token: &[u8; 20], deposits: bool, releases: bool) -> Vec<u8> {
    calldata("freeze(address,bool,bool)", &[word_address(token), word_bool(deposits), word_bool(releases)])
}

pub fn encode_unfreeze_params(token: &[u8; 20], deposits: bool, releases: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(&word_address(token));
    out.extend_from_slice(&word_bool(deposits));
    out.extend_from_slice(&word_bool(releases));
    out
}

pub fn encode_freeze_all(deposits: bool, releases: bool) -> Vec<u8> {
    calldata("freezeAll(bool,bool)", &[word_bool(deposits), word_bool(releases)])
}

pub fn encode_unfreeze_all_params(deposits: bool, releases: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&word_bool(deposits));
    out.extend_from_slice(&word_bool(releases));
    out
}

pub fn encode_freeze_reclaims() -> Vec<u8> {
    calldata("freezeReclaims()", &[])
}

pub fn encode_cancel(id: &[u8; 32]) -> Vec<u8> {
    calldata("cancel(bytes32)", &[*id])
}

pub fn encode_withdraw_fees(token: &[u8; 20]) -> Vec<u8> {
    calldata("withdrawFees(address)", &[word_address(token)])
}

pub fn encode_accept_admin() -> Vec<u8> {
    calldata("acceptAdmin()", &[])
}

pub fn encode_address_param(addr: &[u8; 20]) -> Vec<u8> {
    word_address(addr).to_vec()
}

/// `abi.encode(uint8 action, bytes params)` — used for `actionId`, `schedule`, and `execute`.
pub fn encode_action_args(action: u8, params: &[u8]) -> Vec<u8> {
    let tail = encode_bytes(params);
    let mut out = Vec::with_capacity(64 + tail.len());
    out.extend_from_slice(&word_u8(action));
    out.extend_from_slice(&word_u64(64));
    out.extend_from_slice(&tail);
    out
}

/// `actionId(uint8 action, bytes params) = keccak256(abi.encode(action, params))`.
pub fn action_id(action: u8, params: &[u8]) -> [u8; 32] {
    keccak(&encode_action_args(action, params))
}

pub fn encode_schedule(action: u8, params: &[u8]) -> Vec<u8> {
    let mut out = selector("schedule(uint8,bytes)").to_vec();
    out.extend_from_slice(&encode_action_args(action, params));
    out
}

pub fn encode_execute(action: u8, params: &[u8]) -> Vec<u8> {
    let mut out = selector("execute(uint8,bytes)").to_vec();
    out.extend_from_slice(&encode_action_args(action, params));
    out
}

// ── Revert decoding ─────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
pub enum RevertKind {
    TimelockRequired,
    Known { name: &'static str, detail: &'static str },
    ErrorString(String),
    Panic(u64),
    UnknownSelector(String),
    Rpc(String),
}

const KNOWN_ERRORS: &[(&str, &str, &str)] = &[
    ("TimelockRequired()", "TimelockRequired", "this change must go through the vault's timelock."),
    ("NotRegistered()", "NotRegistered", "this token is not registered in the vault. Register it first or choose a registered token."),
    ("NotRegistered(address)", "NotRegistered", "this token is not registered in the vault. Register it first or choose a registered token."),
    ("TokenNotRegistered()", "NotRegistered", "this token is not registered in the vault. Register it first or choose a registered token."),
    ("TokenNotRegistered(address)", "NotRegistered", "this token is not registered in the vault. Register it first or choose a registered token."),
    ("AlreadyRegistered()", "AlreadyRegistered", "this token is already registered in the vault. Use \"Add amount\", \"Fees\", or another setting instead."),
    ("AlreadyRegistered(address)", "AlreadyRegistered", "this token is already registered in the vault. Use \"Add amount\", \"Fees\", or another setting instead."),
    ("TokenAlreadyRegistered()", "AlreadyRegistered", "this token is already registered in the vault. Use \"Add amount\", \"Fees\", or another setting instead."),
    ("TokenAlreadyRegistered(address)", "AlreadyRegistered", "this token is already registered in the vault. Use \"Add amount\", \"Fees\", or another setting instead."),
    ("BadDecimals()", "BadDecimals", "the decimals value is not valid for this token. Check the token's ERC-20 decimals (18 for ETH) and try again."),
    ("BadDecimals(uint8)", "BadDecimals", "the decimals value is not valid for this token. Check the token's ERC-20 decimals (18 for ETH) and try again."),
    ("InvalidDecimals()", "BadDecimals", "the decimals value is not valid for this token. Check the token's ERC-20 decimals (18 for ETH) and try again."),
    ("DelayTooShort()", "DelayTooShort", "the release delay is shorter than the vault's minimum release delay. Choose a longer delay and try again."),
    ("DelayTooShort(uint64,uint64)", "DelayTooShort", "the release delay is shorter than the vault's minimum release delay. Choose a longer delay and try again."),
    ("ReleaseDelayTooShort()", "DelayTooShort", "the release delay is shorter than the vault's minimum release delay. Choose a longer delay and try again."),
    ("ZeroAddress()", "ZeroAddress", "the zero address is not allowed here. Enter a valid non-zero Ethereum address."),
    ("NotAdmin()", "NotAdmin", "only the vault's admin can make this change."),
    ("OnlyAdmin()", "OnlyAdmin", "only the vault's admin can make this change."),
    ("Unauthorized()", "Unauthorized", "that role is not allowed to run this vault action."),
    ("NotFreezer()", "NotFreezer", "only the vault's freezer or admin can run this action."),
    ("OnlyFreezer()", "OnlyFreezer", "only the vault's freezer or admin can run this action."),
    ("NotPendingAdmin()", "NotPendingAdmin", "only the proposed admin can accept the admin role."),
    ("AlreadyScheduled()", "AlreadyScheduled", "this exact action is already scheduled in the vault's timelock. Check Scheduled actions to execute or cancel it."),
    ("AlreadyScheduled(bytes32)", "AlreadyScheduled", "this exact action is already scheduled in the vault's timelock. Check Scheduled actions to execute or cancel it."),
    ("ActionAlreadyScheduled()", "AlreadyScheduled", "this exact action is already scheduled in the vault's timelock. Check Scheduled actions to execute or cancel it."),
    ("NotScheduled()", "NotScheduled", "that action id is not currently scheduled in the vault."),
    ("NotScheduled(bytes32)", "NotScheduled", "that action id is not currently scheduled in the vault."),
    ("ActionNotScheduled()", "NotScheduled", "that action id is not currently scheduled in the vault."),
    ("NotReady()", "NotReady", "this scheduled action is still waiting in its timelock and cannot be executed yet."),
    ("TimelockNotReady()", "TimelockNotReady", "this scheduled action is still waiting in its timelock and cannot be executed yet."),
    ("Expired()", "Expired", "this scheduled action's 7-day execution window has expired. Schedule it again if still needed."),
    ("ActionExpired()", "ActionExpired", "this scheduled action's 7-day execution window has expired. Schedule it again if still needed."),
    ("StaleUnfreeze()", "StaleUnfreeze", "an unfreeze scheduled before the latest freeze cannot run. Schedule a new unfreeze instead."),
    ("FeeTooHigh()", "FeeTooHigh", "one of the fees exceeds the vault's maximum allowed fee. Lower the fee and try again."),
    ("DepositFeeTooHigh()", "DepositFeeTooHigh", "a deposit fee exceeds the vault's maximum allowed fee. Lower the fee and try again."),
    ("WithdrawFeeTooHigh()", "WithdrawFeeTooHigh", "a withdraw fee exceeds the vault's maximum allowed fee. Lower the fee and try again."),
    ("RelayFeeTooHigh()", "RelayFeeTooHigh", "a relay-fee menu entry exceeds the vault's limit. Lower the entry and try again."),
    ("ZeroAmount()", "ZeroAmount", "denominations must be greater than zero."),
    ("ZeroDenom()", "ZeroDenom", "denominations must be greater than zero."),
    ("ZeroDenomination()", "ZeroDenomination", "denominations must be greater than zero."),
    ("DuplicateDenom()", "DuplicateDenom", "that denomination is already listed for this token."),
    ("DenomAlreadyExists()", "DenomAlreadyExists", "that denomination is already listed for this token."),
    ("NotSorted()", "NotSorted", "denominations must be strictly increasing."),
    ("BadLength()", "BadLength", "the list lengths do not match the token's denominations. Enter one entry per denomination."),
    ("LengthMismatch()", "LengthMismatch", "the list lengths do not match the token's denominations. Enter one entry per denomination."),
    ("ArrayLengthMismatch()", "ArrayLengthMismatch", "the list lengths do not match the token's denominations. Enter one entry per denomination."),
    ("EmptyArray()", "EmptyArray", "the list cannot be empty."),
    ("EmptyDenoms()", "EmptyDenoms", "at least one denomination is required."),
    ("TooManyDenoms()", "TooManyDenoms", "that exceeds the vault's limit on denominations."),
    ("TooManyDenominations()", "TooManyDenominations", "that exceeds the vault's limit on denominations."),
    ("TooManyMenuEntries()", "TooManyMenuEntries", "a relay-fee menu has more entries than the vault allows."),
    ("BadRelayMenu()", "BadRelayMenu", "the relay-fee menu is not valid for this token's denominations."),
    ("InvalidRelayMenu()", "InvalidRelayMenu", "the relay-fee menu is not valid for this token's denominations."),
    ("ZeroFees()", "ZeroFees", "there are no accrued fees to withdraw for this token."),
    ("NoFees()", "NoFees", "there are no accrued fees to withdraw for this token."),
    ("NoAccruedFees()", "NoAccruedFees", "there are no accrued fees to withdraw for this token."),
    ("NothingToWithdraw()", "NothingToWithdraw", "there are no accrued fees to withdraw for this token."),
    ("InvalidCap()", "InvalidCap", "the cap settings are not valid for this vault."),
    ("BadCap()", "BadCap", "the cap settings are not valid for this vault."),
    ("BadWindow()", "BadWindow", "the cap window is not valid for this vault."),
    ("ZeroWindow()", "ZeroWindow", "the cap window cannot be zero when caps are enabled."),
    ("InvalidWeight()", "InvalidWeight", "the cap weight is not valid for this vault."),
    ("ZeroWeight()", "ZeroWeight", "the cap weight cannot be zero."),
    ("InvalidAction()", "InvalidAction", "this vault does not recognize that timelock action."),
    ("UnknownAction()", "UnknownAction", "this vault does not recognize that timelock action."),
];

fn extract_hex_tokens(err: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let bytes = err.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'0' && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
            let start = i + 2;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
            let len = end - start;
            if len >= 8 && len % 2 == 0 {
                if let Ok(decoded) = util::hex_bytes(&err[i..end]) {
                    out.push(decoded);
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

fn decode_error_string(data: &[u8]) -> Option<String> {
    if data.len() < 4 + 64 || data[..4] != [0x08, 0xc3, 0x79, 0xa0] {
        return None;
    }
    let body = &data[4..];
    let w = Words(body);
    let off = w.u64(0).ok()? as usize;
    if off % 32 != 0 || off + 32 > body.len() {
        return None;
    }
    let len = w.u64(off / 32).ok()? as usize;
    let start = off + 32;
    let end = start.checked_add(len)?;
    let slice = body.get(start..end)?;
    let s = String::from_utf8_lossy(slice).trim().to_owned();
    if s.is_empty() { None } else { Some(s) }
}

pub fn decode_revert(err: &str) -> RevertKind {
    if vault::is_transient_rpc_error(err) || err.contains("answered something that isn't JSON") {
        return RevertKind::Rpc(err.to_owned());
    }
    let timelock_sel = selector("TimelockRequired()");
    let tokens = extract_hex_tokens(err);
    for data in &tokens {
        let sel: [u8; 4] = [data[0], data[1], data[2], data[3]];
        if sel == timelock_sel {
            return RevertKind::TimelockRequired;
        }
        if let Some(msg) = decode_error_string(data) {
            if msg.contains("TimelockRequired") {
                return RevertKind::TimelockRequired;
            }
            return RevertKind::ErrorString(msg);
        }
        if sel == [0x4e, 0x48, 0x7b, 0x71] && data.len() >= 36 {
            if let Ok(code) = Words(&data[4..]).u64(0) {
                return RevertKind::Panic(code);
            }
        }
        for &(sig, name, detail) in KNOWN_ERRORS {
            if selector(sig) == sel {
                return RevertKind::Known { name, detail };
            }
        }
    }
    // Check text names if the RPC decoded the custom error name without returning raw hex.
    if err.contains("TimelockRequired") {
        return RevertKind::TimelockRequired;
    }
    for &(_, name, detail) in KNOWN_ERRORS {
        if err.contains(name) {
            return RevertKind::Known { name, detail };
        }
    }
    // Prefer a 4-byte or non-20-byte hex token if present (skip bare 20-byte addresses).
    if let Some(data) = tokens.iter().rev().find(|d| d.len() != 20).or_else(|| tokens.last()) {
        return RevertKind::UnknownSelector(hex0x(&data[..4]));
    }
    RevertKind::Rpc(err.to_owned())
}

fn format_known_detail(name: &str, detail: &str) -> String {
    if let Some((first, rest)) = detail.split_once('.') {
        let rest = rest.trim();
        if rest.is_empty() {
            format!("{first} ({name}).")
        } else {
            format!("{first} ({name}). {rest}")
        }
    } else {
        format!("{detail} ({name}).")
    }
}

pub fn format_refusal(op: &str, err: &str) -> String {
    format_revert(op, decode_revert(err))
}

fn format_revert(op: &str, kind: RevertKind) -> String {
    let title = quoted_action_label(op);
    match kind {
        RevertKind::TimelockRequired => {
            format!("The vault refused {title}: this change must go through the vault's timelock (TimelockRequired).")
        }
        RevertKind::Known { name, detail } => {
            format!("The vault refused {title}: {}", format_known_detail(name, detail))
        }
        RevertKind::ErrorString(msg) => {
            format!("The vault refused {title}: {msg}")
        }
        RevertKind::Panic(code) => {
            let why = match code {
                0x01 => "an internal assertion failed",
                0x11 => "a number overflowed or underflowed",
                0x12 => "it divided by zero",
                0x21 => "an action code was out of range",
                0x32 => "a list index was out of range",
                _ => "the vault hit an internal error",
            };
            format!("The vault refused {title}: {why} (panic 0x{code:x}). Check the parameters and try again.")
        }
        RevertKind::UnknownSelector(sel) => {
            format!("The vault refused {title} with an unrecognized error ({sel}). Check the vault's current settings and parameters.")
        }
        RevertKind::Rpc(raw) if is_revert(&raw) => format!(
            "The vault refused {title} without giving a reason. Check that this vault has this action and that the new value differs from its current setting."
        ),
        RevertKind::Rpc(raw) => raw,
    }
}

// ── Input validation (runs BEFORE any RPC read) ─────────────────────────

#[derive(Clone, Debug)]
struct TokenRef {
    address: [u8; 20],
    symbol: String,
    decimals: Option<u8>,
}

fn check_address(text: &str, field: &str, allow_zero: bool) -> Result<[u8; 20], String> {
    let t = text.trim();
    if t.is_empty() {
        return Err(format!("Enter an Ethereum address for {field}."));
    }
    let addr = util::eth_address(t).map_err(|_| format!("{field} must be a valid Ethereum address (0x followed by 40 hex digits)."))?;
    if util::bad_checksum(t) {
        return Err(format!(
            "{field} fails its EIP-55 checksum (expected {}). Check the address before continuing.",
            checksum_address(&addr)
        ));
    }
    if !allow_zero && addr == ZERO_ADDRESS {
        return Err(format!("{field} cannot be the zero address (0x0000…0000)."));
    }
    Ok(addr)
}

fn parse_u64_field(v: &Value, keys: &[&str], field: &str) -> Result<u64, String> {
    for k in keys {
        if let Some(val) = v.get(*k) {
            if val.is_null() {
                continue;
            }
            if let Some(n) = val.as_u64() {
                return Ok(n);
            }
            if let Some(s) = val.as_str() {
                let t: String = s.trim().chars().filter(|c| *c != ',' && *c != '_' && *c != ' ').collect();
                if t.is_empty() {
                    return Err(format!("Enter a whole number of seconds for {field}."));
                }
                return t
                    .parse::<u64>()
                    .map_err(|_| format!("{field} must be a non-negative whole number fitting in uint64."));
            }
            return Err(format!("{field} must be a non-negative whole number fitting in uint64."));
        }
    }
    Err(format!("Enter a value for {field}."))
}

fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str))
}

fn string_list(v: &Value, keys: &[&str], field: &str) -> Result<Vec<String>, String> {
    let arr = keys
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_array))
        .ok_or_else(|| format!("Provide a list for {field}."))?;
    if arr.is_empty() {
        return Err(format!("{field} cannot be empty."));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| format!("Every entry in {field} must be a decimal string."))?;
        out.push(s.to_owned());
    }
    Ok(out)
}

fn resolve_token_ref(dep: &Deployment, text: &str, for_register: bool) -> Result<TokenRef, String> {
    let t = text.trim();
    if t.is_empty() {
        return Err("Choose a token or enter its Ethereum address.".to_owned());
    }
    if t.starts_with("0x") || t.starts_with("0X") {
        let addr = check_address(t, "token", true)?;
        if let Some(known) = dep.tokens.iter().find(|k| k.eth_token == addr) {
            return Ok(TokenRef { address: addr, symbol: known.symbol.clone(), decimals: Some(known.decimals) });
        }
        if addr == ETH_SENTINEL || addr == ZERO_ADDRESS {
            return Ok(TokenRef { address: addr, symbol: "ETH".to_owned(), decimals: Some(18) });
        }
        return Ok(TokenRef { address: addr, symbol: checksum_address(&addr), decimals: None });
    }
    if for_register && t.eq_ignore_ascii_case("ETH") {
        return Ok(TokenRef { address: ETH_SENTINEL, symbol: "ETH".to_owned(), decimals: Some(18) });
    }
    if let Ok(known) = dep.token(t) {
        return Ok(TokenRef { address: known.eth_token, symbol: known.symbol.clone(), decimals: Some(known.decimals) });
    }
    if t.eq_ignore_ascii_case("ETH") {
        return Ok(TokenRef { address: ETH_SENTINEL, symbol: "ETH".to_owned(), decimals: Some(18) });
    }
    Err(format!("\"{t}\" is not a known token symbol on this bridge; enter its 0x Ethereum address instead."))
}

#[derive(Debug)]
enum ValidatedOp {
    RegisterToken {
        token: TokenRef,
        decimals: u8,
        denoms: Vec<[u8; 32]>,
        deposit_fees: Vec<[u8; 32]>,
        withdraw_fees: Vec<[u8; 32]>,
        release_delay: u64,
    },
    DeregisterToken {
        token: TokenRef,
    },
    AddDenomination {
        token: TokenRef,
        denom_raw: String,
        deposit_fee_raw: String,
        withdraw_fee_raw: String,
        explicit_decimals: Option<u8>,
    },
    SetFees {
        token: TokenRef,
        deposit_fees_raw: Vec<String>,
        withdraw_fees_raw: Vec<String>,
        explicit_decimals: Option<u8>,
    },
    SetRelayMenu {
        token: TokenRef,
        menus_raw: Vec<Vec<String>>,
        explicit_decimals: Option<u8>,
    },
    SetCaps {
        token: TokenRef,
        window: u64,
        deposit_cap_raw: String,
        release_cap_raw: String,
        explicit_decimals: Option<u8>,
    },
    SetGlobalCaps {
        window: u64,
        deposit_cap: [u8; 32],
        release_cap: [u8; 32],
    },
    SetCapWeight {
        token: TokenRef,
        weight: Option<[u8; 32]>,
        usd_per_token: Option<String>,
        explicit_decimals: Option<u8>,
    },
    SetReleaseDelay {
        token: TokenRef,
        delay: u64,
    },
    Freeze {
        token: TokenRef,
        deposits: bool,
        releases: bool,
    },
    FreezeAll {
        deposits: bool,
        releases: bool,
    },
    FreezeReclaims,
    Unfreeze {
        token: TokenRef,
        deposits: bool,
        releases: bool,
    },
    UnfreezeAll {
        deposits: bool,
        releases: bool,
    },
    UnfreezeReclaims,
    SetFreezer {
        freezer: [u8; 20],
    },
    ProposeAdmin {
        new_admin: [u8; 20],
    },
    AcceptAdmin,
    SetFeeRecipient {
        recipient: [u8; 20],
    },
    WithdrawFees {
        token: TokenRef,
    },
    Cancel {
        id: [u8; 32],
    },
}

fn optional_decimals(v: &Value) -> Result<Option<u8>, String> {
    let Some(val) = v.get("decimals").filter(|x| !x.is_null()) else {
        return Ok(None);
    };
    let n = if let Some(u) = val.as_u64() {
        u
    } else if let Some(s) = val.as_str() {
        s.trim()
            .parse::<u64>()
            .map_err(|_| "decimals must be a whole number between 0 and 36.".to_owned())?
    } else {
        return Err("decimals must be a whole number between 0 and 36.".to_owned());
    };
    if n > u64::from(MAX_DECIMALS) {
        return Err(format!("decimals must be between 0 and {MAX_DECIMALS}."));
    }
    Ok(Some(n as u8))
}

fn validate_op(dep: &Deployment, a: &Value) -> Result<(String, ValidatedOp), String> {
    let raw_op = a["op"].as_str().ok_or("Provide an \"op\" name for the Ethereum admin action.")?.trim();
    let op = match raw_op.strip_prefix("eth_").unwrap_or(raw_op) {
        "set_delay" => "set_release_delay",
        other => other,
    };
    let validated = match op {
        "register_token" => {
            let token_str = str_field(a, &["token", "eth_token"]).unwrap_or("");
            let token = resolve_token_ref(dep, token_str, true)?;
            let decimals = match optional_decimals(a)? {
                Some(d) => d,
                None if token.address == ETH_SENTINEL => 18,
                None => return Err("Enter decimals for the token (for example, 6 for USDC or 18 for ETH).".to_owned()),
            };
            let denoms_raw = string_list(a, &["denoms", "denominations"], "denominations")?;
            let df_raw = string_list(a, &["deposit_fees", "depositFees"], "deposit fees")?;
            let wf_raw = string_list(a, &["withdraw_fees", "withdrawFees"], "withdraw fees")?;
            if denoms_raw.len() != df_raw.len() || denoms_raw.len() != wf_raw.len() {
                return Err(format!(
                    "The denomination ({}) and fee lists (deposit {}, withdraw {}) must have the same length.",
                    denoms_raw.len(),
                    df_raw.len(),
                    wf_raw.len()
                ));
            }
            let mut denoms = Vec::with_capacity(denoms_raw.len());
            let mut deposit_fees = Vec::with_capacity(df_raw.len());
            let mut withdraw_fees = Vec::with_capacity(wf_raw.len());
            for (i, s) in denoms_raw.iter().enumerate() {
                let d = parse_u256_amount(s, decimals, &format!("denomination #{}", i + 1))?;
                if u256_is_zero(&d) {
                    return Err(format!("Denomination #{} must be greater than zero.", i + 1));
                }
                denoms.push(d);
            }
            for (i, s) in df_raw.iter().enumerate() {
                deposit_fees.push(parse_u256_amount(s, decimals, &format!("deposit fee #{}", i + 1))?);
            }
            for (i, s) in wf_raw.iter().enumerate() {
                withdraw_fees.push(parse_u256_amount(s, decimals, &format!("withdraw fee #{}", i + 1))?);
            }
            let release_delay = parse_u64_field(a, &["release_delay", "releaseDelay", "release_delay_s", "delay"], "release delay")?;
            ValidatedOp::RegisterToken { token, decimals, denoms, deposit_fees, withdraw_fees, release_delay }
        }
        "deregister_token" => {
            let token = resolve_token_ref(dep, str_field(a, &["token", "eth_token"]).unwrap_or(""), false)?;
            ValidatedOp::DeregisterToken { token }
        }
        "add_denomination" => {
            let token = resolve_token_ref(dep, str_field(a, &["token", "eth_token"]).unwrap_or(""), false)?;
            let explicit_decimals = optional_decimals(a)?;
            let denom_raw = str_field(a, &["denom", "denomination", "amount"])
                .ok_or("Enter a denomination amount.")?
                .to_owned();
            let deposit_fee_raw = str_field(a, &["deposit_fee", "depositFee"]).unwrap_or("0").to_owned();
            let withdraw_fee_raw = str_field(a, &["withdraw_fee", "withdrawFee"]).unwrap_or("0").to_owned();
            check_decimal_syntax(&denom_raw, "denomination")?;
            check_decimal_syntax(&deposit_fee_raw, "deposit fee")?;
            check_decimal_syntax(&withdraw_fee_raw, "withdraw fee")?;
            if let Some(dec) = explicit_decimals.or(token.decimals) {
                let d = parse_u256_amount(&denom_raw, dec, "denomination")?;
                if u256_is_zero(&d) {
                    return Err("Denomination must be greater than zero.".to_owned());
                }
                let _ = parse_u256_amount(&deposit_fee_raw, dec, "deposit fee")?;
                let _ = parse_u256_amount(&withdraw_fee_raw, dec, "withdraw fee")?;
            }
            ValidatedOp::AddDenomination { token, denom_raw, deposit_fee_raw, withdraw_fee_raw, explicit_decimals }
        }
        "set_fees" => {
            let token = resolve_token_ref(dep, str_field(a, &["token", "eth_token"]).unwrap_or(""), false)?;
            let explicit_decimals = optional_decimals(a)?;
            let deposit_fees_raw = string_list(a, &["deposit_fees", "depositFees"], "deposit fees")?;
            let withdraw_fees_raw = string_list(a, &["withdraw_fees", "withdrawFees"], "withdraw fees")?;
            if deposit_fees_raw.len() != withdraw_fees_raw.len() {
                return Err(format!(
                    "Deposit fees ({}) and withdraw fees ({}) must have the same length.",
                    deposit_fees_raw.len(),
                    withdraw_fees_raw.len()
                ));
            }
            for (i, s) in deposit_fees_raw.iter().enumerate() {
                let label = format!("deposit fee #{}", i + 1);
                if let Some(dec) = explicit_decimals.or(token.decimals) {
                    let _ = parse_u256_amount(s, dec, &label)?;
                } else {
                    check_decimal_syntax(s, &label)?;
                }
            }
            for (i, s) in withdraw_fees_raw.iter().enumerate() {
                let label = format!("withdraw fee #{}", i + 1);
                if let Some(dec) = explicit_decimals.or(token.decimals) {
                    let _ = parse_u256_amount(s, dec, &label)?;
                } else {
                    check_decimal_syntax(s, &label)?;
                }
            }
            ValidatedOp::SetFees { token, deposit_fees_raw, withdraw_fees_raw, explicit_decimals }
        }
        "set_relay_menu" => {
            let token = resolve_token_ref(dep, str_field(a, &["token", "eth_token"]).unwrap_or(""), false)?;
            let explicit_decimals = optional_decimals(a)?;
            let outer = a
                .get("menus")
                .and_then(Value::as_array)
                .ok_or("Provide \"menus\" as a list of fee lists (one per denomination).")?;
            if outer.is_empty() {
                return Err("menus cannot be empty.".to_owned());
            }
            let mut menus_raw = Vec::with_capacity(outer.len());
            for (i, row_val) in outer.iter().enumerate() {
                let row = row_val
                    .as_array()
                    .ok_or_else(|| format!("Menu #{} must be a list of decimal fee strings.", i + 1))?;
                let mut entries = Vec::with_capacity(row.len());
                for (j, entry) in row.iter().enumerate() {
                    let s = entry
                        .as_str()
                        .ok_or_else(|| format!("Menu #{} entry #{} must be a decimal string.", i + 1, j + 1))?;
                    let label = format!("menu #{} entry #{}", i + 1, j + 1);
                    if let Some(dec) = explicit_decimals.or(token.decimals) {
                        let _ = parse_u256_amount(s, dec, &label)?;
                    } else {
                        check_decimal_syntax(s, &label)?;
                    }
                    entries.push(s.to_owned());
                }
                menus_raw.push(entries);
            }
            ValidatedOp::SetRelayMenu { token, menus_raw, explicit_decimals }
        }
        "set_caps" => {
            let token = resolve_token_ref(dep, str_field(a, &["token", "eth_token"]).unwrap_or(""), false)?;
            let explicit_decimals = optional_decimals(a)?;
            let window = parse_u64_field(a, &["window", "window_s"], "cap window")?;
            let deposit_cap_raw = str_field(a, &["deposit_cap", "depositCap"]).ok_or("Enter a deposit cap.")?.to_owned();
            let release_cap_raw = str_field(a, &["release_cap", "releaseCap"]).ok_or("Enter a release cap.")?.to_owned();
            if let Some(dec) = explicit_decimals.or(token.decimals) {
                let _ = parse_u256_amount(&deposit_cap_raw, dec, "deposit cap")?;
                let _ = parse_u256_amount(&release_cap_raw, dec, "release cap")?;
            } else {
                check_decimal_syntax(&deposit_cap_raw, "deposit cap")?;
                check_decimal_syntax(&release_cap_raw, "release cap")?;
            }
            ValidatedOp::SetCaps { token, window, deposit_cap_raw, release_cap_raw, explicit_decimals }
        }
        "set_global_caps" => {
            let window = parse_u64_field(a, &["window", "window_s"], "global cap window")?;
            let deposit_cap_raw = str_field(a, &["deposit_cap", "depositCap"]).ok_or("Enter a global deposit cap (in USD).")?;
            let release_cap_raw = str_field(a, &["release_cap", "releaseCap"]).ok_or("Enter a global release cap (in USD).")?;
            let deposit_cap = parse_u256_amount(deposit_cap_raw, GLOBAL_CAP_DECIMALS, "global deposit cap")?;
            let release_cap = parse_u256_amount(release_cap_raw, GLOBAL_CAP_DECIMALS, "global release cap")?;
            ValidatedOp::SetGlobalCaps { window, deposit_cap, release_cap }
        }
        "set_cap_weight" => {
            let token = resolve_token_ref(dep, str_field(a, &["token", "eth_token"]).unwrap_or(""), false)?;
            let explicit_decimals = optional_decimals(a)?;
            if let Some(w_str) = str_field(a, &["weight", "cap_weight"]) {
                let weight = parse_u256_int(w_str, "cap weight")?;
                ValidatedOp::SetCapWeight { token, weight: Some(weight), usd_per_token: None, explicit_decimals }
            } else if let Some(u_str) = str_field(a, &["usd_per_token"]) {
                check_decimal_syntax(u_str, "usd_per_token")?;
                if let Some(dec) = explicit_decimals.or(token.decimals) {
                    let _ = usd_per_token_to_weight(u_str, dec)?;
                }
                ValidatedOp::SetCapWeight { token, weight: None, usd_per_token: Some(u_str.to_owned()), explicit_decimals }
            } else {
                return Err("Enter a cap weight (whole number) or usd_per_token.".to_owned());
            }
        }
        "set_release_delay" => {
            let token = resolve_token_ref(dep, str_field(a, &["token", "eth_token"]).unwrap_or(""), false)?;
            let delay = parse_u64_field(a, &["delay", "delay_s", "release_delay", "release_delay_s"], "release delay")?;
            ValidatedOp::SetReleaseDelay { token, delay }
        }
        "freeze" => {
            let token = resolve_token_ref(dep, str_field(a, &["token", "eth_token"]).unwrap_or(""), false)?;
            let deposits = a["deposits"].as_bool().unwrap_or(false);
            let releases = a["releases"].as_bool().unwrap_or(false);
            if !deposits && !releases {
                return Err("Choose deposits, releases, or both to freeze.".to_owned());
            }
            ValidatedOp::Freeze { token, deposits, releases }
        }
        "freeze_all" => {
            let deposits = a["deposits"].as_bool().unwrap_or(false);
            let releases = a["releases"].as_bool().unwrap_or(false);
            if !deposits && !releases {
                return Err("Choose deposits, releases, or both to freeze.".to_owned());
            }
            ValidatedOp::FreezeAll { deposits, releases }
        }
        "freeze_reclaims" => ValidatedOp::FreezeReclaims,
        "unfreeze" => {
            let token = resolve_token_ref(dep, str_field(a, &["token", "eth_token"]).unwrap_or(""), false)?;
            let deposits = a["deposits"].as_bool().unwrap_or(false);
            let releases = a["releases"].as_bool().unwrap_or(false);
            if !deposits && !releases {
                return Err("Choose deposits, releases, or both to unfreeze.".to_owned());
            }
            ValidatedOp::Unfreeze { token, deposits, releases }
        }
        "unfreeze_all" => {
            let deposits = a["deposits"].as_bool().unwrap_or(false);
            let releases = a["releases"].as_bool().unwrap_or(false);
            if !deposits && !releases {
                return Err("Choose deposits, releases, or both to unfreeze.".to_owned());
            }
            ValidatedOp::UnfreezeAll { deposits, releases }
        }
        "unfreeze_reclaims" => ValidatedOp::UnfreezeReclaims,
        "set_freezer" => {
            let addr = check_address(str_field(a, &["freezer", "address"]).unwrap_or(""), "freezer", true)?;
            ValidatedOp::SetFreezer { freezer: addr }
        }
        "propose_admin" => {
            let addr = check_address(str_field(a, &["admin", "new_admin", "address"]).unwrap_or(""), "new admin", true)?;
            ValidatedOp::ProposeAdmin { new_admin: addr }
        }
        "accept_admin" => ValidatedOp::AcceptAdmin,
        "set_fee_recipient" => {
            let addr = check_address(str_field(a, &["recipient", "fee_recipient", "address"]).unwrap_or(""), "fee recipient", false)?;
            ValidatedOp::SetFeeRecipient { recipient: addr }
        }
        "withdraw_fees" => {
            let token = resolve_token_ref(dep, str_field(a, &["token", "eth_token"]).unwrap_or(""), false)?;
            ValidatedOp::WithdrawFees { token }
        }
        "cancel" => {
            let raw_id = str_field(a, &["id", "action_id"]).ok_or("Enter the 32-byte scheduled action id (0x…).")?;
            let id = util::hex32(raw_id).map_err(|_| "Action id must be a 32-byte hex value (0x followed by 64 hex digits).".to_owned())?;
            ValidatedOp::Cancel { id }
        }
        other => {
            return Err(format!("Unknown Ethereum admin op \"{other}\". Choose one of the supported vault admin actions."));
        }
    };
    Ok((op.to_owned(), validated))
}

// ── Vault role snapshot ─────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct VaultRoles {
    pub admin: [u8; 20],
    pub pending_admin: [u8; 20],
    pub freezer: [u8; 20],
    pub fee_recipient: [u8; 20],
    pub admin_delay_s: Option<u64>,
}

pub fn read_vault_roles(eth: &dyn EthSource, vault: &[u8; 20]) -> Result<VaultRoles, String> {
    let calls = vec![
        calldata("admin()", &[]),
        calldata("pendingAdmin()", &[]),
        calldata("freezer()", &[]),
        calldata("feeRecipient()", &[]),
        calldata("adminDelay()", &[]),
    ];
    let ans = eth.calls(vault, &calls)?;
    let get = |i: usize, name: &str| -> Result<&[u8], String> {
        ans.get(i)
            .ok_or_else(|| format!("missing answer for {name}"))?
            .as_deref()
            .map_err(|e| format!("the vault's {name}: {e}"))
    };
    let admin = Words(get(0, "admin()")?).address(0)?;
    let pending_admin = Words(get(1, "pendingAdmin()")?).address(0)?;
    let freezer = Words(get(2, "freezer()")?).address(0)?;
    let fee_recipient = Words(get(3, "feeRecipient()")?).address(0)?;
    // `None` only when the vault itself refuses `adminDelay()` (an older vault without the timelock).
    // A timeout, a rate limit or a missing answer is an error: read as "no timelock" it would hide
    // scheduled actions on a vault that has one.
    let admin_delay_s = match ans.get(4) {
        Some(Ok(b)) => Some(Words(b).u64(0).map_err(|e| format!("the vault's adminDelay(): {e}"))?),
        Some(Err(e)) if is_revert(e) => None,
        Some(Err(e)) => return Err(format!("the vault's adminDelay(): {e}")),
        None => return Err("missing answer for adminDelay()".to_owned()),
    };
    Ok(VaultRoles { admin, pending_admin, freezer, fee_recipient, admin_delay_s })
}

/// The direct function an older vault (before the timelock) has for an action the current vault
/// only takes through `schedule`; its arguments are encoded like the timelock params.
fn legacy_direct_sig(action: TimelockAction) -> Option<&'static str> {
    match action {
        TimelockAction::Unfreeze => Some("unfreeze(address,bool,bool)"),
        TimelockAction::UnfreezeAll => Some("unfreezeAll(bool,bool)"),
        TimelockAction::SetFreezer => Some("setFreezer(address)"),
        TimelockAction::ProposeAdmin => Some("proposeAdmin(address)"),
        TimelockAction::SetFeeRecipient => Some("setFeeRecipient(address)"),
        _ => None,
    }
}

/// Whether an `eth_call` error is the contract refusing the call (a revert), as opposed to the
/// RPC failing to answer.
fn is_revert(err: &str) -> bool {
    !vault::is_transient_rpc_error(err) && err.to_ascii_lowercase().contains("revert")
}

fn resolve_decimals(eth: &dyn EthSource, vault: &[u8; 20], op: &str, token: &TokenRef, explicit: Option<u8>) -> Result<u8, String> {
    if let Some(d) = explicit.or(token.decimals) {
        return Ok(d);
    }
    let raw = eth
        .call(vault, &calldata("tokenConfig(address)", &[word_address(&token.address)]))
        .map_err(|e| format_refusal(op, &e))?;
    let w = Words(&raw);
    let registered = w.boolean(0)?;
    if !registered {
        return Err(format!(
            "The vault refused {}: {} is not registered in the vault (NotRegistered).",
            quoted_action_label(op),
            checksum_address(&token.address)
        ));
    }
    let dec = w.u64(3)?;
    if dec > u64::from(MAX_DECIMALS) {
        return Err(format!("The vault reported unexpected decimals ({dec}) for {}.", checksum_address(&token.address)));
    }
    Ok(dec as u8)
}

fn freeze_sides_words(deposits: bool, releases: bool) -> &'static str {
    match (deposits, releases) {
        (true, true) => "deposits and releases",
        (true, false) => "deposits",
        (false, true) => "releases",
        (false, false) => "nothing",
    }
}

enum SenderRole {
    Admin,
    FreezerOrAdmin,
    Anyone,
    PendingAdmin,
}

impl SenderRole {
    fn fields(&self, roles: &VaultRoles) -> (&'static str, Option<String>, Option<String>, String) {
        let admin_cs = checksum_address(&roles.admin);
        let freezer_cs = checksum_address(&roles.freezer);
        let pending_cs = checksum_address(&roles.pending_admin);
        let recipient_cs = checksum_address(&roles.fee_recipient);
        match self {
            SenderRole::Admin => (
                "admin",
                Some(admin_cs.clone()),
                None,
                format!("Send from the admin ({admin_cs})."),
            ),
            SenderRole::FreezerOrAdmin => {
                if roles.freezer == ZERO_ADDRESS || roles.freezer == roles.admin {
                    (
                        "freezer or admin",
                        Some(admin_cs.clone()),
                        None,
                        format!("Send from the freezer / admin ({admin_cs})."),
                    )
                } else {
                    (
                        "freezer or admin",
                        Some(freezer_cs.clone()),
                        Some(admin_cs.clone()),
                        format!("Send from the freezer ({freezer_cs}) or the admin ({admin_cs})."),
                    )
                }
            }
            SenderRole::Anyone => (
                "anyone",
                None,
                None,
                format!("Anyone can send this; accrued fees go to the fee recipient ({recipient_cs})."),
            ),
            SenderRole::PendingAdmin => (
                "pending_admin",
                Some(pending_cs.clone()),
                None,
                format!("Send from the proposed admin ({pending_cs})."),
            ),
        }
    }

    fn sim_from(&self, roles: &VaultRoles) -> Result<[u8; 20], String> {
        match self {
            SenderRole::Admin | SenderRole::Anyone => Ok(roles.admin),
            SenderRole::FreezerOrAdmin => {
                if roles.freezer != ZERO_ADDRESS {
                    Ok(roles.freezer)
                } else {
                    Ok(roles.admin)
                }
            }
            SenderRole::PendingAdmin => {
                if roles.pending_admin == ZERO_ADDRESS {
                    Err("No admin transfer is pending on this vault; propose a new admin first.".to_owned())
                } else {
                    Ok(roles.pending_admin)
                }
            }
        }
    }
}

struct PreparedOp {
    role: SenderRole,
    summary: String,
    /// Direct call data (present for direct and conditional ops; `None` for always-timelocked ops).
    direct_calldata: Option<Vec<u8>>,
    /// Timelock `(action, abi.encode(params))` (present for conditional and always-timelocked ops).
    timelock: Option<(TimelockAction, Vec<u8>)>,
}

fn prepare_op(eth: &dyn EthSource, vault: &[u8; 20], op: &str, validated: ValidatedOp) -> Result<PreparedOp, String> {
    Ok(match validated {
        ValidatedOp::RegisterToken { token, decimals, denoms, deposit_fees, withdraw_fees, release_delay } => {
            let list: Vec<String> = denoms.iter().map(|d| format_u256_amount(d, decimals)).collect();
            let summary = format!(
                "Register {} ({} decimals, denominations {}, release delay {})",
                token.symbol,
                decimals,
                list.join(", "),
                duration_text(release_delay)
            );
            PreparedOp {
                role: SenderRole::Admin,
                summary,
                direct_calldata: Some(encode_register_token(&token.address, decimals, &denoms, &deposit_fees, &withdraw_fees, release_delay)),
                timelock: None,
            }
        }
        ValidatedOp::DeregisterToken { token } => PreparedOp {
            role: SenderRole::Admin,
            summary: format!("Delist {} from the vault", token.symbol),
            direct_calldata: Some(encode_deregister_token(&token.address)),
            timelock: None,
        },
        ValidatedOp::AddDenomination { token, denom_raw, deposit_fee_raw, withdraw_fee_raw, explicit_decimals } => {
            let dec = resolve_decimals(eth, vault, op, &token, explicit_decimals)?;
            let denom = parse_u256_amount(&denom_raw, dec, "denomination")?;
            if u256_is_zero(&denom) {
                return Err("Denomination must be greater than zero.".to_owned());
            }
            let df = parse_u256_amount(&deposit_fee_raw, dec, "deposit fee")?;
            let wf = parse_u256_amount(&withdraw_fee_raw, dec, "withdraw fee")?;
            let summary = format!(
                "Add denomination {} {} (deposit fee {}, withdraw fee {})",
                format_u256_amount(&denom, dec),
                token.symbol,
                format_u256_amount(&df, dec),
                format_u256_amount(&wf, dec)
            );
            PreparedOp {
                role: SenderRole::Admin,
                summary,
                direct_calldata: Some(encode_add_denomination(&token.address, &denom, &df, &wf)),
                timelock: None,
            }
        }
        ValidatedOp::SetFees { token, deposit_fees_raw, withdraw_fees_raw, explicit_decimals } => {
            let dec = resolve_decimals(eth, vault, op, &token, explicit_decimals)?;
            let mut dfs = Vec::with_capacity(deposit_fees_raw.len());
            let mut wfs = Vec::with_capacity(withdraw_fees_raw.len());
            for (i, s) in deposit_fees_raw.iter().enumerate() {
                dfs.push(parse_u256_amount(s, dec, &format!("deposit fee #{}", i + 1))?);
            }
            for (i, s) in withdraw_fees_raw.iter().enumerate() {
                wfs.push(parse_u256_amount(s, dec, &format!("withdraw fee #{}", i + 1))?);
            }
            let df_txt: Vec<String> = dfs.iter().map(|w| format_u256_amount(w, dec)).collect();
            let wf_txt: Vec<String> = wfs.iter().map(|w| format_u256_amount(w, dec)).collect();
            let summary = format!("Set fees for {} (deposit [{}], withdraw [{}])", token.symbol, df_txt.join(", "), wf_txt.join(", "));
            let params = encode_set_fees_params(&token.address, &dfs, &wfs);
            PreparedOp {
                role: SenderRole::Admin,
                summary,
                direct_calldata: Some(encode_set_fees(&token.address, &dfs, &wfs)),
                timelock: Some((TimelockAction::SetFees, params)),
            }
        }
        ValidatedOp::SetRelayMenu { token, menus_raw, explicit_decimals } => {
            let dec = resolve_decimals(eth, vault, op, &token, explicit_decimals)?;
            let mut menus = Vec::with_capacity(menus_raw.len());
            for (i, row) in menus_raw.iter().enumerate() {
                let mut parsed = Vec::with_capacity(row.len());
                for (j, s) in row.iter().enumerate() {
                    parsed.push(parse_u256_amount(s, dec, &format!("menu #{} entry #{}", i + 1, j + 1))?);
                }
                menus.push(parsed);
            }
            let summary = format!("Set relay-fee menu for {} ({} denominations)", token.symbol, menus.len());
            PreparedOp {
                role: SenderRole::Admin,
                summary,
                direct_calldata: Some(encode_set_relay_menu(&token.address, &menus)),
                timelock: None,
            }
        }
        ValidatedOp::SetCaps { token, window, deposit_cap_raw, release_cap_raw, explicit_decimals } => {
            let dec = resolve_decimals(eth, vault, op, &token, explicit_decimals)?;
            let dc = parse_u256_amount(&deposit_cap_raw, dec, "deposit cap")?;
            let rc = parse_u256_amount(&release_cap_raw, dec, "release cap")?;
            let summary = format!(
                "Set caps for {} (window {}, deposit cap {} {}, release cap {} {})",
                token.symbol,
                if window == 0 { "off".to_owned() } else { duration_text(window) },
                format_u256_amount(&dc, dec),
                token.symbol,
                format_u256_amount(&rc, dec),
                token.symbol
            );
            let params = encode_set_caps_params(&token.address, window, &dc, &rc);
            PreparedOp {
                role: SenderRole::Admin,
                summary,
                direct_calldata: Some(encode_set_caps(&token.address, window, &dc, &rc)),
                timelock: Some((TimelockAction::SetCaps, params)),
            }
        }
        ValidatedOp::SetGlobalCaps { window, deposit_cap, release_cap } => {
            let summary = format!(
                "Set global caps (window {}, deposit cap ${}, release cap ${})",
                if window == 0 { "off".to_owned() } else { duration_text(window) },
                format_u256_amount(&deposit_cap, GLOBAL_CAP_DECIMALS),
                format_u256_amount(&release_cap, GLOBAL_CAP_DECIMALS)
            );
            let params = encode_set_global_caps_params(window, &deposit_cap, &release_cap);
            PreparedOp {
                role: SenderRole::Admin,
                summary,
                direct_calldata: Some(encode_set_global_caps(window, &deposit_cap, &release_cap)),
                timelock: Some((TimelockAction::SetGlobalCaps, params)),
            }
        }
        ValidatedOp::SetCapWeight { token, weight, usd_per_token, explicit_decimals } => {
            let w = match (weight, usd_per_token) {
                (Some(w), _) => w,
                (None, Some(u)) => {
                    let dec = resolve_decimals(eth, vault, op, &token, explicit_decimals)?;
                    usd_per_token_to_weight(&u, dec)?
                }
                (None, None) => return Err("Enter a cap weight.".to_owned()),
            };
            let summary = format!("Set cap weight for {} to {}", token.symbol, eth::u256_dec(&w));
            let params = encode_set_cap_weight_params(&token.address, &w);
            PreparedOp {
                role: SenderRole::Admin,
                summary,
                direct_calldata: Some(encode_set_cap_weight(&token.address, &w)),
                timelock: Some((TimelockAction::SetCapWeight, params)),
            }
        }
        ValidatedOp::SetReleaseDelay { token, delay } => {
            let delay_word = if delay == 0 { "0 s".to_owned() } else { duration_text(delay) };
            let summary = format!("Set release delay for {} to {delay_word}", token.symbol);
            let params = encode_set_release_delay_params(&token.address, delay);
            PreparedOp {
                role: SenderRole::Admin,
                summary,
                direct_calldata: Some(encode_set_release_delay(&token.address, delay)),
                timelock: Some((TimelockAction::SetReleaseDelay, params)),
            }
        }
        ValidatedOp::Freeze { token, deposits, releases } => PreparedOp {
            role: SenderRole::FreezerOrAdmin,
            summary: format!("Freeze {} for {}", freeze_sides_words(deposits, releases), token.symbol),
            direct_calldata: Some(encode_freeze(&token.address, deposits, releases)),
            timelock: None,
        },
        ValidatedOp::FreezeAll { deposits, releases } => PreparedOp {
            role: SenderRole::FreezerOrAdmin,
            summary: format!("Freeze {} for all tokens", freeze_sides_words(deposits, releases)),
            direct_calldata: Some(encode_freeze_all(deposits, releases)),
            timelock: None,
        },
        ValidatedOp::FreezeReclaims => PreparedOp {
            role: SenderRole::FreezerOrAdmin,
            summary: "Freeze reclaims on the vault".to_owned(),
            direct_calldata: Some(encode_freeze_reclaims()),
            timelock: None,
        },
        ValidatedOp::Unfreeze { token, deposits, releases } => PreparedOp {
            role: SenderRole::Admin,
            summary: format!("Unfreeze {} for {}", freeze_sides_words(deposits, releases), token.symbol),
            direct_calldata: None,
            timelock: Some((TimelockAction::Unfreeze, encode_unfreeze_params(&token.address, deposits, releases))),
        },
        ValidatedOp::UnfreezeAll { deposits, releases } => PreparedOp {
            role: SenderRole::Admin,
            summary: format!("Unfreeze {} for all tokens", freeze_sides_words(deposits, releases)),
            direct_calldata: None,
            timelock: Some((TimelockAction::UnfreezeAll, encode_unfreeze_all_params(deposits, releases))),
        },
        ValidatedOp::UnfreezeReclaims => PreparedOp {
            role: SenderRole::Admin,
            summary: "Unfreeze reclaims on the vault".to_owned(),
            direct_calldata: None,
            timelock: Some((TimelockAction::UnfreezeReclaims, Vec::new())),
        },
        ValidatedOp::SetFreezer { freezer } => PreparedOp {
            role: SenderRole::Admin,
            summary: format!("Set freezer to {}", checksum_address(&freezer)),
            direct_calldata: None,
            timelock: Some((TimelockAction::SetFreezer, encode_address_param(&freezer))),
        },
        ValidatedOp::ProposeAdmin { new_admin } => PreparedOp {
            role: SenderRole::Admin,
            summary: format!("Propose new admin {}", checksum_address(&new_admin)),
            direct_calldata: None,
            timelock: Some((TimelockAction::ProposeAdmin, encode_address_param(&new_admin))),
        },
        ValidatedOp::AcceptAdmin => PreparedOp {
            role: SenderRole::PendingAdmin,
            summary: "Accept the vault admin role".to_owned(),
            direct_calldata: Some(encode_accept_admin()),
            timelock: None,
        },
        ValidatedOp::SetFeeRecipient { recipient } => PreparedOp {
            role: SenderRole::Admin,
            summary: format!("Set fee recipient to {}", checksum_address(&recipient)),
            direct_calldata: None,
            timelock: Some((TimelockAction::SetFeeRecipient, encode_address_param(&recipient))),
        },
        ValidatedOp::WithdrawFees { token } => PreparedOp {
            role: SenderRole::Anyone,
            summary: format!("Withdraw accrued {} fees to the fee recipient", token.symbol),
            direct_calldata: Some(encode_withdraw_fees(&token.address)),
            timelock: None,
        },
        ValidatedOp::Cancel { id } => PreparedOp {
            role: SenderRole::FreezerOrAdmin,
            summary: format!("Cancel scheduled action {}", hex0x(&id)),
            direct_calldata: Some(encode_cancel(&id)),
            timelock: None,
        },
    })
}

fn build_scheduled_reply(
    eth: &dyn EthSource,
    dep: &Deployment,
    roles: &VaultRoles,
    op: &str,
    summary: &str,
    action: TimelockAction,
    params: &[u8],
) -> Result<Value, String> {
    let schedule_data = encode_schedule(action as u8, params);
    let execute_data = encode_execute(action as u8, params);
    // Verify `schedule(action, params)` against the vault from `admin`.
    eth.call_from(&roles.admin, &dep.vault, &schedule_data)
        .map_err(|e| format_refusal(op, &e))?;
    let latest = eth.block("latest")?;
    let delay_s = roles.admin_delay_s.unwrap_or(0);
    let eta = latest.timestamp.saturating_add(delay_s);
    let expires_at = eta.saturating_add(GRACE_PERIOD_S);
    let id = action_id(action as u8, params);
    let vault_cs = checksum_address(&dep.vault);
    let (from_role, from_addr, from_alt_addr, from_text) = SenderRole::Admin.fields(roles);
    let step_schedule = json!({
        "step": "schedule",
        "to": vault_cs,
        "value": "0",
        "data": hex0x(&schedule_data),
        "text": format!("Schedule: {summary}"),
    });
    let step_execute = json!({
        "step": "execute",
        "to": vault_cs,
        "value": "0",
        "data": hex0x(&execute_data),
        "text": format!("Execute after wait: {summary}"),
    });
    let wait_text = if delay_s == 0 {
        "the timelock wait".to_owned()
    } else {
        duration_text(delay_s)
    };
    let text = format!(
        "{summary}. Requires the vault's {wait_text} timelock. {from_text} Send the schedule step now, then come back after the wait to execute (within 7 days)."
    );
    Ok(json!({
        "op": op,
        "title": action_label(op),
        "kind": "scheduled",
        "from": from_role,
        "from_address": from_addr,
        "from_alt_address": from_alt_addr,
        "from_text": from_text,
        "vault": vault_cs,
        "chain_id": dep.chain_id,
        "action": action as u8,
        "action_name": action.name(),
        "action_id": hex0x(&id),
        "params": hex0x(params),
        "admin_delay_s": delay_s,
        "eta": eta,
        "grace_period_s": GRACE_PERIOD_S,
        "expires_at": expires_at,
        "steps": [step_schedule],
        "execute_step": step_execute,
        "text": text,
    }))
}

/// Plans one Ethereum vault admin operation without signing or sending anything.
/// Validates every input before making any Ethereum RPC call.
pub fn plan(eth: &dyn EthSource, dep: &Deployment, action: &Value) -> Result<Value, String> {
    let (op, validated) = validate_op(dep, action)?;
    let roles = read_vault_roles(eth, &dep.vault)?;
    if roles.admin_delay_s.is_none() {
        // An older vault (before the timelock) has no reclaim freeze and nothing to cancel: its
        // bytecode holds no freezeReclaims, unfreezeReclaims or cancel (Sepolia v2 and v5).
        match &validated {
            ValidatedOp::FreezeReclaims | ValidatedOp::UnfreezeReclaims => {
                return Err("This vault predates the reclaim freeze: its reclaims can't be frozen or unfrozen.".to_owned())
            }
            ValidatedOp::Cancel { .. } => {
                return Err("This vault has no timelock (it predates it), so nothing is ever scheduled on it and there is nothing to cancel.".to_owned())
            }
            _ => {}
        }
    }
    let mut prepared = prepare_op(eth, &dep.vault, &op, validated)?;
    if roles.admin_delay_s.is_none() {
        // An older vault (before the timelock) takes every admin change as a direct call. The
        // actions the current vault only takes through `schedule` were plain functions there,
        // with the same arguments as the timelock params.
        if prepared.direct_calldata.is_none() {
            let (tl_action, tl_params) = prepared
                .timelock
                .as_ref()
                .ok_or_else(|| format!("Internal error: no call path for {}.", quoted_action_label(&op)))?;
            let sig = legacy_direct_sig(*tl_action).ok_or_else(|| {
                "This vault predates the reclaim freeze: its reclaims can't be frozen or unfrozen.".to_owned()
            })?;
            let mut data = selector(sig).to_vec();
            data.extend_from_slice(tl_params);
            prepared.direct_calldata = Some(data);
        }
        prepared.timelock = None;
    }
    let vault_cs = checksum_address(&dep.vault);

    if let Some(direct_data) = &prepared.direct_calldata {
        let sim_from = prepared.role.sim_from(&roles)?;
        match eth.call_from(&sim_from, &dep.vault, direct_data) {
            Ok(_) => {
                let (from_role, from_addr, from_alt_addr, from_text) = prepared.role.fields(&roles);
                let step = json!({
                    "step": op,
                    "to": vault_cs,
                    "value": "0",
                    "data": hex0x(direct_data),
                    "text": prepared.summary,
                });
                let text = format!("{}. Takes effect immediately when confirmed. {from_text}", prepared.summary);
                return Ok(json!({
                    "op": op,
                    "title": action_label(&op),
                    "kind": "instant",
                    "from": from_role,
                    "from_address": from_addr,
                    "from_alt_address": from_alt_addr,
                    "from_text": from_text,
                    "vault": vault_cs,
                    "chain_id": dep.chain_id,
                    "steps": [step],
                    "text": text,
                }));
            }
            Err(e) => {
                if let Some((tl_action, tl_params)) = &prepared.timelock {
                    if matches!(decode_revert(&e), RevertKind::TimelockRequired) {
                        return build_scheduled_reply(eth, dep, &roles, &op, &prepared.summary, *tl_action, tl_params);
                    }
                }
                return Err(format_refusal(&op, &e));
            }
        }
    }

    let (tl_action, tl_params) = prepared
        .timelock
        .ok_or_else(|| format!("Internal error: no call path for {}.", quoted_action_label(&op)))?;
    build_scheduled_reply(eth, dep, &roles, &op, &prepared.summary, tl_action, &tl_params)
}

// ── Pending / historical scheduled timelock actions (`admin_eth_pending`) ──

/// `ActionScheduled(bytes32 indexed id, uint8 indexed action, bytes params, uint64 eta)`
pub fn action_scheduled_topic() -> [u8; 32] {
    keccak(b"ActionScheduled(bytes32,uint8,bytes,uint64)")
}

/// `ActionExecuted(bytes32 indexed id, uint8 indexed action, bytes params, uint64 eta)`
pub fn action_executed_topic() -> [u8; 32] {
    keccak(b"ActionExecuted(bytes32,uint8,bytes,uint64)")
}

/// `ActionCancelled(bytes32 indexed id, address indexed cancelledBy)`
pub fn action_cancelled_topic() -> [u8; 32] {
    keccak(b"ActionCancelled(bytes32,address)")
}

fn decode_bytes_at(body: &[u8], head_word: usize) -> Result<Vec<u8>, String> {
    let w = Words(body);
    let off = w.u64(head_word)? as usize;
    if off % 32 != 0 || off + 32 > body.len() {
        return Err("The Ethereum RPC returned a malformed vault action log (misaligned ABI bytes offset); try another RPC in Settings.".to_owned());
    }
    let len = w.u64(off / 32)? as usize;
    let start = off + 32;
    let end = start.checked_add(len).ok_or_else(|| "The Ethereum RPC returned a malformed vault action log (length overflow); try another RPC in Settings.".to_owned())?;
    if end > body.len() {
        return Err("The Ethereum RPC returned a truncated vault action log; try another RPC in Settings.".to_owned());
    }
    Ok(body[start..end].to_vec())
}

fn decode_u256_words_at(body: &[u8], head_word: usize) -> Result<Vec<[u8; 32]>, String> {
    let w = Words(body);
    let off = w.u64(head_word)? as usize;
    if off % 32 != 0 {
        return Err("misaligned ABI uint256[] offset".to_owned());
    }
    let at = off / 32;
    let len = w.u64(at)? as usize;
    if len > 256 {
        return Err("ABI uint256[] too long".to_owned());
    }
    (0..len).map(|i| w.word(at + 1 + i)).collect()
}

fn token_label_and_decimals(
    eth: &dyn EthSource,
    vault: &[u8; 20],
    dep: &Deployment,
    cache: &mut HashMap<[u8; 20], Option<u8>>,
    addr: &[u8; 20],
) -> (String, Option<u8>) {
    if let Some(known) = dep.tokens.iter().find(|k| &k.eth_token == addr) {
        return (known.symbol.clone(), Some(known.decimals));
    }
    if *addr == ETH_SENTINEL || *addr == ZERO_ADDRESS {
        return ("ETH".to_owned(), Some(18));
    }
    let dec = *cache.entry(*addr).or_insert_with(|| {
        eth.call(vault, &calldata("tokenConfig(address)", &[word_address(addr)]))
            .ok()
            .and_then(|raw| {
                let w = Words(&raw);
                if w.boolean(0).ok()? {
                    let d = w.u64(3).ok()?;
                    (d <= u64::from(MAX_DECIMALS)).then_some(d as u8)
                } else {
                    None
                }
            })
    });
    (checksum_address(addr), dec)
}

fn fmt_token_word(word: &[u8; 32], dec: Option<u8>, symbol: &str) -> String {
    match dec {
        Some(d) => format!("{} {symbol}", format_u256_amount(word, d)),
        None => format!("{} raw units ({symbol})", eth::u256_dec(word)),
    }
}

/// Decodes a timelock action's `params` into plain human-readable words.
pub fn decode_action_params_words(
    eth: &dyn EthSource,
    vault: &[u8; 20],
    dep: &Deployment,
    dec_cache: &mut HashMap<[u8; 20], Option<u8>>,
    action: u8,
    params: &[u8],
) -> String {
    let fallback = || {
        let name = TimelockAction::from_u8(action).map(TimelockAction::name).unwrap_or("Unknown action");
        format!("{name} (action #{action}, {} bytes of params)", params.len())
    };
    let Some(kind) = TimelockAction::from_u8(action) else {
        return fallback();
    };
    let w = Words(params);
    match kind {
        TimelockAction::Unfreeze => {
            let Ok(tok) = w.address(0) else { return fallback() };
            let Ok(deposits) = w.boolean(1) else { return fallback() };
            let Ok(releases) = w.boolean(2) else { return fallback() };
            let (sym, _) = token_label_and_decimals(eth, vault, dep, dec_cache, &tok);
            format!("Unfreeze {} for {sym}", freeze_sides_words(deposits, releases))
        }
        TimelockAction::UnfreezeAll => {
            let Ok(deposits) = w.boolean(0) else { return fallback() };
            let Ok(releases) = w.boolean(1) else { return fallback() };
            format!("Unfreeze {} for all tokens", freeze_sides_words(deposits, releases))
        }
        TimelockAction::SetFreezer => {
            let Ok(addr) = w.address(0) else { return fallback() };
            if addr == ZERO_ADDRESS {
                "Clear freezer role (0x0000000000000000000000000000000000000000)".to_owned()
            } else {
                format!("Set freezer to {}", checksum_address(&addr))
            }
        }
        TimelockAction::ProposeAdmin => {
            let Ok(addr) = w.address(0) else { return fallback() };
            if addr == ZERO_ADDRESS {
                "Clear pending admin proposal (0x0000000000000000000000000000000000000000)".to_owned()
            } else {
                format!("Propose new admin {}", checksum_address(&addr))
            }
        }
        TimelockAction::SetFeeRecipient => {
            let Ok(addr) = w.address(0) else { return fallback() };
            format!("Set fee recipient to {}", checksum_address(&addr))
        }
        TimelockAction::SetCaps => {
            let Ok(tok) = w.address(0) else { return fallback() };
            let Ok(window) = w.u64(1) else { return fallback() };
            let Ok(dep_cap) = w.word(2) else { return fallback() };
            let Ok(rel_cap) = w.word(3) else { return fallback() };
            let (sym, dec) = token_label_and_decimals(eth, vault, dep, dec_cache, &tok);
            let win = if window == 0 { "off".to_owned() } else { duration_text(window) };
            format!(
                "Set caps for {sym}: window {win}, deposit cap {}, release cap {}",
                fmt_token_word(&dep_cap, dec, &sym),
                fmt_token_word(&rel_cap, dec, &sym)
            )
        }
        TimelockAction::SetGlobalCaps => {
            let Ok(window) = w.u64(0) else { return fallback() };
            let Ok(dep_cap) = w.word(1) else { return fallback() };
            let Ok(rel_cap) = w.word(2) else { return fallback() };
            let win = if window == 0 { "off".to_owned() } else { duration_text(window) };
            format!(
                "Set global caps: window {win}, deposit cap ${}, release cap ${}",
                format_u256_amount(&dep_cap, GLOBAL_CAP_DECIMALS),
                format_u256_amount(&rel_cap, GLOBAL_CAP_DECIMALS)
            )
        }
        TimelockAction::SetCapWeight => {
            let Ok(tok) = w.address(0) else { return fallback() };
            let Ok(weight) = w.word(1) else { return fallback() };
            let (sym, _) = token_label_and_decimals(eth, vault, dep, dec_cache, &tok);
            format!("Set cap weight for {sym} to {}", eth::u256_dec(&weight))
        }
        TimelockAction::SetReleaseDelay => {
            let Ok(tok) = w.address(0) else { return fallback() };
            let Ok(delay) = w.u64(1) else { return fallback() };
            let (sym, _) = token_label_and_decimals(eth, vault, dep, dec_cache, &tok);
            let d = if delay == 0 { "0 s".to_owned() } else { duration_text(delay) };
            format!("Set release delay for {sym} to {d}")
        }
        TimelockAction::SetFees => {
            let Ok(tok) = w.address(0) else { return fallback() };
            let Ok(dfs) = decode_u256_words_at(params, 1) else { return fallback() };
            let Ok(wfs) = decode_u256_words_at(params, 2) else { return fallback() };
            let (sym, dec) = token_label_and_decimals(eth, vault, dep, dec_cache, &tok);
            let fmt_list = |xs: &[[u8; 32]]| -> String {
                xs.iter()
                    .map(|x| match dec {
                        Some(d) => format_u256_amount(x, d),
                        None => eth::u256_dec(x),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            format!("Set fees for {sym}: deposit [{}], withdraw [{}]", fmt_list(&dfs), fmt_list(&wfs))
        }
        TimelockAction::UnfreezeReclaims => "Unfreeze reclaims on the vault".to_owned(),
    }
}

enum ActionLogKind {
    Scheduled { action: u8, params: Vec<u8>, eta: u64 },
    Executed { action: u8, params: Vec<u8>, eta: u64 },
    Cancelled { cancelled_by: [u8; 20] },
}

struct ActionLog {
    id: [u8; 32],
    block: u64,
    log_index: u64,
    tx: String,
    kind: ActionLogKind,
}

fn parse_action_payload_log(log: &Value, is_executed: bool) -> Result<Option<ActionLog>, String> {
    if log["removed"].as_bool() == Some(true) {
        return Ok(None);
    }
    let topics = log["topics"].as_array().ok_or("a vault action log without topics")?;
    let id = util::hex32(topics.get(1).and_then(Value::as_str).ok_or("an action log without its id topic")?)?;
    let action_word = util::hex32(topics.get(2).and_then(Value::as_str).ok_or("an action log without its action topic")?)?;
    let action = action_word[31];
    let data = util::hex_bytes(log["data"].as_str().unwrap_or_default())?;
    let params = decode_bytes_at(&data, 0)?;
    let eta = Words(&data).u64(1)?;
    let block = eth::quantity(&log["blockNumber"]).ok_or("an action log without a block number")?;
    let log_index = eth::quantity(&log["logIndex"]).unwrap_or(0);
    let tx = log["transactionHash"].as_str().unwrap_or_default().to_owned();
    let kind = if is_executed {
        ActionLogKind::Executed { action, params, eta }
    } else {
        ActionLogKind::Scheduled { action, params, eta }
    };
    Ok(Some(ActionLog { id, block, log_index, tx, kind }))
}

fn parse_action_cancelled_log(log: &Value) -> Result<Option<ActionLog>, String> {
    if log["removed"].as_bool() == Some(true) {
        return Ok(None);
    }
    let topics = log["topics"].as_array().ok_or("a cancel log without topics")?;
    let id = util::hex32(topics.get(1).and_then(Value::as_str).ok_or("a cancel log without its id topic")?)?;
    let by_word = util::hex32(topics.get(2).and_then(Value::as_str).ok_or("a cancel log without its cancelledBy topic")?)?;
    let cancelled_by: [u8; 20] = by_word[12..].try_into().unwrap();
    let block = eth::quantity(&log["blockNumber"]).ok_or("a cancel log without a block number")?;
    let log_index = eth::quantity(&log["logIndex"]).unwrap_or(0);
    let tx = log["transactionHash"].as_str().unwrap_or_default().to_owned();
    Ok(Some(ActionLog { id, block, log_index, tx, kind: ActionLogKind::Cancelled { cancelled_by } }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogLifecycle {
    Scheduled,
    Executed,
    Cancelled,
}

struct TrackedAction {
    id: [u8; 32],
    action: Option<u8>,
    params: Vec<u8>,
    eta: u64,
    lifecycle: LogLifecycle,
    scheduled_block: Option<u64>,
    scheduled_tx: Option<String>,
    executed_block: Option<u64>,
    executed_tx: Option<String>,
    cancelled_block: Option<u64>,
    cancelled_tx: Option<String>,
    cancelled_by: Option<[u8; 20]>,
}

/// Reads `ActionScheduled`, `ActionExecuted`, and `ActionCancelled` logs from the vault since
/// `dep.vault_create_block`, re-checks `scheduledEta(id)` for actions that look waiting or ready,
/// and returns each action with plain-language params, state, and execute/cancel steps.
pub fn pending(eth: &dyn EthSource, dep: &Deployment, span_hint: Option<u64>) -> Result<(Value, u64), String> {
    let mut hints = eth::ChainSpanHints {
        chain_default: span_hint.filter(|&s| s > 0).map(|s| s.clamp(1, eth::DEFAULT_LOG_SPAN)),
        ..Default::default()
    };
    let (val, _) = pending_with_spans(eth, dep, &mut hints)?;
    Ok((val, hints.span_for(&eth.provider_key())))
}

/// [`pending`], tracking `eth_getLogs` span limits per provider so a fallback provider's limit
/// never poisons the primary provider or `span_by_chain`.
pub fn pending_with_spans(
    eth: &dyn EthSource,
    dep: &Deployment,
    hints: &mut eth::ChainSpanHints,
) -> Result<(Value, Vec<(String, u64)>), String> {
    let latest = eth.block("latest")?;
    let roles = read_vault_roles(eth, &dep.vault)?;
    let from_block = dep.vault_create_block;
    if roles.admin_delay_s.is_none() {
        // An older vault (before the timelock): `adminDelay()` reverts, nothing can be scheduled,
        // and scanning its whole log history for timelock events would only cost time.
        return Ok((
            json!({
                "vault": checksum_address(&dep.vault),
                "chain_id": dep.chain_id,
                "from_block": from_block,
                "latest_block": latest.number,
                "now": latest.timestamp,
                "timelock": false,
                "admin_delay_s": Value::Null,
                "grace_period_s": GRACE_PERIOD_S,
                "admin": checksum_address(&roles.admin),
                "freezer": checksum_address(&roles.freezer),
                "counts": { "waiting": 0, "ready": 0, "expired": 0, "executed": 0, "cancelled": 0 },
                "actions": [],
                "note": "This vault has no timelock (it predates it): its admin changes take effect at once, so nothing is ever scheduled here.",
            }),
            Vec::new(),
        ));
    }
    let mut learned: HashMap<String, u64> = HashMap::new();
    let mut merge = |items: Vec<(String, u64)>| {
        for (owner, span) in items {
            learned
                .entry(owner)
                .and_modify(|s| *s = (*s).min(span))
                .or_insert(span);
        }
    };
    let (sched_logs, l1) = eth::read_logs_range_with_spans(eth, &dep.vault, &action_scheduled_topic(), from_block, latest.number, hints)?;
    merge(l1);
    let (exec_logs, l2) = eth::read_logs_range_with_spans(eth, &dep.vault, &action_executed_topic(), from_block, latest.number, hints)?;
    merge(l2);
    let (cancel_logs, l3) = eth::read_logs_range_with_spans(eth, &dep.vault, &action_cancelled_topic(), from_block, latest.number, hints)?;
    merge(l3);

    let mut all_logs = Vec::with_capacity(sched_logs.len() + exec_logs.len() + cancel_logs.len());
    for l in &sched_logs {
        if let Some(parsed) = parse_action_payload_log(l, false)? {
            all_logs.push(parsed);
        }
    }
    for l in &exec_logs {
        if let Some(parsed) = parse_action_payload_log(l, true)? {
            all_logs.push(parsed);
        }
    }
    for l in &cancel_logs {
        if let Some(parsed) = parse_action_cancelled_log(l)? {
            all_logs.push(parsed);
        }
    }
    all_logs.sort_by_key(|e| (e.block, e.log_index));

    let mut by_id: HashMap<[u8; 32], TrackedAction> = HashMap::new();
    for ev in all_logs {
        let entry = by_id.entry(ev.id).or_insert_with(|| TrackedAction {
            id: ev.id,
            action: None,
            params: Vec::new(),
            eta: 0,
            lifecycle: LogLifecycle::Scheduled,
            scheduled_block: None,
            scheduled_tx: None,
            executed_block: None,
            executed_tx: None,
            cancelled_block: None,
            cancelled_tx: None,
            cancelled_by: None,
        });
        match ev.kind {
            ActionLogKind::Scheduled { action, params, eta } => {
                entry.action = Some(action);
                entry.params = params;
                entry.eta = eta;
                entry.lifecycle = LogLifecycle::Scheduled;
                entry.scheduled_block = Some(ev.block);
                entry.scheduled_tx = Some(ev.tx);
                entry.executed_block = None;
                entry.executed_tx = None;
                entry.cancelled_block = None;
                entry.cancelled_tx = None;
                entry.cancelled_by = None;
            }
            ActionLogKind::Executed { action, params, eta } => {
                if entry.action.is_none() {
                    entry.action = Some(action);
                    entry.params = params;
                }
                if entry.eta == 0 {
                    entry.eta = eta;
                }
                entry.lifecycle = LogLifecycle::Executed;
                entry.executed_block = Some(ev.block);
                entry.executed_tx = Some(ev.tx);
            }
            ActionLogKind::Cancelled { cancelled_by } => {
                entry.lifecycle = LogLifecycle::Cancelled;
                entry.cancelled_block = Some(ev.block);
                entry.cancelled_tx = Some(ev.tx);
                entry.cancelled_by = Some(cancelled_by);
            }
        }
    }

    let now_s = latest.timestamp;
    let mut items: Vec<TrackedAction> = by_id.into_values().collect();
    // Re-check `scheduledEta(id)` on-chain for every item that logs suggest is waiting or ready.
    let recheck_indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.lifecycle == LogLifecycle::Scheduled && now_s <= item.eta.saturating_add(GRACE_PERIOD_S))
        .map(|(i, _)| i)
        .collect();

    let mut on_chain_etas: HashMap<usize, u64> = HashMap::new();
    if !recheck_indices.is_empty() {
        let calls: Vec<Vec<u8>> = recheck_indices
            .iter()
            .map(|&idx| calldata("scheduledEta(bytes32)", &[items[idx].id]))
            .collect();
        let answers = eth.calls(&dep.vault, &calls)?;
        for (pos, &idx) in recheck_indices.iter().enumerate() {
            let raw = answers
                .get(pos)
                .ok_or("missing scheduledEta answer")?
                .as_deref()
                .map_err(|e| format!("the vault's scheduledEta(bytes32): {e}"))?;
            let eta = Words(raw).u64(0)?;
            on_chain_etas.insert(idx, eta);
        }
    }

    let vault_cs = checksum_address(&dep.vault);
    let (exec_from_role, exec_from_addr, _, exec_from_text) = SenderRole::Admin.fields(&roles);
    let (cancel_from_role, cancel_from_addr, cancel_from_alt_addr, cancel_from_text) = SenderRole::FreezerOrAdmin.fields(&roles);
    let mut dec_cache: HashMap<[u8; 20], Option<u8>> = HashMap::new();

    let mut counts = (0u64, 0u64, 0u64, 0u64, 0u64); // waiting, ready, expired, executed, cancelled
    let mut rendered: Vec<(u8, u64, Value)> = Vec::with_capacity(items.len());

    for (idx, item) in items.drain(..).enumerate() {
        let mut eta = item.eta;
        let mut note: Option<String> = None;
        let state: &'static str = match item.lifecycle {
            LogLifecycle::Executed => "executed",
            LogLifecycle::Cancelled => "cancelled",
            LogLifecycle::Scheduled => {
                if let Some(&live_eta) = on_chain_etas.get(&idx) {
                    if live_eta == 0 {
                        note = Some("No longer scheduled on-chain (scheduledEta is 0; already executed, cancelled, or cleared).".to_owned());
                        "cancelled"
                    } else {
                        eta = live_eta;
                        if now_s < eta {
                            "waiting"
                        } else if now_s <= eta.saturating_add(GRACE_PERIOD_S) {
                            "ready"
                        } else {
                            "expired"
                        }
                    }
                } else {
                    "expired"
                }
            }
        };

        match state {
            "waiting" => counts.0 += 1,
            "ready" => counts.1 += 1,
            "expired" => counts.2 += 1,
            "executed" => counts.3 += 1,
            "cancelled" => counts.4 += 1,
            _ => {}
        }

        let action_name = item
            .action
            .and_then(TimelockAction::from_u8)
            .map(TimelockAction::name)
            .unwrap_or("Unknown action");
        let params_text = match item.action {
            Some(a) => decode_action_params_words(eth, &dep.vault, dep, &mut dec_cache, a, &item.params),
            None => format!("Scheduled action {}", hex0x(&item.id)),
        };

        if note.is_none()
            && matches!(state, "waiting" | "ready")
            && matches!(
                item.action.and_then(TimelockAction::from_u8),
                Some(TimelockAction::Unfreeze | TimelockAction::UnfreezeAll | TimelockAction::UnfreezeReclaims)
            )
        {
            note = Some("An unfreeze scheduled before the latest freeze reverts at execute; schedule a new unfreeze if a freeze happened afterward.".to_owned());
        }

        let expires_at = eta.saturating_add(GRACE_PERIOD_S);
        let (remaining_s, remaining_text) = if state == "waiting" {
            let rem = eta.saturating_sub(now_s);
            (Some(rem), Some(duration_text(rem)))
        } else {
            (None, None)
        };
        let (expires_in_s, expires_in_text) = if state == "ready" {
            let left = expires_at.saturating_sub(now_s);
            (Some(left), Some(duration_text(left)))
        } else {
            (None, None)
        };

        let execute_step = if state == "ready" {
            item.action.map(|a| {
                json!({
                    "step": "execute",
                    "to": vault_cs,
                    "value": "0",
                    "data": hex0x(&encode_execute(a, &item.params)),
                    "text": format!("Execute: {params_text}"),
                })
            })
        } else {
            None
        };

        let cancel_step = if matches!(state, "waiting" | "ready") {
            Some(json!({
                "step": "cancel",
                "to": vault_cs,
                "value": "0",
                "data": hex0x(&encode_cancel(&item.id)),
                "text": format!("Cancel: {params_text}"),
            }))
        } else {
            None
        };

        let sort_bucket: u8 = match state {
            "ready" => 0,
            "waiting" => 1,
            "expired" => 2,
            "executed" => 3,
            "cancelled" => 4,
            _ => 5,
        };
        // Ready and waiting: soonest ETA first; historical items: newest first (inverted key).
        let sort_key: u64 = if sort_bucket <= 1 {
            eta
        } else {
            u64::MAX.saturating_sub(item.scheduled_block.or(item.executed_block).or(item.cancelled_block).unwrap_or(0))
        };

        rendered.push((
            sort_bucket,
            sort_key,
            json!({
                "id": hex0x(&item.id),
                "action": item.action,
                "action_name": action_name,
                "params": hex0x(&item.params),
                "params_text": params_text,
                "eta": eta,
                "expires_at": expires_at,
                "state": state,
                "remaining_s": remaining_s,
                "remaining_text": remaining_text,
                "expires_in_s": expires_in_s,
                "expires_in_text": expires_in_text,
                "scheduled_block": item.scheduled_block,
                "scheduled_tx": item.scheduled_tx,
                "executed_block": item.executed_block,
                "executed_tx": item.executed_tx,
                "cancelled_block": item.cancelled_block,
                "cancelled_tx": item.cancelled_tx,
                "cancelled_by": item.cancelled_by.as_ref().map(checksum_address),
                "execute_from": exec_from_role,
                "execute_from_address": exec_from_addr,
                "execute_from_text": exec_from_text,
                "execute_step": execute_step,
                "cancel_from": cancel_from_role,
                "cancel_from_address": cancel_from_addr,
                "cancel_from_alt_address": cancel_from_alt_addr,
                "cancel_from_text": cancel_from_text,
                "cancel_step": cancel_step,
                "note": note,
            }),
        ));
    }

    rendered.sort_by_key(|(bucket, key, _)| (*bucket, *key));
    let actions: Vec<Value> = rendered.into_iter().map(|(_, _, v)| v).collect();

    Ok((
        json!({
            "vault": vault_cs,
            "chain_id": dep.chain_id,
            "from_block": from_block,
            "latest_block": latest.number,
            "now": now_s,
            "timelock": true,
            "admin_delay_s": roles.admin_delay_s,
            "grace_period_s": GRACE_PERIOD_S,
            "admin": checksum_address(&roles.admin),
            "freezer": checksum_address(&roles.freezer),
            "counts": {
                "waiting": counts.0,
                "ready": counts.1,
                "expired": counts.2,
                "executed": counts.3,
                "cancelled": counts.4,
            },
            "actions": actions,
        }),
        learned.into_iter().collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use std::cell::RefCell;

    const ADMIN: [u8; 20] = [0x11; 20];
    const FREEZER: [u8; 20] = [0x22; 20];
    const RECIPIENT: [u8; 20] = [0x33; 20];
    const PENDING: [u8; 20] = [0x44; 20];

    struct MockVault {
        admin: [u8; 20],
        pending_admin: [u8; 20],
        freezer: [u8; 20],
        fee_recipient: [u8; 20],
        admin_delay_s: u64,
        /// `Some(error)`: `adminDelay()` fails with that text.
        no_timelock: Option<&'static str>,
        latest_block: u64,
        latest_ts: u64,
        calls_seen: RefCell<Vec<(Option<[u8; 20]>, Vec<u8>)>>,
        /// Custom handler: given `(from, data)` -> `Some(Result<Vec<u8>, String>)` to override default `Ok(vec![])`.
        handler: Box<dyn Fn(Option<[u8; 20]>, &[u8]) -> Option<Result<Vec<u8>, String>> + Send>,
        logs_handler: Option<Box<dyn Fn(&[u8; 32], u64, u64) -> Result<Vec<Value>, String> + Send>>,
    }

    impl MockVault {
        fn new(handler: impl Fn(Option<[u8; 20]>, &[u8]) -> Option<Result<Vec<u8>, String>> + Send + 'static) -> Self {
            MockVault {
                admin: ADMIN,
                pending_admin: ZERO_ADDRESS,
                freezer: FREEZER,
                fee_recipient: RECIPIENT,
                admin_delay_s: 3600,
                no_timelock: None,
                latest_block: 12_150_000,
                latest_ts: 1_800_000_000,
                calls_seen: RefCell::new(Vec::new()),
                handler: Box::new(handler),
                logs_handler: None,
            }
        }

        fn handle_call(&self, from: Option<[u8; 20]>, data: &[u8]) -> Result<Vec<u8>, String> {
            self.calls_seen.borrow_mut().push((from, data.to_vec()));
            if data == calldata("admin()", &[]) {
                return Ok(word_address(&self.admin).to_vec());
            }
            if data == calldata("pendingAdmin()", &[]) {
                return Ok(word_address(&self.pending_admin).to_vec());
            }
            if data == calldata("freezer()", &[]) {
                return Ok(word_address(&self.freezer).to_vec());
            }
            if data == calldata("feeRecipient()", &[]) {
                return Ok(word_address(&self.fee_recipient).to_vec());
            }
            if data == calldata("adminDelay()", &[]) {
                if let Some(said) = self.no_timelock {
                    return Err(said.to_owned());
                }
                return Ok(word_u64(self.admin_delay_s).to_vec());
            }
            if let Some(res) = (self.handler)(from, data) {
                return res;
            }
            Ok(vec![0u8; 32])
        }
    }

    impl EthSource for MockVault {
        fn describe(&self) -> String {
            "mock-vault".to_owned()
        }
        fn call(&self, _to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            self.handle_call(None, data)
        }
        fn call_from(&self, from: &[u8; 20], _to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            self.handle_call(Some(*from), data)
        }
        fn block(&self, _tag: &str) -> Result<eth::BlockInfo, String> {
            Ok(eth::BlockInfo { number: self.latest_block, hash: hex0x(&[0xaa; 32]), timestamp: self.latest_ts })
        }
        fn block_by_hash(&self, _hash: &str) -> Result<Option<eth::BlockInfo>, String> {
            Ok(None)
        }
        fn logs(&self, _: &[u8; 20], topic0: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
            if let Some(h) = &self.logs_handler {
                h(topic0, from, to)
            } else {
                Ok(Vec::new())
            }
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> {
            Ok(100)
        }
        fn chain_id(&self) -> Result<u64, String> {
            Ok(11_155_111)
        }
    }

    fn revert_err(sig: &str) -> String {
        format!("https://mock refused eth_call: execution reverted: {}", hex0x(&selector(sig)))
    }

    #[test]
    fn validates_inputs_before_any_rpc_read() {
        let dep = config::sepolia_demo_v2();
        let mock = MockVault::new(|_, _| panic!("should not be called when input is invalid"));

        // Bad address / bad EIP-55 checksum
        assert!(plan(&mock, &dep, &json!({ "op": "set_freezer", "freezer": "not-an-address" })).is_err());
        assert!(plan(&mock, &dep, &json!({ "op": "set_freezer", "freezer": "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAeD" })).unwrap_err().contains("checksum"));
        // Zero fee recipient refused upfront
        assert!(plan(&mock, &dep, &json!({ "op": "set_fee_recipient", "recipient": "0x0000000000000000000000000000000000000000" })).unwrap_err().contains("zero address"));
        // Mismatched / empty denomination and fee lists
        assert!(plan(&mock, &dep, &json!({
            "op": "register_token", "token": "ETH", "decimals": 18,
            "denoms": ["0.01", "0.1"], "deposit_fees": ["0"], "withdraw_fees": ["0", "0"], "release_delay": 3600
        })).unwrap_err().contains("same length"));
        assert!(plan(&mock, &dep, &json!({
            "op": "set_fees", "token": "dUSDC", "deposit_fees": [], "withdraw_fees": []
        })).unwrap_err().contains("empty"));
        assert!(plan(&mock, &dep, &json!({
            "op": "set_fees", "token": "dUSDC", "deposit_fees": ["0.1"], "withdraw_fees": ["0.1", "0.2"]
        })).unwrap_err().contains("same length"));
        // Too many decimals / zero denom / uint256 overflow
        assert!(plan(&mock, &dep, &json!({
            "op": "add_denomination", "token": "dUSDC", "denom": "0", "deposit_fee": "0", "withdraw_fee": "0"
        })).unwrap_err().contains("greater than zero"));
        assert!(plan(&mock, &dep, &json!({
            "op": "add_denomination", "token": "dUSDC", "denom": "1.1234567", "deposit_fee": "0", "withdraw_fee": "0"
        })).unwrap_err().contains("6 decimal"));
        let huge = format!("1{}", "0".repeat(80));
        assert!(plan(&mock, &dep, &json!({
            "op": "set_caps", "token": "dUSDC", "window": 86400, "deposit_cap": huge, "release_cap": "100"
        })).unwrap_err().contains("uint256"));
        // Neither deposits nor releases chosen for freeze/unfreeze
        assert!(plan(&mock, &dep, &json!({ "op": "freeze", "token": "dUSDC" })).unwrap_err().contains("deposits, releases"));
        assert!(plan(&mock, &dep, &json!({ "op": "unfreeze_all", "deposits": false, "releases": false })).is_err());
        // Bad cancel id
        assert!(plan(&mock, &dep, &json!({ "op": "cancel", "id": "0x1234" })).unwrap_err().contains("32-byte"));
        // Zero RPC calls were made for any of the above!
        assert!(mock.calls_seen.borrow().is_empty(), "no RPC read before validation passes");
    }

    #[test]
    fn abi_encodings_match_solidity_layout_including_nested_relay_menu_and_action_id() {
        // ETH sentinel checksum matches the spec spelling.
        assert_eq!(checksum_address(&ETH_SENTINEL), "0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");

        // setRelayFeeMenu(address,uint256[][]) with [[10, 20], [30]]
        let token = [0xab; 20];
        let menus = vec![vec![word_u64(10), word_u64(20)], vec![word_u64(30)]];
        let cd = encode_set_relay_menu(&token, &menus);
        assert_eq!(&cd[..4], &selector("setRelayFeeMenu(address,uint256[][])"));
        let body = &cd[4..];
        assert_eq!(body.len(), 320);
        let w = Words(body);
        assert_eq!(w.address(0).unwrap(), token);
        assert_eq!(w.u64(1).unwrap(), 64); // offset to menus
        assert_eq!(w.u64(2).unwrap(), 2); // menus.len()
        // Inner tuple starts at word 3 (byte 96): offsets relative to byte 96 are 64 and 160.
        assert_eq!(w.u64(3).unwrap(), 64);
        assert_eq!(w.u64(4).unwrap(), 160);
        assert_eq!(w.u64(5).unwrap(), 2);
        assert_eq!(w.u64(6).unwrap(), 10);
        assert_eq!(w.u64(7).unwrap(), 20);
        assert_eq!(w.u64(8).unwrap(), 1);
        assert_eq!(w.u64(9).unwrap(), 30);

        // actionId(action, params) == keccak256(abi.encode(action, params))
        let params = encode_address_param(&FREEZER);
        let id = action_id(TimelockAction::SetFreezer as u8, &params);
        let sched = encode_schedule(TimelockAction::SetFreezer as u8, &params);
        assert_eq!(&sched[..4], &selector("schedule(uint8,bytes)"));
        assert_eq!(keccak(&sched[4..]), id);
    }

    #[test]
    fn conditional_op_switches_from_instant_to_scheduled_on_timelock_required_and_decodes_reverts() {
        let dep = config::sepolia_demo_v2();

        // 1) Lowering cap -> instant
        let mock_instant = MockVault::new(|from, data| {
            assert_eq!(from, Some(ADMIN));
            assert_eq!(&data[..4], &selector("setCaps(address,uint64,uint256,uint256)"));
            Some(Ok(vec![]))
        });
        let r = plan(&mock_instant, &dep, &json!({
            "op": "set_caps", "token": "dUSDC", "window": 86400, "deposit_cap": "25,000", "release_cap": "25,000"
        })).unwrap();
        assert_eq!(r["kind"], "instant");
        assert_eq!(r["from"], "admin");
        assert_eq!(r["from_address"], checksum_address(&ADMIN));
        assert_eq!(r["steps"].as_array().unwrap().len(), 1);
        assert_eq!(r["steps"][0]["value"], "0");
        assert_eq!(r["steps"][0]["to"], checksum_address(&dep.vault));

        // 2) Raising cap -> vault reverts TimelockRequired() -> switches to schedule(5, params)
        let mock_tl = MockVault::new(|from, data| {
            assert_eq!(from, Some(ADMIN));
            if &data[..4] == &selector("setCaps(address,uint64,uint256,uint256)") {
                return Some(Err(revert_err("TimelockRequired()")));
            }
            if &data[..4] == &selector("schedule(uint8,bytes)") {
                return Some(Ok(vec![0u8; 32]));
            }
            None
        });
        let r = plan(&mock_tl, &dep, &json!({
            "op": "set_caps", "token": "dUSDC", "window": 86400, "deposit_cap": "100,000", "release_cap": "50,000"
        })).unwrap();
        assert_eq!(r["kind"], "scheduled");
        assert_eq!(r["from"], "admin");
        assert_eq!(r["action"], 5);
        assert_eq!(r["action_name"], "Token caps");
        assert_eq!(r["eta"], 1_800_003_600);
        assert_eq!(r["expires_at"], 1_800_003_600 + GRACE_PERIOD_S);
        assert!(r["action_id"].as_str().unwrap().starts_with("0x"));
        assert_eq!(r["steps"][0]["step"], "schedule");
        assert_eq!(r["execute_step"]["step"], "execute");
        let exec_bytes = util::hex_bytes(r["execute_step"]["data"].as_str().unwrap()).unwrap();
        assert_eq!(&exec_bytes[..4], &selector("execute(uint8,bytes)"));
        assert_eq!(hex0x(&keccak(&exec_bytes[4..])), r["action_id"].as_str().unwrap());

        // 3) Known custom error reverts decode cleanly with actionable text.
        for (err_sig, expect_name) in [
            ("NotRegistered()", "NotRegistered"),
            ("AlreadyRegistered()", "AlreadyRegistered"),
            ("BadDecimals()", "BadDecimals"),
            ("DelayTooShort()", "DelayTooShort"),
            ("ZeroAddress()", "ZeroAddress"),
        ] {
            let err_msg = revert_err(err_sig);
            let m = MockVault::new(move |_, _| Some(Err(err_msg.clone())));
            let e = plan(&m, &dep, &json!({ "op": "set_release_delay", "token": "dUSDC", "delay": 10 })).unwrap_err();
            assert!(e.contains(expect_name), "expected {expect_name} in: {e}");
        }
    }

    #[test]
    fn all_twenty_one_ops_build_valid_plans_with_correct_roles() {
        let dep = config::sepolia_demo_v2();
        let mut mock = MockVault::new(|_, _| Some(Ok(vec![0u8; 32])));
        mock.pending_admin = PENDING;

        let cases: Vec<(Value, &str, &str)> = vec![
            (json!({"op":"register_token","token":"ETH","decimals":18,"denoms":["0.01","0.1"],"deposit_fees":["0","0"],"withdraw_fees":["0","0"],"release_delay":3600}), "instant", "admin"),
            (json!({"op":"deregister_token","token":"dUSDC"}), "instant", "admin"),
            (json!({"op":"add_denomination","token":"dUSDC","denom":"500","deposit_fee":"0.5","withdraw_fee":"0.5"}), "instant", "admin"),
            (json!({"op":"set_fees","token":"dUSDC","deposit_fees":["0","0","0"],"withdraw_fees":["0","0","0"]}), "instant", "admin"),
            (json!({"op":"set_relay_menu","token":"dUSDC","menus":[["0.5","1"],["5","10"],["50","100"]]}), "instant", "admin"),
            (json!({"op":"set_caps","token":"dUSDC","window":86400,"deposit_cap":"50000","release_cap":"50000"}), "instant", "admin"),
            (json!({"op":"set_global_caps","window":86400,"deposit_cap":"100000","release_cap":"100000"}), "instant", "admin"),
            (json!({"op":"set_cap_weight","token":"dUSDC","weight":"1000000000000000000"}), "instant", "admin"),
            (json!({"op":"set_release_delay","token":"dUSDC","delay":86400}), "instant", "admin"),
            (json!({"op":"freeze","token":"dUSDC","deposits":true,"releases":false}), "instant", "freezer or admin"),
            (json!({"op":"freeze_all","deposits":true,"releases":true}), "instant", "freezer or admin"),
            (json!({"op":"freeze_reclaims"}), "instant", "freezer or admin"),
            (json!({"op":"unfreeze","token":"dUSDC","deposits":true,"releases":false}), "scheduled", "admin"),
            (json!({"op":"unfreeze_all","deposits":true,"releases":true}), "scheduled", "admin"),
            (json!({"op":"unfreeze_reclaims"}), "scheduled", "admin"),
            (json!({"op":"set_freezer","freezer":checksum_address(&FREEZER)}), "scheduled", "admin"),
            (json!({"op":"propose_admin","admin":checksum_address(&PENDING)}), "scheduled", "admin"),
            (json!({"op":"accept_admin"}), "instant", "pending_admin"),
            (json!({"op":"set_fee_recipient","recipient":checksum_address(&RECIPIENT)}), "scheduled", "admin"),
            (json!({"op":"withdraw_fees","token":"dUSDC"}), "instant", "anyone"),
            (json!({"op":"cancel","id":hex0x(&[0x55; 32])}), "instant", "freezer or admin"),
        ];
        assert_eq!(cases.len(), 21);
        for (input, expect_kind, expect_from) in cases {
            let op_name = input["op"].as_str().unwrap().to_owned();
            let res = plan(&mock, &dep, &input).unwrap_or_else(|e| panic!("{op_name} failed: {e}"));
            assert_eq!(res["op"], op_name);
            assert_eq!(res["kind"], expect_kind, "{op_name}");
            assert_eq!(res["from"], expect_from, "{op_name}");
            assert!(!res["steps"].as_array().unwrap().is_empty(), "{op_name}");
            assert!(res["steps"][0]["data"].as_str().unwrap().starts_with("0x"), "{op_name}");
            if expect_kind == "scheduled" {
                assert!(res["execute_step"]["data"].as_str().unwrap().starts_with("0x"), "{op_name}");
                assert!(res["eta"].as_u64().unwrap() == 1_800_003_600, "{op_name}");
            }
        }

        // accept_admin refuses cleanly when no pending admin exists.
        mock.pending_admin = ZERO_ADDRESS;
        assert!(plan(&mock, &dep, &json!({"op":"accept_admin"})).unwrap_err().contains("No admin transfer is pending"));
    }

    #[test]
    fn register_token_abi_and_all_five_conditional_ops_handle_timelock_and_error_strings() {
        let dep = config::sepolia_demo_v2();

        // Verify registerToken ABI layout for ETH sentinel with 2 denoms.
        let cd = encode_register_token(
            &ETH_SENTINEL,
            18,
            &[parse_u256_amount("0.01", 18, "d").unwrap(), parse_u256_amount("0.1", 18, "d").unwrap()],
            &[word_u64(0), word_u64(0)],
            &[word_u64(0), word_u64(0)],
            86_400,
        );
        assert_eq!(&cd[..4], &selector("registerToken(address,uint8,uint256[],uint256[],uint256[],uint64)"));
        let w = Words(&cd[4..]);
        assert_eq!(w.address(0).unwrap(), ETH_SENTINEL);
        assert_eq!(w.u64(1).unwrap(), 18);
        assert_eq!(w.u64(2).unwrap(), 192);
        assert_eq!(w.u64(3).unwrap(), 192 + 96);
        assert_eq!(w.u64(4).unwrap(), 192 + 192);
        assert_eq!(w.u64(5).unwrap(), 86_400);
        assert_eq!(w.dec_array(2).unwrap(), vec!["10000000000000000", "100000000000000000"]);

        // All 5 conditional ops switch to scheduled when the vault reverts TimelockRequired().
        let tl_mock = MockVault::new(|from, data| {
            assert_eq!(from, Some(ADMIN));
            if &data[..4] == &selector("schedule(uint8,bytes)") {
                return Some(Ok(vec![0u8; 32]));
            }
            Some(Err(revert_err("TimelockRequired()")))
        });
        for (input, expect_action, expect_name) in [
            (json!({"op":"set_fees","token":"dUSDC","deposit_fees":["1","10","100"],"withdraw_fees":["0","0","0"]}), 9u64, "Fees"),
            (json!({"op":"set_caps","token":"dUSDC","window":86400,"deposit_cap":"100000","release_cap":"100000"}), 5, "Token caps"),
            (json!({"op":"set_global_caps","window":86400,"deposit_cap":"200000","release_cap":"200000"}), 6, "Global caps"),
            (json!({"op":"set_cap_weight","token":"dUSDC","usd_per_token":"0.5"}), 7, "Cap weight"),
            (json!({"op":"set_release_delay","token":"dUSDC","delay":3600}), 8, "Release delay"),
        ] {
            let res = plan(&tl_mock, &dep, &input).unwrap();
            assert_eq!(res["kind"], "scheduled");
            assert_eq!(res["action"], expect_action);
            assert_eq!(res["action_name"], expect_name);
        }

        // Error(string) revert decoding
        let mut err_data = vec![0x08, 0xc3, 0x79, 0xa0];
        err_data.extend_from_slice(&word_u64(32));
        err_data.extend_from_slice(&encode_bytes(b"cap too high"));
        let decoded = decode_revert(&format!("https://mock refused eth_call: execution reverted: {}", hex0x(&err_data)));
        assert_eq!(decoded, RevertKind::ErrorString("cap too high".to_owned()));
    }

    #[test]
    fn bridge_admin_eth_plan_forwards_from_through_module_interface() {
        let root = std::env::temp_dir().join(format!("lez-bridge-admin-plan-{}-{}", std::process::id(), util::now_ms()));
        let seen_from = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Option<[u8; 20]>>::new()));
        let sf = seen_from.clone();
        let mock = MockVault::new(move |from, _data| {
            sf.lock().unwrap().push(from);
            Some(Ok(vec![0u8; 32]))
        });
        let mut b = crate::Bridge {
            data: root.clone(),
            cfg: config::Config::default(),
            fixtures: None,
            registry_cache: None,
            eth_override: Some(Box::new(mock)),
            relayed: Default::default(),
        };
        let raw = crate::LezBridgeModule::admin_eth_plan(
            &mut b,
            json!({"op": "freeze_reclaims"}).to_string(),
        );
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["success"], true, "{v}");
        assert_eq!(v["value"]["kind"], "instant");
        assert_eq!(v["value"]["from"], "freezer or admin");
        assert!(seen_from.lock().unwrap().contains(&Some(FREEZER)));
        let _ = std::fs::remove_dir_all(root);
    }

    fn encode_action_event_data(params: &[u8], eta: u64) -> String {
        let mut out = Vec::new();
        out.extend_from_slice(&word_u64(64));
        out.extend_from_slice(&word_u64(eta));
        out.extend_from_slice(&encode_bytes(params));
        hex0x(&out)
    }

    fn mk_scheduled_log(action: TimelockAction, params: &[u8], eta: u64, block: u64, log_index: u64, tx: &str) -> ([u8; 32], Value) {
        let id = action_id(action as u8, params);
        let log = json!({
            "topics": [hex0x(&action_scheduled_topic()), hex0x(&id), hex0x(&word_u8(action as u8))],
            "data": encode_action_event_data(params, eta),
            "blockNumber": format!("0x{block:x}"),
            "logIndex": format!("0x{log_index:x}"),
            "transactionHash": tx,
        });
        (id, log)
    }

    fn mk_executed_log(action: TimelockAction, params: &[u8], eta: u64, block: u64, log_index: u64, tx: &str) -> Value {
        let id = action_id(action as u8, params);
        json!({
            "topics": [hex0x(&action_executed_topic()), hex0x(&id), hex0x(&word_u8(action as u8))],
            "data": encode_action_event_data(params, eta),
            "blockNumber": format!("0x{block:x}"),
            "logIndex": format!("0x{log_index:x}"),
            "transactionHash": tx,
        })
    }

    fn mk_cancelled_log(id: &[u8; 32], by: &[u8; 20], block: u64, log_index: u64, tx: &str) -> Value {
        json!({
            "topics": [hex0x(&action_cancelled_topic()), hex0x(id), hex0x(&word_address(by))],
            "data": "0x",
            "blockNumber": format!("0x{block:x}"),
            "logIndex": format!("0x{log_index:x}"),
            "transactionHash": tx,
        })
    }

    #[test]
    fn pending_on_a_vault_without_timelock_answers_at_once_without_log_reads() {
        let dep = config::sepolia_demo_v2();
        let mut mock = MockVault::new(|_, _| None);
        mock.no_timelock = Some("https://mock refused eth_call: execution reverted");
        mock.logs_handler = Some(Box::new(|_, _, _| panic!("no log reads on a vault without a timelock")));
        let (res, span) = pending(&mock, &dep, Some(1400)).unwrap();
        assert_eq!(span, 1400, "the learned span is kept");
        assert_eq!(res["timelock"], json!(false));
        assert_eq!(res["actions"].as_array().unwrap().len(), 0);
        assert_eq!(res["counts"]["waiting"], json!(0));
        assert!(res["note"].as_str().unwrap().contains("no timelock"));
        let (_, span) = pending(&mock, &dep, None).unwrap();
        assert_eq!(span, eth::DEFAULT_LOG_SPAN, "never hands back a zero span");
    }

    #[test]
    fn pending_treats_only_a_revert_of_admin_delay_as_no_timelock() {
        let dep = config::sepolia_demo_v2();
        for said in [
            "https://mock did not answer in time",
            "https://mock refused eth_call (HTTP 429): rate limit",
            "https://mock refused eth_call: execution reverted, connection reset",
            "missing",
        ] {
            let mut mock = MockVault::new(|_, _| None);
            mock.no_timelock = Some(said);
            mock.logs_handler = Some(Box::new(|_, _, _| Ok(Vec::new())));
            let err = pending(&mock, &dep, None).unwrap_err();
            assert!(err.contains("adminDelay()"), "{said}: {err}");
            assert!(plan(&mock, &dep, &json!({ "op": "set_freezer", "freezer": checksum_address(&FREEZER) })).is_err(), "{said}");
        }
        assert!(is_revert("https://x refused eth_call: execution reverted: 0x"));
        assert!(!is_revert("https://x did not answer in time"));
    }

    #[test]
    fn plan_on_a_vault_without_timelock_sends_timelock_only_actions_directly() {
        let dep = config::sepolia_demo_v2();
        let set_freezer = selector("setFreezer(address)");
        let sched = selector("schedule(uint8,bytes)");
        let mut mock = MockVault::new(move |from, data| {
            assert_ne!(&data[..4], &sched, "an older vault has no schedule()");
            if data[..4] == set_freezer {
                assert_eq!(from, Some(ADMIN), "simulated from the admin");
                return Some(Ok(Vec::new()));
            }
            None
        });
        mock.no_timelock = Some("https://mock refused eth_call: execution reverted");
        let res = plan(&mock, &dep, &json!({ "op": "set_freezer", "freezer": checksum_address(&RECIPIENT) })).unwrap();
        assert_eq!(res["kind"], json!("instant"), "{res}");
        let data = util::hex_bytes(res["steps"][0]["data"].as_str().unwrap()).unwrap();
        assert_eq!(&data[..4], &set_freezer);
        assert_eq!(&data[4..], &word_address(&RECIPIENT));

        let err = plan(&mock, &dep, &json!({ "op": "unfreeze_reclaims" })).unwrap_err();
        assert!(err.contains("predates the reclaim freeze"), "{err}");
        let err = plan(&mock, &dep, &json!({ "op": "freeze_reclaims" })).unwrap_err();
        assert!(err.contains("predates the reclaim freeze"), "{err}");
        let err = plan(&mock, &dep, &json!({ "op": "cancel", "id": format!("0x{}", "11".repeat(32)) })).unwrap_err();
        assert!(err.contains("nothing to cancel"), "{err}");

        let mut refusing = MockVault::new(move |_, data| {
            (data[..4] == set_freezer).then(|| Err("https://mock refused eth_call: execution reverted: 0x".to_owned()))
        });
        refusing.no_timelock = Some("https://mock refused eth_call: execution reverted");
        let err = plan(&refusing, &dep, &json!({ "op": "set_freezer", "freezer": checksum_address(&RECIPIENT) })).unwrap_err();
        assert!(err.contains("without giving a reason"), "{err}");
    }

    #[test]
    fn pending_lists_all_five_states_rechecks_scheduled_eta_and_builds_steps() {
        let dep = config::sepolia_demo_v2();
        let now: u64 = 1_800_010_000;
        let usdc = dep.token("dUSDC").unwrap().eth_token;

        // 1) Waiting: SetCaps (eta = now + 1800)
        let p_waiting = encode_set_caps_params(&usdc, 86_400, &parse_u256_amount("100000", 6, "d").unwrap(), &parse_u256_amount("50000", 6, "r").unwrap());
        let (id_waiting, log_waiting) = mk_scheduled_log(TimelockAction::SetCaps, &p_waiting, now + 1800, dep.vault_create_block + 100, 0, "0x1111");

        // 2) Ready: Unfreeze (eta = now - 600, within 7 days)
        let p_ready = encode_unfreeze_params(&usdc, true, false);
        let (id_ready, log_ready) = mk_scheduled_log(TimelockAction::Unfreeze, &p_ready, now - 600, dep.vault_create_block + 90, 0, "0x2222");

        // 3) Expired: SetFeeRecipient (eta = now - 8 days)
        let p_expired = encode_address_param(&RECIPIENT);
        let (id_expired, log_expired) = mk_scheduled_log(TimelockAction::SetFeeRecipient, &p_expired, now - GRACE_PERIOD_S - 3600, dep.vault_create_block + 50, 0, "0x3333");

        // 4) Executed: SetGlobalCaps
        let p_exec = encode_set_global_caps_params(86_400, &parse_u256_amount("250000", 6, "d").unwrap(), &parse_u256_amount("250000", 6, "r").unwrap());
        let (id_exec, log_exec_s) = mk_scheduled_log(TimelockAction::SetGlobalCaps, &p_exec, now - 5000, dep.vault_create_block + 20, 0, "0x4444");
        let log_exec_e = mk_executed_log(TimelockAction::SetGlobalCaps, &p_exec, now - 5000, dep.vault_create_block + 30, 0, "0x4445");

        // 5) Cancelled: SetFreezer
        let p_cancel = encode_address_param(&FREEZER);
        let (id_cancel, log_cancel_s) = mk_scheduled_log(TimelockAction::SetFreezer, &p_cancel, now + 3000, dep.vault_create_block + 40, 0, "0x5555");
        let log_cancel_c = mk_cancelled_log(&id_cancel, &FREEZER, dep.vault_create_block + 45, 0, "0x5556");

        // 6) Scheduled in logs, then on-chain scheduledEta(id) returns 0 -> no longer waiting/ready
        let p_cleared = encode_set_release_delay_params(&usdc, 3600);
        let (id_cleared, log_cleared) = mk_scheduled_log(TimelockAction::SetReleaseDelay, &p_cleared, now + 900, dep.vault_create_block + 110, 0, "0x6666");

        let checked_ids = std::sync::Arc::new(std::sync::Mutex::new(Vec::<[u8; 32]>::new()));
        let ci = checked_ids.clone();
        let sched_sel = selector("scheduledEta(bytes32)");
        let mut mock = MockVault::new(move |_, data| {
            if data.len() == 36 && data[..4] == sched_sel {
                let id: [u8; 32] = data[4..36].try_into().unwrap();
                ci.lock().unwrap().push(id);
                let eta = if id == id_waiting {
                    now + 1800
                } else if id == id_ready {
                    now - 600
                } else if id == id_cleared {
                    0
                } else {
                    0
                };
                return Some(Ok(word_u64(eta).to_vec()));
            }
            None
        });
        mock.latest_block = dep.vault_create_block + 2000;
        mock.latest_ts = now;
        let sched_logs = vec![log_waiting, log_ready, log_expired, log_exec_s, log_cancel_s, log_cleared];
        let exec_logs = vec![log_exec_e];
        let cancel_logs = vec![log_cancel_c];
        // Also simulate an RPC span limit (max 1000 blocks) to verify span shrinking.
        mock.logs_handler = Some(Box::new(move |topic0, from, to| {
            if to.saturating_sub(from) + 1 > 1000 {
                return Err("Block range too large: maximum 1000 blocks".to_owned());
            }
            let src = if *topic0 == action_scheduled_topic() {
                &sched_logs
            } else if *topic0 == action_executed_topic() {
                &exec_logs
            } else if *topic0 == action_cancelled_topic() {
                &cancel_logs
            } else {
                return Ok(Vec::new());
            };
            Ok(src
                .iter()
                .filter(|l| {
                    let b = eth::quantity(&l["blockNumber"]).unwrap();
                    b >= from && b <= to
                })
                .cloned()
                .collect())
        }));

        let (res, learned_span) = pending(&mock, &dep, None).unwrap();
        assert_eq!(learned_span, 1000);
        assert_eq!(res["counts"]["waiting"], 1);
        assert_eq!(res["counts"]["ready"], 1);
        assert_eq!(res["counts"]["expired"], 1);
        assert_eq!(res["counts"]["executed"], 1);
        assert_eq!(res["counts"]["cancelled"], 2); // 1 from ActionCancelled log + 1 cleared by scheduledEta == 0

        // scheduledEta was re-checked ONLY for waiting/ready/cleared candidates, NOT for expired/executed/cancelled.
        let rechecked = checked_ids.lock().unwrap().clone();
        assert!(rechecked.contains(&id_waiting));
        assert!(rechecked.contains(&id_ready));
        assert!(rechecked.contains(&id_cleared));
        assert!(!rechecked.contains(&id_expired));
        assert!(!rechecked.contains(&id_exec));
        assert!(!rechecked.contains(&id_cancel));

        let actions = res["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 6);
        // Sorted: ready first, then waiting.
        assert_eq!(actions[0]["state"], "ready");
        assert_eq!(actions[0]["id"], hex0x(&id_ready));
        assert_eq!(actions[0]["action_name"], "Unfreeze token");
        assert!(actions[0]["params_text"].as_str().unwrap().contains("Unfreeze deposits for dUSDC"));
        assert!(actions[0]["execute_step"]["data"].as_str().unwrap().starts_with(&hex0x(&selector("execute(uint8,bytes)"))));
        assert!(actions[0]["cancel_step"]["data"].as_str().unwrap().starts_with(&hex0x(&selector("cancel(bytes32)"))));
        assert!(actions[0]["note"].as_str().unwrap().contains("latest freeze"));

        assert_eq!(actions[1]["state"], "waiting");
        assert_eq!(actions[1]["id"], hex0x(&id_waiting));
        assert_eq!(actions[1]["remaining_s"], 1800);
        assert!(actions[1]["remaining_text"].as_str().unwrap().contains("30 min"));
        assert!(actions[1]["execute_step"].is_null());
        assert!(actions[1]["cancel_step"]["data"].as_str().unwrap().starts_with(&hex0x(&selector("cancel(bytes32)"))));
        assert!(actions[1]["params_text"].as_str().unwrap().contains("100,000 dUSDC"));

        let find = |id: &[u8; 32]| actions.iter().find(|a| a["id"] == hex0x(id)).unwrap();
        assert_eq!(find(&id_expired)["state"], "expired");
        assert!(find(&id_expired)["execute_step"].is_null());
        assert_eq!(find(&id_exec)["state"], "executed");
        assert!(find(&id_exec)["params_text"].as_str().unwrap().contains("$250,000"));
        assert_eq!(find(&id_cancel)["state"], "cancelled");
        assert_eq!(find(&id_cancel)["cancelled_by"], checksum_address(&FREEZER));
        assert_eq!(find(&id_cleared)["state"], "cancelled");
        assert!(find(&id_cleared)["execute_step"].is_null());
        assert!(find(&id_cleared)["cancel_step"].is_null());
        assert!(find(&id_cleared)["note"].as_str().unwrap().contains("scheduledEta is 0"));
    }

    #[test]
    fn pending_decodes_all_eleven_timelock_actions_and_handles_reschedule() {
        let dep = config::sepolia_demo_v2();
        let usdc = dep.token("dUSDC").unwrap().eth_token;
        let mock = MockVault::new(|_, _| Some(Ok(vec![0u8; 32])));
        let mut cache = HashMap::new();

        let samples: Vec<(TimelockAction, Vec<u8>, &str)> = vec![
            (TimelockAction::Unfreeze, encode_unfreeze_params(&usdc, true, true), "Unfreeze deposits and releases for dUSDC"),
            (TimelockAction::UnfreezeAll, encode_unfreeze_all_params(false, true), "Unfreeze releases for all tokens"),
            (TimelockAction::SetFreezer, encode_address_param(&FREEZER), "Set freezer to 0x2222"),
            (TimelockAction::ProposeAdmin, encode_address_param(&PENDING), "Propose new admin 0x4444"),
            (TimelockAction::SetFeeRecipient, encode_address_param(&RECIPIENT), "Set fee recipient to 0x3333"),
            (TimelockAction::SetCaps, encode_set_caps_params(&usdc, 3600, &parse_u256_amount("500", 6, "d").unwrap(), &parse_u256_amount("250", 6, "r").unwrap()), "500 dUSDC"),
            (TimelockAction::SetGlobalCaps, encode_set_global_caps_params(86400, &parse_u256_amount("1000", 6, "d").unwrap(), &parse_u256_amount("2000", 6, "r").unwrap()), "$1,000"),
            (TimelockAction::SetCapWeight, encode_set_cap_weight_params(&usdc, &word_u64(42)), "cap weight for dUSDC to 42"),
            (TimelockAction::SetReleaseDelay, encode_set_release_delay_params(&usdc, 7200), "release delay for dUSDC to 2 h"),
            (
                TimelockAction::SetFees,
                encode_set_fees_params(
                    &usdc,
                    &[parse_u256_amount("0.5", 6, "f").unwrap(), parse_u256_amount("1", 6, "f").unwrap()],
                    &[parse_u256_amount("0.25", 6, "f").unwrap(), parse_u256_amount("2", 6, "f").unwrap()],
                ),
                "deposit [0.5, 1], withdraw [0.25, 2]",
            ),
            (TimelockAction::UnfreezeReclaims, Vec::new(), "Unfreeze reclaims on the vault"),
        ];
        assert_eq!(samples.len(), 11);
        for (act, params, expect) in samples {
            let words = decode_action_params_words(&mock, &dep.vault, &dep, &mut cache, act as u8, &params);
            assert!(words.contains(expect), "{act:?} decoded to \"{words}\", expected \"{expect}\"");
        }

        // Reschedule after cancel: scheduled at block +10, cancelled at +20, scheduled again at +30 -> waiting.
        let def = config::default_deployment();
        let now: u64 = 1_800_000_000;
        let params = Vec::new();
        let (id, s1) = mk_scheduled_log(TimelockAction::UnfreezeReclaims, &params, now + 1000, def.vault_create_block + 10, 0, "0xaa01");
        let c1 = mk_cancelled_log(&id, &FREEZER, def.vault_create_block + 20, 0, "0xaa02");
        let (_, s2) = mk_scheduled_log(TimelockAction::UnfreezeReclaims, &params, now + 3600, def.vault_create_block + 30, 0, "0xaa03");
        let sched_sel = selector("scheduledEta(bytes32)");
        let mut mock2 = MockVault::new(move |_, data| {
            if data.len() == 36 && data[..4] == sched_sel {
                return Some(Ok(word_u64(now + 3600).to_vec()));
            }
            None
        });
        mock2.latest_block = def.vault_create_block + 50;
        mock2.latest_ts = now;
        mock2.logs_handler = Some(Box::new(move |topic0, _, _| {
            if *topic0 == action_scheduled_topic() {
                Ok(vec![s1.clone(), s2.clone()])
            } else if *topic0 == action_cancelled_topic() {
                Ok(vec![c1.clone()])
            } else {
                Ok(Vec::new())
            }
        }));
        let root = std::env::temp_dir().join(format!("lez-bridge-admin-pending-{}-{}", std::process::id(), util::now_ms()));
        let mut b = crate::Bridge {
            data: root.clone(),
            cfg: config::Config::default(),
            fixtures: None,
            registry_cache: None,
            eth_override: Some(Box::new(mock2)),
            relayed: Default::default(),
        };
        let raw = crate::LezBridgeModule::admin_eth_pending(&mut b);
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["success"], true, "{v}");
        let list = v["value"]["actions"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["state"], "waiting");
        assert_eq!(list[0]["eta"], now + 3600);
        assert_eq!(list[0]["scheduled_tx"], "0xaa03");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn admin_action_eth_prefix_matches_admin_eth_plan_and_vault_reads_v8_fields() {
        let root = std::env::temp_dir().join(format!("lez-bridge-admin-compat-{}-{}", std::process::id(), util::now_ms()));
        let mock = MockVault::new(|from, data| {
            assert_eq!(from, Some(ADMIN));
            if &data[..4] == &selector("setReleaseDelay(address,uint64)") {
                return Some(Err(revert_err("TimelockRequired()")));
            }
            if &data[..4] == &selector("schedule(uint8,bytes)") {
                return Some(Ok(vec![0u8; 32]));
            }
            Some(Ok(vec![0u8; 32]))
        });
        let mut b = crate::Bridge {
            data: root.clone(),
            cfg: config::Config::default(),
            fixtures: None,
            registry_cache: None,
            eth_override: Some(Box::new(mock)),
            relayed: Default::default(),
        };
        let via_plan: Value = serde_json::from_str(&crate::LezBridgeModule::admin_eth_plan(
            &mut b,
            json!({"op": "set_release_delay", "token": "dUSDC", "delay": 3600}).to_string(),
        ))
        .unwrap();
        let via_action: Value = serde_json::from_str(&crate::LezBridgeModule::admin_action(
            &mut b,
            json!({"op": "eth_set_delay", "token": "dUSDC", "delay": 3600}).to_string(),
        ))
        .unwrap();
        assert_eq!(via_plan["success"], true, "{via_plan}");
        assert_eq!(via_action["success"], true, "{via_action}");
        assert_eq!(via_plan["value"], via_action["value"]);
        assert_eq!(via_action["value"]["kind"], "scheduled");
        assert_eq!(via_action["value"]["action_name"], "Release delay");

        // vault::read picks up adminDelay() and reclaimsFrozen() when present on v8 vaults.
        let v8_mock = MockVault::new(|_, data| {
            if data == calldata("reclaimsFrozen()", &[]) {
                return Some(Ok(word_bool(true).to_vec()));
            }
            if data == calldata("globalCapState()", &[]) {
                return Some(Ok(vec![0u8; 5 * 32]));
            }
            Some(Ok(vec![0u8; 32]))
        });
        let v = crate::vault::read(&v8_mock, &[0x99; 20], &[], &[]).unwrap();
        assert_eq!(v["admin_delay_s"], 3600);
        assert_eq!(v["reclaims_frozen"], true);
        assert_eq!(v["fee_recipient"], checksum_address(&RECIPIENT));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn usability_8_errors_are_clear_actionable_and_never_name_a_deposit() {
        for &(_, name, detail) in KNOWN_ERRORS {
            assert!(!detail.trim().is_empty(), "{name} detail empty");
            let low = detail.to_ascii_lowercase();
            for forbidden in ["your deposit", "this deposit", "deposit #", "commitment", "leaf", "secret", "nullifier"] {
                assert!(!low.contains(forbidden), "{name} detail mentions \"{forbidden}\": {detail}");
            }
        }
        let dep = config::sepolia_demo_v2();
        let mock = MockVault::new(|_, _| Some(Err(revert_err("DelayTooShort()"))));
        let e = plan(&mock, &dep, &json!({"op": "set_release_delay", "token": "dUSDC", "delay": 10})).unwrap_err();
        assert_eq!(
            e,
            "The vault refused \"Release delay\": the release delay is shorter than the vault's minimum release delay (DelayTooShort). Choose a longer delay and try again."
        );
        let low = e.to_ascii_lowercase();
        assert!(!low.contains("your deposit") && !low.contains("commitment") && !low.contains("leaf"), "{e}");
    }

    fn all_sample_plan_inputs() -> Vec<Value> {
        vec![
            json!({"op":"register_token","token":"ETH","decimals":18,"denoms":["0.01","0.1"],"deposit_fees":["0","0"],"withdraw_fees":["0","0"],"release_delay":3600}),
            json!({"op":"deregister_token","token":"dUSDC"}),
            json!({"op":"add_denomination","token":"dUSDC","denom":"500","deposit_fee":"0.5","withdraw_fee":"0.5"}),
            json!({"op":"set_fees","token":"dUSDC","deposit_fees":["0","0","0"],"withdraw_fees":["0","0","0"]}),
            json!({"op":"set_relay_menu","token":"dUSDC","menus":[["0.5","1"],["5","10"],["50","100"]]}),
            json!({"op":"set_caps","token":"dUSDC","window":86400,"deposit_cap":"50000","release_cap":"50000"}),
            json!({"op":"set_global_caps","window":86400,"deposit_cap":"100000","release_cap":"100000"}),
            json!({"op":"set_cap_weight","token":"dUSDC","weight":"1000000000000000000"}),
            json!({"op":"set_release_delay","token":"dUSDC","delay":86400}),
            json!({"op":"freeze","token":"dUSDC","deposits":true,"releases":false}),
            json!({"op":"freeze_all","deposits":true,"releases":true}),
            json!({"op":"freeze_reclaims"}),
            json!({"op":"unfreeze","token":"dUSDC","deposits":true,"releases":false}),
            json!({"op":"unfreeze_all","deposits":true,"releases":true}),
            json!({"op":"unfreeze_reclaims"}),
            json!({"op":"set_freezer","freezer":checksum_address(&FREEZER)}),
            json!({"op":"propose_admin","admin":checksum_address(&PENDING)}),
            json!({"op":"accept_admin"}),
            json!({"op":"set_fee_recipient","recipient":checksum_address(&RECIPIENT)}),
            json!({"op":"withdraw_fees","token":"dUSDC"}),
            json!({"op":"cancel","id":hex0x(&[0x55; 32])}),
        ]
    }

    fn assert_no_action_id(text: &str, context: &str) {
        for &op in ALL_OPS {
            if op.contains('_') {
                assert!(!text.contains(op), "{context}: text contains action id \"{op}\": {text}");
            } else {
                for bad in [
                    format!("refused {op}:"),
                    format!("refused {op} "),
                    format!("reverted {op} "),
                    format!("for {op}."),
                ] {
                    assert!(!text.contains(&bad), "{context}: text contains bare action id \"{bad}\": {text}");
                }
            }
            let prefixed = format!("eth_{op}");
            assert!(!text.contains(&prefixed), "{context}: text contains prefixed action id \"{prefixed}\": {text}");
        }
        for legacy in [
            "set_delay",
            "eth_set_delay",
            "tokenConfig",
            "UnfreezeAll",
            "SetFreezer",
            "ProposeAdmin",
            "SetFeeRecipient",
            "SetCaps",
            "SetGlobalCaps",
            "SetCapWeight",
            "SetReleaseDelay",
            "SetFees",
            "UnfreezeReclaims",
        ] {
            assert!(!text.contains(legacy), "{context}: text contains internal identifier \"{legacy}\": {text}");
        }
    }

    #[test]
    fn every_action_has_a_plain_title_matching_the_admin_screen() {
        assert_eq!(ALL_OPS.len(), 21);
        let mut seen = std::collections::BTreeSet::new();
        for &op in ALL_OPS {
            assert!(seen.insert(op), "duplicate op in ALL_OPS: {op}");
            let title = action_title(op).unwrap_or_else(|| panic!("missing title for {op}"));
            assert!(!title.trim().is_empty(), "empty title for {op}");
            assert!(!title.contains('_'), "title for {op} must not look like an id: {title}");
            assert_eq!(action_title(&format!("eth_{op}")), Some(title), "eth_ prefix mismatch for {op}");
        }
        assert_eq!(action_title("set_delay"), action_title("set_release_delay"));
        assert_eq!(action_title("eth_set_delay"), action_title("set_release_delay"));
        assert_eq!(action_title("not_an_op"), None);

        // Every TimelockAction maps to a valid op and its display name is the plain title.
        for code in 0u8..=10 {
            let act = TimelockAction::from_u8(code).unwrap_or_else(|| panic!("missing TimelockAction {code}"));
            assert!(ALL_OPS.contains(&act.op()), "TimelockAction {act:?} op not in ALL_OPS");
            assert_eq!(act.name(), action_title(act.op()).unwrap());
        }
        assert_eq!(TimelockAction::from_u8(11), None);

        // When running inside the repo tree, cross-check against `logic.mjs` ETH_ADMIN_GROUPS
        // so Rust titles stay identical to the Admin screen's Option titles.
        let logic_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lez_bridge_ui/qml/logic.mjs");
        if logic_path.exists() {
            let src = std::fs::read_to_string(&logic_path).unwrap();
            let start = src.find("export const ETH_ADMIN_GROUPS").expect("ETH_ADMIN_GROUPS in logic.mjs");
            let end = src[start..].find("\n]").expect("closing bracket of ETH_ADMIN_GROUPS") + start;
            let block = &src[start..end];
            let mut ui_ops: Vec<(String, String)> = Vec::new();
            for line in block.lines() {
                if let (Some(op_i), Some(title_i)) = (line.find("op: \""), line.find("title: \"")) {
                    let op_rest = &line[op_i + 5..];
                    let op_val = &op_rest[..op_rest.find('"').unwrap()];
                    let title_rest = &line[title_i + 8..];
                    let title_val = &title_rest[..title_rest.find('"').unwrap()];
                    ui_ops.push((op_val.to_owned(), title_val.to_owned()));
                }
            }
            assert_eq!(ui_ops.len(), ALL_OPS.len(), "QML/logic.mjs and Rust op counts must match");
            for (op, ui_title) in &ui_ops {
                assert_eq!(
                    action_title(op),
                    Some(ui_title.as_str()),
                    "Rust title for {op} differs from Admin screen title \"{ui_title}\""
                );
            }
        }
    }

    #[test]
    fn no_format_refusal_or_plan_text_holds_an_action_id_across_every_op_and_revert_kind() {
        let dep = config::sepolia_demo_v2();

        // Build representative raw RPC error strings for every RevertKind variant.
        let mut err_string_data = vec![0x08, 0xc3, 0x79, 0xa0];
        err_string_data.extend_from_slice(&word_u64(32));
        err_string_data.extend_from_slice(&encode_bytes(b"cap exceeds ceiling"));
        let err_string_rpc = format!("https://mock refused eth_call: execution reverted: {}", hex0x(&err_string_data));

        let panic_rpc = |code: u64| {
            let mut d = vec![0x4e, 0x48, 0x7b, 0x71];
            d.extend_from_slice(&word_u64(code));
            format!("https://mock refused eth_call: execution reverted: {}", hex0x(&d))
        };

        let revert_samples: Vec<(&str, String, bool)> = vec![
            ("TimelockRequired", revert_err("TimelockRequired()"), true),
            ("Known(NotRegistered)", revert_err("NotRegistered()"), true),
            ("Known(AlreadyRegistered)", revert_err("AlreadyRegistered()"), true),
            ("Known(DelayTooShort)", revert_err("DelayTooShort()"), true),
            ("Known(ZeroAddress)", revert_err("ZeroAddress()"), true),
            ("Known(NotAdmin)", revert_err("NotAdmin()"), true),
            ("Known(AlreadyScheduled)", revert_err("AlreadyScheduled()"), true),
            ("Known(ZeroFees)", revert_err("ZeroFees()"), true),
            ("ErrorString", err_string_rpc.clone(), true),
            ("Panic(0x01)", panic_rpc(0x01), true),
            ("Panic(0x11)", panic_rpc(0x11), true),
            ("Panic(0x12)", panic_rpc(0x12), true),
            ("Panic(0x32)", panic_rpc(0x32), true),
            ("Panic(0x41)", panic_rpc(0x41), true),
            ("UnknownSelector", "https://mock refused eth_call: execution reverted: 0xdeadbeef".to_owned(), true),
            ("Rpc(bare revert)", "https://mock refused eth_call: execution reverted: 0x".to_owned(), true),
            ("Rpc(network)", "https://mock did not answer in time".to_owned(), false),
        ];

        // 1) Exhaustive check over every op (including eth_ prefix and set_delay alias)
        //    and every RevertKind variant + every KNOWN_ERRORS entry.
        let mut ops_to_check: Vec<String> = ALL_OPS.iter().map(|s| (*s).to_owned()).collect();
        ops_to_check.extend(ALL_OPS.iter().map(|s| format!("eth_{s}")));
        ops_to_check.push("set_delay".to_owned());
        ops_to_check.push("eth_set_delay".to_owned());

        for op in &ops_to_check {
            let title = action_title(op).unwrap();
            for (label, raw_err, expect_refusal_prefix) in &revert_samples {
                let msg = format_refusal(op, raw_err);
                if *expect_refusal_prefix {
                    assert!(
                        msg.starts_with(&format!("The vault refused \"{title}\"")),
                        "op={op} kind={label}: expected quoted plain title \"\\\"{title}\\\"\" prefix, got: {msg}"
                    );
                } else {
                    assert_eq!(&msg, raw_err);
                }
                assert_no_action_id(&msg, &format!("format_refusal({op}, {label})"));
            }
            for &(sig, name, _) in KNOWN_ERRORS {
                let msg = format_refusal(op, &revert_err(sig));
                assert!(msg.starts_with(&format!("The vault refused \"{title}\": ")), "op={op} err={sig}: {msg}");
                assert!(msg.contains(&format!("({name})")), "op={op} err={sig} should keep ({name}) in parens: {msg}");
                assert_no_action_id(&msg, &format!("format_refusal({op}, {sig})"));
            }
        }

        // Check TimelockRequired, AlreadyRegistered, and unknown-op fallback wording.
        assert_eq!(
            format_refusal("set_release_delay", &revert_err("TimelockRequired()")),
            "The vault refused \"Release delay\": this change must go through the vault's timelock (TimelockRequired)."
        );
        assert_eq!(
            format_refusal("register_token", &revert_err("AlreadyRegistered()")),
            "The vault refused \"Register token\": this token is already registered in the vault (AlreadyRegistered). Use \"Add amount\", \"Fees\", or another setting instead."
        );
        assert_eq!(
            format_refusal("unknown_op", &revert_err("NotAdmin()")),
            "The vault refused this action: only the vault's admin can make this change (NotAdmin)."
        );

        // 2) Exhaustive check over plan() for all 21 ops: success (instant & scheduled) + every RevertKind refusal.
        let inputs = all_sample_plan_inputs();
        assert_eq!(inputs.len(), ALL_OPS.len());

        let mut ok_mock = MockVault::new(|_, _| Some(Ok(vec![0u8; 32])));
        ok_mock.pending_admin = PENDING;
        for input in &inputs {
            let op = input["op"].as_str().unwrap();
            let title = action_title(op).unwrap();
            let res = plan(&ok_mock, &dep, input).unwrap_or_else(|e| panic!("ok plan failed for {op}: {e}"));
            assert_eq!(res["op"], op, "machine field op stays unchanged");
            assert_eq!(res["title"], title, "plan title matches plain title");
            for field in ["title", "text", "from_text", "action_name"] {
                if let Some(s) = res.get(field).and_then(Value::as_str) {
                    assert_no_action_id(s, &format!("plan({op}).{field}"));
                }
            }
            for step in res["steps"].as_array().unwrap() {
                if let Some(s) = step["text"].as_str() {
                    assert_no_action_id(s, &format!("plan({op}).steps[].text"));
                }
            }
            if let Some(s) = res.get("execute_step").and_then(|x| x.get("text")).and_then(Value::as_str) {
                assert_no_action_id(s, &format!("plan({op}).execute_step.text"));
            }
        }

        for (label, raw_err, expect_refusal_prefix) in &revert_samples {
            for input in &inputs {
                let op = input["op"].as_str().unwrap();
                let title = action_title(op).unwrap();
                let raw_clone = raw_err.clone();
                let mut err_mock = MockVault::new(move |_, _| Some(Err(raw_clone.clone())));
                err_mock.pending_admin = PENDING;
                let err = plan(&err_mock, &dep, input).unwrap_err();
                if *expect_refusal_prefix {
                    assert!(
                        err.starts_with(&format!("The vault refused \"{title}\"")),
                        "plan({op}) on {label}: expected quoted plain title \"\\\"{title}\\\"\", got: {err}"
                    );
                }
                assert_no_action_id(&err, &format!("plan({op}) err on {label}"));
            }
        }

        // 3) Custom token decimals lookup (tokenConfig) refusal and NotRegistered also quote the plain title.
        let custom_addr = "0x9999999999999999999999999999999999999999";
        let unregistered_mock = MockVault::new(|_, _| Some(Ok(vec![0u8; 4 * 32])));
        let err = plan(
            &unregistered_mock,
            &dep,
            &json!({"op": "set_caps", "token": custom_addr, "window": 86400, "deposit_cap": "10", "release_cap": "10"}),
        )
        .unwrap_err();
        assert!(err.starts_with("The vault refused \"Token caps\": ") && err.contains("(NotRegistered)"), "{err}");
        assert_no_action_id(&err, "resolve_decimals unregistered");

        let revert_tc_mock = MockVault::new(|_, _| Some(Err("https://mock refused eth_call: execution reverted: 0x".to_owned())));
        let err = plan(
            &revert_tc_mock,
            &dep,
            &json!({"op": "add_denomination", "token": custom_addr, "denom": "10", "deposit_fee": "0", "withdraw_fee": "0"}),
        )
        .unwrap_err();
        assert!(err.starts_with("The vault refused \"Add amount\" without giving a reason."), "{err}");
        assert_no_action_id(&err, "resolve_decimals revert");

        // 4) Pending list fallback and unknown action never emit PascalCase / internal ids.
        let mut cache = HashMap::new();
        let truncated = decode_action_params_words(&ok_mock, &dep.vault, &dep, &mut cache, TimelockAction::SetCaps as u8, &[1, 2]);
        assert!(truncated.starts_with("Token caps (action #5"), "{truncated}");
        assert_no_action_id(&truncated, "decode_action_params_words truncated");
        let unknown = decode_action_params_words(&ok_mock, &dep.vault, &dep, &mut cache, 99, &[]);
        assert!(unknown.starts_with("Unknown action (action #99"), "{unknown}");
        assert!(!unknown.contains("UnknownAction"), "{unknown}");
        assert_no_action_id(&unknown, "decode_action_params_words unknown");

        // 5) When running inside the repo tree, admin_eth_plan__error.json matches plan()'s exact text.
        let fx_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/v2-demo/admin_eth_plan__error.json");
        if fx_path.exists() {
            let fx: Value = serde_json::from_str(&std::fs::read_to_string(&fx_path).unwrap()).unwrap();
            let mock = MockVault::new(|_, _| Some(Err(revert_err("DelayTooShort()"))));
            let live_err = plan(&mock, &dep, &json!({"op": "set_release_delay", "token": "dUSDC", "delay": 10})).unwrap_err();
            assert_eq!(fx["error"].as_str(), Some(live_err.as_str()), "admin_eth_plan__error.json must match plan()");
        }
    }
}
