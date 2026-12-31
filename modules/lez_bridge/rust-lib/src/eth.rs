//! Ethereum reads: the vault's registry, caps, fees, delay and `Deposit` events.
//!
//! RFP-022 wants the Ethereum side through the Logos Ethereum core module (with its verified
//! proxy). Another task evaluates those modules, so reads go through [`EthSource`], with two
//! implementations:
//! - [`JsonRpc`]: plain JSON-RPC over HTTPS from this module's own process. Core modules may
//!   make outbound connections (the Names module does; QML views may not), and the logosctl
//!   test calls a Sepolia endpoint through this module to show it.
//! - [`LogosEthModule`]: calls Basecamp's `eth_rpc_module` (`init_defaults`, `raw_rpc`,
//!   `verified_proxy_status`, `config_status`, `block_number`) through a small
//!   [`EthModuleTransport`] trait (real `LogosModuleSDK` calls outside tests; stand-in in tests).
//!
//! Every read is `eth_call`, `eth_getLogs`, `eth_getBlockBy*` or `eth_getCode`: nothing is signed
//! or sent from here.

use crate::util::{self, hex0x, hex32, hex_bytes, selector, to_hex};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Default starting `eth_getLogs` block span; shrunk automatically when an RPC refuses it.
pub const DEFAULT_LOG_SPAN: u64 = 45_000;
/// Number of consecutive clean `eth_getLogs` reads before a soft-shrunk span doubles back up
/// toward the provider's cap (stated hard cap if known, else [`DEFAULT_LOG_SPAN`]).
pub const SPAN_GROW_CLEAN_READS: u32 = 4;
/// Maximum time one module call spends scanning vault logs before saving progress and answering `reading`.
pub const DEFAULT_LOG_BUDGET: Duration = Duration::from_secs(8);

/// One `Deposit(address indexed token, uint32 denomIndex, bytes32 commitment, uint64 leafIndex, bytes32 root)`.
#[derive(Clone, Debug, PartialEq)]
pub struct DepositEvent {
    pub token: [u8; 20],
    pub denom_index: u32,
    pub commitment: [u8; 32],
    pub leaf_index: u64,
    pub root: [u8; 32],
    pub block: u64,
    pub tx: String,
}

impl DepositEvent {
    pub fn to_json(&self) -> Value {
        json!({
            "token": addr_hex(&self.token),
            "denom_index": self.denom_index,
            "commitment": hex0x(&self.commitment),
            "leaf_index": self.leaf_index,
            "root": hex0x(&self.root),
            "block": self.block,
            "tx": self.tx,
        })
    }

    pub fn from_json(v: &Value) -> Option<DepositEvent> {
        Some(DepositEvent {
            token: util::eth_address(v["token"].as_str()?).ok()?,
            denom_index: u32::try_from(v["denom_index"].as_u64()?).ok()?,
            commitment: hex32(v["commitment"].as_str()?).ok()?,
            leaf_index: v["leaf_index"].as_u64()?,
            root: hex32(v["root"].as_str()?).ok()?,
            block: v["block"].as_u64()?,
            tx: v["tx"].as_str().unwrap_or_default().to_owned(),
        })
    }
}

/// Progress of an in-flight vault deposit scan that hit its per-call time budget.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanProgress {
    pub scanned: u64,
    pub total: u64,
    pub last_block: u64,
    pub target_block: u64,
}

impl ScanProgress {
    pub fn message(&self) -> String {
        format!(
            "Reading the vault's deposits: {} of {} blocks",
            util::format_amount(u128::from(self.scanned), 0),
            util::format_amount(u128::from(self.total), 0)
        )
    }

    pub fn to_json(&self) -> Value {
        json!({
            "scanned": self.scanned,
            "total": self.total,
            "last_block": self.last_block,
            "target_block": self.target_block,
            "message": self.message(),
        })
    }
}

/// Result of reading a vault's `Deposit` events within a per-call time budget.
#[derive(Clone, Debug)]
pub enum DepositRead {
    Done(Vec<DepositEvent>),
    Reading(ScanProgress),
}

/// In-memory progress for an in-flight unfinalized tail scan (`finalized + 1 ..= latest`).
/// Never written to disk: kept only while reading a multi-budget tail and dropped once the tail
/// finishes, once `finalized` advances past it, or when the chain's RPC changes.
#[derive(Clone, Debug)]
pub struct TailProgress {
    pub tail_from: u64,
    pub scanned_to: u64,
    pub events: Vec<DepositEvent>,
}

/// In-memory hints for the shared vault-log reader (never persisted; public chain data lives in the cache files).
#[derive(Default)]
pub struct ReaderState {
    pub span_by_chain: HashMap<u64, u64>,
    /// Current working `eth_getLogs` span keyed by `(chain_id, provider_key)` so a tight span
    /// limit on one provider never poisons another provider. May shrink on unstated limits (e.g.
    /// "too many results") and grow back after [`SPAN_GROW_CLEAN_READS`] clean reads.
    pub span_by_provider: HashMap<(u64, String), u64>,
    /// Stated hard `eth_getLogs` block-span caps keyed by `(chain_id, provider_key)` (e.g.
    /// "maximum 1000 blocks"); working spans never grow past a stated hard cap.
    pub hard_cap_by_provider: HashMap<(u64, String), u64>,
    /// Consecutive clean `eth_getLogs` reads while working span is below the provider's cap.
    pub clean_reads_by_provider: HashMap<(u64, String), u32>,
    pub tail_by_vault: HashMap<(u64, [u8; 20]), TailProgress>,
    #[cfg(test)]
    pub budget_override: Option<Duration>,
}

/// Snapshot of per-chain / per-provider `eth_getLogs` span hints passed into range readers
/// without borrowing `&mut ReaderState` across `&dyn EthSource` borrows.
#[derive(Clone, Debug, Default)]
pub struct ChainSpanHints {
    pub chain_default: Option<u64>,
    pub by_provider: HashMap<String, u64>,
    pub hard_caps: HashMap<String, u64>,
    pub clean_reads: HashMap<String, u32>,
    /// Providers (in first-seen order) that answered `eth_getLogs` during the last range read.
    pub used_providers: Vec<String>,
}

impl ChainSpanHints {
    pub fn cap_for(&self, provider_key: &str) -> u64 {
        self.hard_caps
            .get(provider_key)
            .copied()
            .filter(|&s| s > 0)
            .unwrap_or(DEFAULT_LOG_SPAN)
            .clamp(1, DEFAULT_LOG_SPAN)
    }

    pub fn span_for(&self, provider_key: &str) -> u64 {
        let cap = self.cap_for(provider_key);
        self.by_provider
            .get(provider_key)
            .copied()
            .or(self.chain_default)
            .filter(|&s| s > 0)
            .unwrap_or(cap)
            .clamp(1, cap)
    }

    pub fn record_hard(&mut self, owner: &str, primary_key: &str, has_fallbacks: bool, cap: u64) {
        let clamped = cap.clamp(1, DEFAULT_LOG_SPAN);
        let new_hard = self
            .hard_caps
            .get(owner)
            .copied()
            .map_or(clamped, |s| s.min(clamped));
        self.hard_caps.insert(owner.to_owned(), new_hard);
        let prev_cur = self.by_provider.get(owner).copied();
        let new_cur = prev_cur.map_or(new_hard, |s| s.min(new_hard));
        self.by_provider.insert(owner.to_owned(), new_cur);
        if prev_cur.is_none_or(|s| new_cur < s) {
            self.clean_reads.insert(owner.to_owned(), 0);
        }
        if owner == primary_key && !has_fallbacks {
            self.chain_default = Some(self.chain_default.map_or(new_cur, |c| c.min(new_cur)));
        }
    }

    pub fn record_soft(&mut self, owner: &str, primary_key: &str, has_fallbacks: bool, span: u64) {
        let ceiling = self.cap_for(owner);
        let clamped = span.clamp(1, ceiling);
        self.by_provider
            .entry(owner.to_owned())
            .and_modify(|s| *s = (*s).min(clamped))
            .or_insert(clamped);
        self.clean_reads.insert(owner.to_owned(), 0);
        if owner == primary_key && !has_fallbacks {
            self.chain_default = Some(self.chain_default.map_or(clamped, |c| c.min(clamped)));
        }
    }

    pub fn record_clean_read(&mut self, owner: &str, primary_key: &str, has_fallbacks: bool) {
        let ceiling = self.cap_for(owner);
        let current = self.span_for(owner);
        if current < ceiling {
            let count = self.clean_reads.entry(owner.to_owned()).or_insert(0);
            *count = count.saturating_add(1);
            if *count >= SPAN_GROW_CLEAN_READS {
                let grown = current.saturating_mul(2).min(ceiling);
                self.by_provider.insert(owner.to_owned(), grown);
                if owner == primary_key && !has_fallbacks {
                    self.chain_default = Some(grown);
                }
                *count = 0;
            }
        } else {
            self.clean_reads.remove(owner);
        }
    }

    pub fn record(&mut self, owner: &str, primary_key: &str, has_fallbacks: bool, span: u64) {
        self.record_hard(owner, primary_key, has_fallbacks, span);
    }
}

impl ReaderState {
    /// Drops the learned log span and any in-memory unfinalized tail progress for `chain_id`
    /// (called when the Ethereum RPC for that chain changes).
    pub fn clear_chain(&mut self, chain_id: u64) {
        self.span_by_chain.remove(&chain_id);
        self.span_by_provider.retain(|(c, _), _| *c != chain_id);
        self.hard_cap_by_provider.retain(|(c, _), _| *c != chain_id);
        self.clean_reads_by_provider.retain(|(c, _), _| *c != chain_id);
        self.tail_by_vault.retain(|(c, _), _| *c != chain_id);
    }

    /// Snapshots learned per-provider working spans for `chain_id` (URL -> current span).
    pub fn provider_spans_for_chain(&self, chain_id: u64) -> HashMap<String, u64> {
        self.span_by_provider
            .iter()
            .filter_map(|((c, p), &s)| if *c == chain_id { Some((p.clone(), s)) } else { None })
            .collect()
    }

    /// Snapshots stated per-provider hard span caps for `chain_id` (URL -> stated max span) so a
    /// freshly constructed [`JsonRpc`] enforces only stated hard caps while allowing soft-shrunk
    /// spans to grow back.
    pub fn hard_caps_for_chain(&self, chain_id: u64) -> HashMap<String, u64> {
        self.hard_cap_by_provider
            .iter()
            .filter_map(|((c, p), &s)| if *c == chain_id { Some((p.clone(), s)) } else { None })
            .collect()
    }

    /// Snapshots all known span hints for `chain_id`.
    pub fn chain_span_hints(&self, chain_id: u64) -> ChainSpanHints {
        let clean_reads = self
            .clean_reads_by_provider
            .iter()
            .filter_map(|((c, p), &n)| if *c == chain_id { Some((p.clone(), n)) } else { None })
            .collect();
        ChainSpanHints {
            chain_default: self.span_by_chain.get(&chain_id).copied(),
            by_provider: self.provider_spans_for_chain(chain_id),
            hard_caps: self.hard_caps_for_chain(chain_id),
            clean_reads,
            used_providers: Vec::new(),
        }
    }

    /// Applies updated span hints (hard caps, soft working spans, and clean-read counts) from a
    /// range scan back into session state.
    pub fn apply_chain_span_hints(
        &mut self,
        chain_id: u64,
        hints: &ChainSpanHints,
        primary_key: &str,
        has_fallbacks: bool,
    ) {
        for (owner, &cap) in &hints.hard_caps {
            let clamped = cap.clamp(1, DEFAULT_LOG_SPAN);
            self.hard_cap_by_provider
                .entry((chain_id, owner.clone()))
                .and_modify(|s| *s = (*s).min(clamped))
                .or_insert(clamped);
        }
        for (owner, &span) in &hints.by_provider {
            let cap = self.hard_cap_for(chain_id, owner);
            let clamped = span.clamp(1, cap);
            self.span_by_provider.insert((chain_id, owner.clone()), clamped);
        }
        for (owner, &count) in &hints.clean_reads {
            self.clean_reads_by_provider.insert((chain_id, owner.clone()), count);
        }
        if !has_fallbacks {
            if let Some(&span) = hints.by_provider.get(primary_key) {
                let cap = self.hard_cap_for(chain_id, primary_key);
                self.span_by_chain.insert(chain_id, span.clamp(1, cap));
            }
        }
    }

    /// Stated hard cap for `(chain_id, provider_key)`, or [`DEFAULT_LOG_SPAN`] when no stated cap
    /// has been observed for this provider.
    pub fn hard_cap_for(&self, chain_id: u64, provider_key: &str) -> u64 {
        self.hard_cap_by_provider
            .get(&(chain_id, provider_key.to_owned()))
            .copied()
            .filter(|&s| s > 0)
            .unwrap_or(DEFAULT_LOG_SPAN)
            .clamp(1, DEFAULT_LOG_SPAN)
    }

    /// Learned starting log span for `(chain_id, provider_key)`, preferring per-provider limits
    /// and falling back to `span_by_chain` when present.
    pub fn span_for(&self, chain_id: u64, provider_key: &str) -> u64 {
        let cap = self.hard_cap_for(chain_id, provider_key);
        self.span_by_provider
            .get(&(chain_id, provider_key.to_owned()))
            .copied()
            .or_else(|| self.span_by_chain.get(&chain_id).copied())
            .filter(|&s| s > 0)
            .unwrap_or(cap)
            .clamp(1, cap)
    }

    /// Records a stated hard span cap for `(chain_id, owner)`. Updates `span_by_chain` only when
    /// `owner` is the primary provider AND the source has no fallbacks, so a fallback provider's
    /// limit never poisons the primary and the primary's limit never leaks to fallbacks via
    /// `span_by_chain`.
    pub fn record_provider_hard_cap(&mut self, chain_id: u64, owner: &str, primary_key: &str, has_fallbacks: bool, cap: u64) {
        let clamped = cap.clamp(1, DEFAULT_LOG_SPAN);
        let key = (chain_id, owner.to_owned());
        let new_hard = self
            .hard_cap_by_provider
            .get(&key)
            .copied()
            .map_or(clamped, |s| s.min(clamped));
        self.hard_cap_by_provider.insert(key.clone(), new_hard);
        let prev_cur = self.span_by_provider.get(&key).copied();
        let new_cur = prev_cur.map_or(new_hard, |s| s.min(new_hard));
        self.span_by_provider.insert(key.clone(), new_cur);
        if prev_cur.is_none_or(|s| new_cur < s) {
            self.clean_reads_by_provider.insert(key, 0);
        }
        if owner == primary_key && !has_fallbacks {
            self.span_by_chain
                .entry(chain_id)
                .and_modify(|s| *s = (*s).min(new_cur))
                .or_insert(new_cur);
        }
    }

    /// Records a temporary soft span reduction (e.g. after "too many results" with no stated block
    /// limit): shrinks the working span without setting a permanent hard cap, so clean reads can
    /// later grow the span back up toward the provider's cap.
    pub fn record_provider_soft_span(&mut self, chain_id: u64, owner: &str, primary_key: &str, has_fallbacks: bool, span: u64) {
        let ceiling = self.hard_cap_for(chain_id, owner);
        let clamped = span.clamp(1, ceiling);
        self.span_by_provider
            .entry((chain_id, owner.to_owned()))
            .and_modify(|s| *s = (*s).min(clamped))
            .or_insert(clamped);
        self.clean_reads_by_provider.insert((chain_id, owner.to_owned()), 0);
        if owner == primary_key && !has_fallbacks {
            self.span_by_chain
                .entry(chain_id)
                .and_modify(|s| *s = (*s).min(clamped))
                .or_insert(clamped);
        }
    }

    /// Records a clean `eth_getLogs` read for `(chain_id, owner)`: after [`SPAN_GROW_CLEAN_READS`]
    /// consecutive clean reads below the provider's cap, doubles the working span back up (capped
    /// at the provider's stated hard cap or [`DEFAULT_LOG_SPAN`]).
    pub fn record_clean_read(&mut self, chain_id: u64, owner: &str, primary_key: &str, has_fallbacks: bool) {
        let ceiling = self.hard_cap_for(chain_id, owner);
        let current = self.span_for(chain_id, owner);
        let key = (chain_id, owner.to_owned());
        if current < ceiling {
            let count = self.clean_reads_by_provider.entry(key.clone()).or_insert(0);
            *count = count.saturating_add(1);
            if *count >= SPAN_GROW_CLEAN_READS {
                let grown = current.saturating_mul(2).min(ceiling);
                self.span_by_provider.insert(key, grown);
                if owner == primary_key && !has_fallbacks {
                    self.span_by_chain.insert(chain_id, grown);
                }
                *count = 0;
            }
        } else {
            self.clean_reads_by_provider.remove(&key);
        }
    }

    /// Records a learned hard span limit for `(chain_id, owner)`.
    pub fn record_provider_span(&mut self, chain_id: u64, owner: &str, primary_key: &str, has_fallbacks: bool, span: u64) {
        self.record_provider_hard_cap(chain_id, owner, primary_key, has_fallbacks, span);
    }

    /// Records a learned hard span limit for `(chain_id, owner)` (single-provider shorthand).
    pub fn record_span(&mut self, chain_id: u64, owner: &str, primary_key: &str, span: u64) {
        self.record_provider_hard_cap(chain_id, owner, primary_key, false, span);
    }
}

#[derive(Clone, Debug)]
pub struct BlockInfo {
    pub number: u64,
    pub hash: String,
    pub timestamp: u64,
}

pub trait EthSource {
    /// What this source is, for the UI ("JSON-RPC https://…", "Logos Ethereum module").
    fn describe(&self) -> String;
    /// Stable identifier of the primary provider for per-provider span tracking.
    fn provider_key(&self) -> String {
        self.describe()
    }
    /// Identifier of the provider that answered the most recent request (may differ from
    /// [`Self::provider_key`] when a fallback provider answered).
    fn active_provider(&self) -> String {
        self.provider_key()
    }
    /// True when this source tries fallback providers behind its primary provider.
    fn has_fallbacks(&self) -> bool {
        false
    }
    /// Learned per-provider `eth_getLogs` span caps recorded by this source.
    fn provider_spans_snapshot(&self) -> Vec<(String, u64)> {
        Vec::new()
    }
    /// Marks the start of a multi-call read (e.g. a multi-chunk log scan) so a failing primary
    /// provider can be skipped for the rest of this read once a fallback succeeds.
    fn enter_read_scope(&self) {}
    /// Ends a read scope entered via [`Self::enter_read_scope`].
    fn leave_read_scope(&self) {}
    /// Marks `provider` as having returned a short/pruned log history for the rest of the current
    /// read scope (excluded from retries in this scope) and returns `true` when at least one
    /// untried provider remains.
    fn mark_provider_short(&self, _provider: &str) -> bool {
        false
    }
    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String>;
    /// `eth_call` with an explicit `from` address (used to simulate admin/freezer/pendingAdmin calls).
    fn call_from(&self, from: &[u8; 20], to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let _ = from;
        self.call(to, data)
    }
    /// Several calls at once (one JSON-RPC batch where the endpoint allows it).
    fn calls(&self, to: &[u8; 20], data: &[Vec<u8>]) -> Result<Vec<Result<Vec<u8>, String>>, String> {
        Ok(data.iter().map(|d| self.call(to, d)).collect())
    }
    fn block(&self, tag: &str) -> Result<BlockInfo, String>;
    fn block_by_hash(&self, hash: &str) -> Result<Option<BlockInfo>, String>;
    /// Full block JSON object from `eth_getBlockByHash([hash, false])` (for header RLP encoding).
    fn block_json_by_hash(&self, _hash: &str) -> Result<Option<Value>, String> {
        Err("this Ethereum source can't read a raw block header".to_owned())
    }
    /// `eth_getProof([address, keys, block_number_hex])`, returning the raw JSON `result` object.
    fn get_proof(&self, _address: &[u8; 20], _keys: &[[u8; 32]], _block_number: u64) -> Result<Value, String> {
        Err("this Ethereum source can't read storage proofs".to_owned())
    }
    fn logs(&self, address: &[u8; 20], topic0: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String>;
    fn code_len(&self, address: &[u8; 20]) -> Result<usize, String>;
    fn chain_id(&self) -> Result<u64, String>;
    /// What an address shows of its past: the transactions sent FROM it (`eth_getTransactionCount`
    /// at "latest") and what it holds now (`eth_getBalance`, wei). It can't tell an account that
    /// only ever received and was emptied by someone else from an unused one.
    fn history(&self, _address: &[u8; 20]) -> Result<(u64, u128), String> {
        Err("this Ethereum source can't read an account's history".to_owned())
    }
}

/// RAII guard for an [`EthSource`] read scope (re-entrant; clears per-read failed-provider skips
/// when the outermost scope exits).
pub struct ReadScopeGuard<'a>(&'a dyn EthSource);

impl Drop for ReadScopeGuard<'_> {
    fn drop(&mut self) {
        self.0.leave_read_scope();
    }
}

/// Enters a read scope on `eth` for the duration of the returned guard.
pub fn read_scope(eth: &dyn EthSource) -> ReadScopeGuard<'_> {
    eth.enter_read_scope();
    ReadScopeGuard(eth)
}

/// Pluggable HTTP JSON-RPC transport for [`JsonRpc`]: real `ureq` HTTP in production,
/// deterministic in-process stand-in in tests (zero sockets, zero network).
pub(crate) trait JsonRpcTransport: Send + Sync {
    fn post(&self, url: &str, method: &str, body: &Value) -> Result<Value, String>;
    fn post_batch(&self, url: &str, batch: &Value) -> Option<Result<Vec<Value>, String>>;
    /// [`Self::post`] with at most `within` for the whole answer.
    fn post_within(&self, url: &str, method: &str, body: &Value, _within: Duration) -> Result<Value, String> {
        self.post(url, method, body)
    }
}

struct UreqTransport {
    agent: ureq::Agent,
}

/// Parses one HTTP status + response body from an Ethereum JSON-RPC endpoint through the exact
/// same bounded reader and error formatter used on the wire.
pub(crate) fn parse_http_json_response(
    url: &str,
    method: &str,
    status: u16,
    body: &[u8],
) -> Result<Value, String> {
    if status >= 400 {
        match read_eth_json_reply(url, method, body, util::MAX_RPC_REPLY_BYTES) {
            Ok(v) => {
                if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                    return Err(format!("{url} refused {method} (HTTP {status}): {}", format_rpc_error(err)));
                }
            }
            Err(e) if e.contains("reply larger than") => return Err(e),
            Err(_) => {}
        }
        return Err(rpc_problem(url, &format!("{url}: status code {status}")));
    }
    let reply: Value = read_eth_json_reply(url, method, body, util::MAX_RPC_REPLY_BYTES)?;
    if let Some(err) = reply.get("error").filter(|e| !e.is_null()) {
        return Err(format!("{url} refused {method}: {}", format_rpc_error(err)));
    }
    Ok(reply.get("result").cloned().unwrap_or(Value::Null))
}

impl JsonRpcTransport for UreqTransport {
    fn post(&self, url: &str, method: &str, body: &Value) -> Result<Value, String> {
        self.post_within(url, method, body, READ_TIMEOUT)
    }

    fn post_within(&self, url: &str, method: &str, body: &Value, within: Duration) -> Result<Value, String> {
        let resp = match self.agent.post(url).timeout(within).send_json(body.clone()) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                match read_eth_json_reply(url, method, r.into_reader(), util::MAX_RPC_REPLY_BYTES) {
                    Ok(v) => {
                        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                            return Err(format!("{url} refused {method} (HTTP {code}): {}", format_rpc_error(err)));
                        }
                    }
                    Err(e) if e.contains("reply larger than") => return Err(e),
                    Err(_) => {}
                }
                return Err(rpc_problem(url, &format!("{url}: status code {code}")));
            }
            Err(e) => return Err(rpc_problem(url, &e.to_string())),
        };
        let reply: Value = read_eth_json_reply(url, method, resp.into_reader(), util::MAX_RPC_REPLY_BYTES)?;
        if let Some(err) = reply.get("error").filter(|e| !e.is_null()) {
            return Err(format!("{url} refused {method}: {}", format_rpc_error(err)));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }

    fn post_batch(&self, url: &str, batch: &Value) -> Option<Result<Vec<Value>, String>> {
        match self.agent.post(url).timeout(SMALL_READ_TIMEOUT).send_json(batch.clone()) {
            Ok(r) => match read_eth_json_reply(url, "eth_call batch", r.into_reader(), util::MAX_RPC_REPLY_BYTES) {
                Ok(v) => v.as_array().cloned().map(Ok),
                Err(e) if e.contains("reply larger than") => Some(Err(e)),
                Err(_) => None,
            },
            Err(_) => None,
        }
    }
}

/// Process-wide learned per-provider `eth_getLogs` span caps (URL -> max span), shared across
/// rebuilt [`JsonRpc`] instances so a learned fallback cap survives beyond a single read.
static PROCESS_PROVIDER_SPANS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, u64>>> =
    std::sync::OnceLock::new();

fn process_provider_spans() -> &'static std::sync::Mutex<HashMap<String, u64>> {
    PROCESS_PROVIDER_SPANS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn record_process_provider_span(url: &str, cap: u64) {
    let clamped = cap.clamp(1, DEFAULT_LOG_SPAN);
    if let Ok(mut m) = process_provider_spans().lock() {
        m.entry(url.to_owned())
            .and_modify(|s| *s = (*s).min(clamped))
            .or_insert(clamped);
    }
}

fn snapshot_process_provider_spans() -> HashMap<String, u64> {
    process_provider_spans()
        .lock()
        .map(|m| m.clone())
        .unwrap_or_default()
}

/// Servers that lately gave no Ethereum answer at all, for the whole process: each read builds a new client, and without
/// this every one of them waited for the dead server first (2026-12-31: a home router's DNS sent the default server to the
/// provider's filter, and the app said "not answering" for minutes though two other servers worked).
static GONE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> = std::sync::OnceLock::new();
/// How long such a server is asked last instead of first.
const GONE_FOR: Duration = Duration::from_secs(300);
/// With every server gone this recently, a read says so at once instead of waiting for each of them again.
const ALL_GONE_FOR: Duration = Duration::from_secs(15);
/// How long a connection may take to open.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
/// How long a small read may take while there is another server to ask.
const SMALL_READ_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(12);

fn gone_servers() -> std::sync::MutexGuard<'static, HashMap<String, std::time::Instant>> {
    GONE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) fn forget_gone_server(url: &str) {
    gone_servers().remove(url);
}

fn gone_within(url: &str, d: Duration) -> bool {
    gone_servers().get(url).is_some_and(|at| at.elapsed() < d)
}

/// No Ethereum server was there, by [`rpc_problem`]'s words: nothing, a wrong certificate, a filter's page or a redirect.
/// Not one that is only busy or that refused this one question in JSON.
fn is_gone(e: &str) -> bool {
    e.contains("did not answer in time")
        || e.starts_with("could not reach the Ethereum RPC")
        || e.contains("answered something that isn't JSON")
        || (e.starts_with("the Ethereum RPC ") && e.contains(" failed: ") && !e.contains("429"))
}

fn none_answers(n: usize) -> String {
    format!("could not reach Ethereum: none of its {n} servers gives an answer. Check your internet connection, or choose another server in Settings.")
}

pub struct JsonRpc {
    pub url: String,
    pub timeout: Duration,
    /// Tried in order when `url` is rate-limited (HTTP 429), down, or can't serve the request
    /// (pruned logs, a block-range limit, missing historical proof, 5xx, garbage reply).
    pub fallbacks: Vec<String>,
    transport: std::sync::Arc<dyn JsonRpcTransport>,
    /// Learned per-provider `eth_getLogs` span caps (URL -> max span).
    provider_spans: std::sync::Arc<std::sync::Mutex<HashMap<String, u64>>>,
    /// When true (default for `JsonRpc::new`), learned provider caps are read from and persisted to
    /// the process-wide `PROCESS_PROVIDER_SPANS` map across rebuilt `JsonRpc` instances.
    persist_process_spans: bool,
    /// Provider URL that answered the most recent successful request.
    last_provider: std::sync::Mutex<Option<String>>,
    /// Providers that failed during an active read scope (skipped for the rest of the read).
    failed_providers: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Providers that returned a short/pruned log history during an active read scope (never
    /// retried during that read scope).
    short_providers: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Nesting depth of active [`read_scope`] guards.
    read_scope_depth: std::sync::atomic::AtomicUsize,
}

/// Formats a JSON-RPC error object, keeping its `data` field when present (Tenderly puts
/// "Block range too large: maximum 1400 blocks…" in `data` while `message` is only "invalid params").
pub fn format_rpc_error(err: &Value) -> String {
    let msg = err.get("message").and_then(Value::as_str).unwrap_or("error");
    match err.get("data").filter(|d| !d.is_null()) {
        Some(Value::String(s)) if !s.trim().is_empty() => format!("{msg}: {}", s.trim()),
        Some(other) => {
            let s = other.to_string();
            if s.is_empty() || s == "\"\"" {
                msg.to_owned()
            } else {
                format!("{msg}: {s}")
            }
        }
        None => msg.to_owned(),
    }
}

/// Whether an `eth_getLogs` error is a block-range / span limit (shrink the span and retry on the same RPC).
pub fn is_span_limit(said: &str) -> bool {
    let s = said.to_ascii_lowercase();
    if [
        "block range too large",
        "block range",
        "blocks range",
        "ranges over",
        "range over",
        "is limited to",
        "maximum allowed",
        "max block range",
        "query returned more than",
        "too many results",
        "log response size exceeded",
    ]
    .iter()
    .any(|k| s.contains(k))
    {
        return true;
    }
    (s.contains("block") || s.contains("range"))
        && (s.contains("maximum") || s.contains("limited to") || s.contains("too large") || s.contains("too wide") || s.contains("more than") || s.contains("exceed"))
}

/// Extracts an explicit maximum block span from an RPC error when stated, e.g.:
/// - Tenderly: `"Block range too large: maximum 1400 blocks without an access key..."` -> `Some(1400)`
/// - dRPC: `"ranges over 100 blocks"` -> `Some(100)`
/// - 1RPC: `"limited to 0 - 50 blocks range"` -> `Some(50)`
/// - thirdweb: `"Maximum allowed number of requested blocks is 1000"` -> `Some(1000)`
pub fn parse_span_limit(said: &str) -> Option<u64> {
    let s = said.to_ascii_lowercase();
    // Split into alphanumeric / hyphen tokens so "0-50" splits into ["0", "50"] while commas in "1,400" stay attached.
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == ',' {
            cur.push(ch);
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    let parse_num = |t: &str| -> Option<u64> {
        let trimmed = t.trim_matches(',');
        if trimmed.is_empty() || trimmed.starts_with("0x") {
            return None;
        }
        let clean: String = trimmed.chars().filter(|c| *c != ',').collect();
        if clean.is_empty() || !clean.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        clean.parse::<u64>().ok().filter(|&n| (1..=100_000).contains(&n))
    };
    // Pattern 1: "<N> block(s)" (e.g. "maximum 1400 blocks", "ranges over 100 blocks", "0 - 50 blocks range").
    for w in tokens.windows(2) {
        if matches!(w[1].as_str(), "block" | "blocks") {
            if let Some(n) = parse_num(&w[0]) {
                return Some(n);
            }
        }
    }
    // Pattern 2: "blocks is <N>", "range is <N>", "limit is <N>", "max is <N>", "maximum is <N>".
    for w in tokens.windows(3) {
        if matches!(w[0].as_str(), "block" | "blocks" | "range" | "limit" | "max" | "maximum") && w[1] == "is" {
            if let Some(n) = parse_num(&w[2]) {
                return Some(n);
            }
        }
    }
    // Pattern 3: "block range <N>" / "max range <N>" / "limited to <N>".
    for w in tokens.windows(3) {
        if (matches!(w[0].as_str(), "block" | "blocks" | "max" | "maximum") && w[1] == "range") || (w[0] == "limited" && w[1] == "to") {
            if let Some(n) = parse_num(&w[2]) {
                return Some(n);
            }
        }
    }
    None
}

/// Whether an endpoint's refusal or failure is about the endpoint (try another fallback provider),
/// not about the request itself (e.g. contract revert).
pub(crate) fn endpoint_limit(said: &str) -> bool {
    if is_span_limit(said) || is_pruned_proof_error(said) {
        return true;
    }
    let s = said.to_ascii_lowercase();
    [
        "429",
        "too many",
        "rate",
        "pruned",
        "limit",
        "maximum allowed",
        "exceeded",
        "range",
        "timed out",
        "timeout",
        "did not answer in time",
        "could not reach",
        "connection",
        "dns",
        "resolve",
        "broken pipe",
        "reset by peer",
        "status code 5",
        "http 5",
        "500",
        "502",
        "503",
        "504",
        "520",
        "521",
        "522",
        "523",
        "524",
        "525",
        "526",
        "527",
        "530",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
        "internal server error",
        "internal error",
        "isn't json",
        "unexpected reply",
        "non-hex",
        "without a list",
        "returned null",
        "has no latest block",
        "has no finalized block",
        "has no safe block",
        "method not found",
        "not supported",
        "unsupported",
    ]
    .iter()
    .any(|k| s.contains(k))
}

/// Extracts the provider URL prefix from a formatted JSON-RPC error like
/// `"https://sepolia.gateway.tenderly.co refused eth_getLogs: ..."`.
fn provider_span_error_owner(err: &str) -> Option<String> {
    let prefix = err.split(" refused ").next()?.trim();
    if prefix.starts_with("http://") || prefix.starts_with("https://") {
        Some(prefix.to_owned())
    } else {
        None
    }
}

impl JsonRpc {
    pub fn new(url: &str) -> Self {
        let timeout = READ_TIMEOUT;
        let agent = ureq::AgentBuilder::new().timeout_connect(CONNECT_TIMEOUT).timeout(timeout).redirects(0).user_agent("logos-lez-bridge-module/0.1").build();
        JsonRpc {
            url: url.to_owned(),
            timeout,
            fallbacks: Vec::new(),
            transport: std::sync::Arc::new(UreqTransport { agent }),
            provider_spans: std::sync::Arc::new(std::sync::Mutex::new(snapshot_process_provider_spans())),
            persist_process_spans: true,
            last_provider: std::sync::Mutex::new(None),
            failed_providers: std::sync::Mutex::new(std::collections::HashSet::new()),
            short_providers: std::sync::Mutex::new(std::collections::HashSet::new()),
            read_scope_depth: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_transport(url: &str, transport: std::sync::Arc<dyn JsonRpcTransport>) -> Self {
        JsonRpc {
            url: url.to_owned(),
            timeout: Duration::from_secs(12),
            fallbacks: Vec::new(),
            transport,
            provider_spans: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            persist_process_spans: false,
            last_provider: std::sync::Mutex::new(None),
            failed_providers: std::sync::Mutex::new(std::collections::HashSet::new()),
            short_providers: std::sync::Mutex::new(std::collections::HashSet::new()),
            read_scope_depth: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_process_span_cache(mut self) -> Self {
        self.persist_process_spans = true;
        self.with_provider_spans(snapshot_process_provider_spans())
    }

    pub fn with_fallbacks(mut self, list: Vec<String>) -> Self {
        self.fallbacks = list.into_iter().filter(|u| *u != self.url).collect();
        self
    }

    /// Seeds this client's per-provider span caps (keeping the tighter cap when already present).
    pub fn with_provider_spans(self, spans: HashMap<String, u64>) -> Self {
        if let Ok(mut cur) = self.provider_spans.lock() {
            for (url, cap) in spans {
                let clamped = cap.clamp(1, DEFAULT_LOG_SPAN);
                cur.entry(url)
                    .and_modify(|s| *s = (*s).min(clamped))
                    .or_insert(clamped);
            }
        }
        self
    }

    #[cfg(test)]
    pub(crate) fn learned_provider_span(&self, url: &str) -> Option<u64> {
        self.provider_spans.lock().ok()?.get(url).copied()
    }

    /// Every server was gone a moment ago: said at once, not after waiting for each again.
    fn all_gone(&self) -> Option<String> {
        let mut all = std::iter::once(&self.url).chain(&self.fallbacks);
        (self.persist_process_spans && !self.fallbacks.is_empty() && all.all(|u| gone_within(u, ALL_GONE_FOR))).then(|| none_answers(1 + self.fallbacks.len()))
    }

    fn request_at(&self, url: &str, method: &str, params: &Value, within: Duration) -> Result<Value, String> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let r = self.transport.post_within(url, method, &body, within);
        if self.persist_process_spans {
            match &r {
                Err(e) if is_gone(e) => drop(gone_servers().insert(url.to_owned(), std::time::Instant::now())),
                _ => drop(gone_servers().remove(url)),
            }
        }
        r
    }

    fn sleep_429() {
        #[cfg(test)]
        crate::wallet::clock::sleep_ms(1500);
        #[cfg(not(test))]
        std::thread::sleep(Duration::from_millis(1500));
    }

    /// One request with result validation inside the fallback loop: tries `self.url` first,
    /// retries once on HTTP 429, then moves through `self.fallbacks` whenever a provider times
    /// out, rate-limits, returns 5xx/garbage/malformed result, refuses a pruned/unsupported read,
    /// or refuses an `eth_getLogs` block range.
    ///
    /// On `eth_getLogs` span-limit refusals: records the stated limit per-provider (never
    /// poisoning other providers), tries remaining fallbacks in case one can serve the full
    /// range, and if all providers fail returns the span-limit error with the largest stated span
    /// so `read_vault_deposits` / `read_logs_range` can shrink cleanly.
    fn request_validated<T, F>(&self, method: &str, params: Value, mut parse: F) -> Result<T, String>
    where
        F: FnMut(&str, Value) -> Result<T, String>,
    {
        let mut last = String::new();
        let mut best_span_err: Option<(u64, String)> = None;
        let req_span = if method == "eth_getLogs" {
            params.get(0).and_then(|f| {
                let a = quantity(&f["fromBlock"])?;
                let b = quantity(&f["toBlock"])?;
                Some(b.saturating_sub(a).saturating_add(1))
            })
        } else {
            None
        };
        let in_scope = self.read_scope_depth.load(std::sync::atomic::Ordering::Relaxed) > 0;
        let mut skipped_set: std::collections::HashSet<String> = if in_scope {
            self.failed_providers
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default()
        } else {
            std::collections::HashSet::new()
        };
        if self.persist_process_spans {
            skipped_set.extend(gone_servers().iter().filter(|(_, at)| at.elapsed() < GONE_FOR).map(|(u, _)| u.clone()));
        }
        let short_set: std::collections::HashSet<String> = if in_scope {
            self.short_providers
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default()
        } else {
            std::collections::HashSet::new()
        };
        let all_urls: Vec<&String> = std::iter::once(&self.url)
            .chain(self.fallbacks.iter())
            .filter(|u| !short_set.contains(*u))
            .collect();
        if all_urls.is_empty() {
            return Err("no Ethereum RPC providers remaining for this read".to_owned());
        }
        if let Some(e) = self.all_gone() {
            return Err(e);
        }
        // A small read gets less time while another server could answer it; one already known to be slow gets it all.
        let small = !matches!(method, "eth_getLogs" | "eth_getProof");
        let active_urls: Vec<&String> = all_urls.iter().copied().filter(|u| !skipped_set.contains(*u)).collect();
        let fallback_skipped: Vec<&String> = all_urls.iter().copied().filter(|u| skipped_set.contains(*u)).collect();
        let mut failed_this_call: Vec<String> = Vec::new();

        for pass in [active_urls, fallback_skipped] {
            if pass.is_empty() {
                continue;
            }
            for url in pass {
                // Honour any previously learned per-provider span cap without sending a doomed request.
                if let Some(rs) = req_span {
                    if let Some(cap) = self.provider_spans.lock().ok().and_then(|m| m.get(url).copied()) {
                        if rs > cap {
                            let e = format!("{url} refused eth_getLogs: maximum {cap} blocks");
                            let replace = match &best_span_err {
                                None => true,
                                Some((prev, _)) => cap > *prev,
                            };
                            if replace {
                                best_span_err = Some((cap, e.clone()));
                            }
                            last = e;
                            continue;
                        }
                    }
                }
                for attempt in 0..2u64 {
                    let within = if small && all_urls.len() > 1 && !skipped_set.contains(url) { SMALL_READ_TIMEOUT } else { self.timeout };
                    match self.request_at(url, method, &params, within) {
                        Ok(v) => match parse(url, v) {
                            Ok(parsed) => {
                                if let Ok(mut lp) = self.last_provider.lock() {
                                    *lp = Some(url.clone());
                                }
                                if in_scope && !failed_this_call.is_empty() {
                                    if let Ok(mut fp) = self.failed_providers.lock() {
                                        for f in &failed_this_call {
                                            if f != url {
                                                fp.insert(f.clone());
                                            }
                                        }
                                        fp.remove(url);
                                    }
                                }
                                return Ok(parsed);
                            }
                            Err(parse_err) => {
                                // Provider answered 200 OK with a malformed/garbage/null result:
                                // try the next fallback provider instead of aborting early.
                                failed_this_call.push(url.clone());
                                last = parse_err;
                                break;
                            }
                        },
                        Err(e) if method == "eth_getLogs" && is_span_limit(&e) => {
                            let stated = parse_span_limit(&e).unwrap_or(0);
                            // Only an explicit stated limit (e.g. "maximum 1000 blocks") is kept
                            // as a permanent hard cap; unstated errors like "too many results"
                            // shrink only the caller's working span so it can grow back later.
                            if stated > 0 {
                                if let Ok(mut spans) = self.provider_spans.lock() {
                                    spans
                                        .entry(url.clone())
                                        .and_modify(|s| *s = (*s).min(stated))
                                        .or_insert(stated);
                                }
                                if self.persist_process_spans {
                                    record_process_provider_span(url, stated);
                                }
                            }
                            let learned = if stated > 0 {
                                stated
                            } else {
                                req_span.map(|rs| (rs / 2).max(1)).unwrap_or(0)
                            };
                            let replace = match &best_span_err {
                                None => true,
                                Some((prev, _)) => learned > *prev,
                            };
                            if replace {
                                best_span_err = Some((learned, e.clone()));
                            }
                            last = e;
                            break;
                        }
                        Err(e) if e.contains("429") || e.to_ascii_lowercase().contains("too many") => {
                            last = e;
                            if attempt == 0 {
                                Self::sleep_429();
                            } else {
                                failed_this_call.push(url.clone());
                            }
                        }
                        Err(e) if endpoint_limit(&e) || is_gone(&e) => {
                            failed_this_call.push(url.clone());
                            last = e;
                            break;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            // If we got a span-limit refusal from an active provider, return it to shrink the chunk
            // rather than retrying providers already known to be down in this read.
            if best_span_err.is_some() {
                break;
            }
        }
        if let Some((_, span_err)) = best_span_err {
            return Err(span_err);
        }
        if self.persist_process_spans && all_urls.len() > 1 && all_urls.iter().all(|u| gone_within(u, GONE_FOR)) {
            return Err(none_answers(all_urls.len()));
        }
        Err(if last.contains("429") || last.to_ascii_lowercase().contains("too many") {
            format!("Sepolia's RPC is busy (rate limited, HTTP 429); retrying shortly. ({last})")
        } else {
            last
        })
    }
}

pub(crate) fn read_eth_json_reply<R: std::io::Read>(url: &str, method: &str, reader: R, limit: usize) -> Result<Value, String> {
    let bytes = util::read_bounded(reader, limit).map_err(|e| match e {
        util::BoundedReadError::TooLarge { limit } => {
            let mb = (limit / (1024 * 1024)).max(1);
            format!("{url} answered {method} with a reply larger than {mb} MB")
        }
        util::BoundedReadError::Io(io_err) => format!("{url} answered something that isn't JSON: {io_err}"),
    })?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{url} answered something that isn't JSON: {e}"))
}

fn rpc_problem(url: &str, why: &str) -> String {
    if why.contains("timed out") || why.contains("Timeout") {
        format!("the Ethereum RPC {url} did not answer in time; try again, or choose another in Settings")
    } else if why.contains("Dns") || why.contains("resolve") || why.contains("Connection") || why.contains("connect") {
        format!("could not reach the Ethereum RPC {url} ({why}); check the address in Settings and your connection")
    } else {
        format!("the Ethereum RPC {url} failed: {why}")
    }
}

pub(crate) fn quantity(v: &Value) -> Option<u64> {
    u64::from_str_radix(v.as_str()?.trim_start_matches("0x"), 16).ok()
}

fn block_info(b: &Value) -> Option<BlockInfo> {
    Some(BlockInfo { number: quantity(&b["number"])?, hash: b["hash"].as_str()?.to_owned(), timestamp: quantity(&b["timestamp"])? })
}

impl EthSource for JsonRpc {
    fn describe(&self) -> String {
        format!("JSON-RPC {}", self.url)
    }

    fn provider_key(&self) -> String {
        self.url.clone()
    }

    fn active_provider(&self) -> String {
        self.last_provider
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| self.url.clone())
    }
    fn has_fallbacks(&self) -> bool {
        !self.fallbacks.is_empty()
    }
    fn provider_spans_snapshot(&self) -> Vec<(String, u64)> {
        self.provider_spans
            .lock()
            .ok()
            .map(|m| m.iter().map(|(k, &v)| (k.clone(), v)).collect())
            .unwrap_or_default()
    }
    fn enter_read_scope(&self) {
        self.read_scope_depth.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    fn leave_read_scope(&self) {
        let prev = self.read_scope_depth.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        if prev == 1 {
            if let Ok(mut fp) = self.failed_providers.lock() {
                fp.clear();
            }
            if let Ok(mut sp) = self.short_providers.lock() {
                sp.clear();
            }
        }
    }
    fn mark_provider_short(&self, provider: &str) -> bool {
        if self.fallbacks.is_empty()
            || self.read_scope_depth.load(std::sync::atomic::Ordering::Relaxed) == 0
        {
            return false;
        }
        let mut sp = match self.short_providers.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        sp.insert(provider.to_owned());
        let next = std::iter::once(&self.url)
            .chain(self.fallbacks.iter())
            .find(|u| !sp.contains(*u))
            .cloned();
        drop(sp);
        if let Some(next_url) = next {
            if let Ok(mut lp) = self.last_provider.lock() {
                *lp = Some(next_url);
            }
            true
        } else {
            false
        }
    }

    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        self.request_validated("eth_call", json!([{ "to": hex0x(to), "data": hex0x(data) }, "latest"]), |url, r| {
            let s = r.as_str().ok_or_else(|| format!("{url} returned non-hex reply to eth_call"))?;
            hex_bytes(s).map_err(|e| format!("{url} returned non-hex reply to eth_call: {e}"))
        })
    }

    fn call_from(&self, from: &[u8; 20], to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        self.request_validated(
            "eth_call",
            json!([{ "from": hex0x(from), "to": hex0x(to), "data": hex0x(data) }, "latest"]),
            |url, r| {
                let s = r.as_str().ok_or_else(|| format!("{url} returned non-hex reply to eth_call"))?;
                hex_bytes(s).map_err(|e| format!("{url} returned non-hex reply to eth_call: {e}"))
            },
        )
    }

    fn calls(&self, to: &[u8; 20], data: &[Vec<u8>]) -> Result<Vec<Result<Vec<u8>, String>>, String> {
        if let Some(e) = self.all_gone() {
            return Err(e);
        }
        // The first server that isn't known to be gone: a dead one would cost its wait before anything else is asked.
        let url = std::iter::once(&self.url)
            .chain(self.fallbacks.iter())
            .find(|u| !self.persist_process_spans || !gone_within(u, GONE_FOR))
            .unwrap_or(&self.url);
        let batch: Vec<Value> = data
            .iter()
            .enumerate()
            .map(|(i, d)| json!({ "jsonrpc": "2.0", "id": i, "method": "eth_call", "params": [{ "to": hex0x(to), "data": hex0x(d) }, "latest"] }))
            .collect();
        let parsed = match self.transport.post_batch(url, &Value::Array(batch)) {
            Some(Ok(items)) => Some(items),
            Some(Err(e)) if e.contains("reply larger than") && self.fallbacks.is_empty() => return Err(e),
            _ => None,
        };
        match parsed {
            Some(items) if items.len() == data.len() => {
                let mut out: Vec<Result<Vec<u8>, String>> = vec![Err("missing".into()); data.len()];
                let mut has_endpoint_fail = false;
                for item in items {
                    let Some(i) = item["id"].as_u64().map(|i| i as usize).filter(|i| *i < data.len()) else { continue };
                    out[i] = match item.get("error").filter(|e| !e.is_null()) {
                        Some(e) => {
                            let msg = format_rpc_error(e);
                            if endpoint_limit(&msg) {
                                has_endpoint_fail = true;
                            }
                            Err(msg)
                        }
                        None => match item["result"].as_str() {
                            Some(s) => match hex_bytes(s) {
                                Ok(b) => Ok(b),
                                Err(_) => {
                                    has_endpoint_fail = true;
                                    Err(format!("{} returned non-hex reply to eth_call", url))
                                }
                            },
                            None => {
                                has_endpoint_fail = true;
                                Err(format!("{} returned non-hex reply to eth_call", url))
                            }
                        },
                    };
                }
                if has_endpoint_fail && !self.fallbacks.is_empty() {
                    return Ok(data.iter().map(|d| self.call(to, d)).collect());
                }
                if let Ok(mut lp) = self.last_provider.lock() {
                    *lp = Some(url.clone());
                }
                Ok(out)
            }
            // Some endpoints refuse batches (or primary failed): one call at a time through fallbacks.
            _ => Ok(data.iter().map(|d| self.call(to, d)).collect()),
        }
    }

    fn block(&self, tag: &str) -> Result<BlockInfo, String> {
        self.request_validated("eth_getBlockByNumber", json!([tag, false]), |url, b| {
            block_info(&b).ok_or_else(|| format!("{url} has no {tag} block"))
        })
    }

    fn block_by_hash(&self, hash: &str) -> Result<Option<BlockInfo>, String> {
        self.request_validated("eth_getBlockByHash", json!([hash, false]), |url, b| {
            if b.is_null() {
                Ok(None)
            } else {
                block_info(&b)
                    .map(Some)
                    .ok_or_else(|| format!("{url} returned unexpected reply to eth_getBlockByHash"))
            }
        })
    }

    fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
        self.request_validated("eth_getBlockByHash", json!([hash, false]), |url, b| {
            if b.is_null() {
                Ok(None)
            } else if b.is_object() {
                Ok(Some(b))
            } else {
                Err(format!("{url} returned unexpected reply to eth_getBlockByHash"))
            }
        })
    }

    fn get_proof(&self, address: &[u8; 20], keys: &[[u8; 32]], block_number: u64) -> Result<Value, String> {
        let keys_hex: Vec<String> = keys.iter().map(|k| hex0x(k)).collect();
        self.request_validated(
            "eth_getProof",
            json!([hex0x(address), keys_hex, format!("0x{block_number:x}")]),
            |url, r| {
                if r.is_null() || !r.is_object() {
                    return Err(format!("{url} returned null for eth_getProof"));
                }
                Ok(r)
            },
        )
    }

    fn logs(&self, address: &[u8; 20], topic0: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        self.request_validated(
            "eth_getLogs",
            json!([{ "address": hex0x(address), "topics": [hex0x(topic0)], "fromBlock": format!("0x{from:x}"), "toBlock": format!("0x{to:x}") }]),
            |url, r| {
                r.as_array()
                    .cloned()
                    .ok_or_else(|| format!("{url} answered eth_getLogs without a list"))
            },
        )
    }

    fn code_len(&self, address: &[u8; 20]) -> Result<usize, String> {
        self.request_validated("eth_getCode", json!([hex0x(address), "latest"]), |url, r| {
            let s = r.as_str().ok_or_else(|| format!("{url} returned non-hex reply to eth_getCode"))?;
            hex_bytes(s)
                .map(|b| b.len())
                .map_err(|e| format!("{url} returned non-hex reply to eth_getCode: {e}"))
        })
    }

    fn chain_id(&self) -> Result<u64, String> {
        self.request_validated("eth_chainId", json!([]), |url, r| {
            quantity(&r).ok_or_else(|| format!("{url} returned unexpected reply to eth_chainId"))
        })
    }

    fn history(&self, address: &[u8; 20]) -> Result<(u64, u128), String> {
        let sent = self.request_validated("eth_getTransactionCount", json!([hex0x(address), "latest"]), |url, r| {
            quantity(&r).ok_or_else(|| format!("{url} returned unexpected reply to eth_getTransactionCount"))
        })?;
        let balance = self.request_validated("eth_getBalance", json!([hex0x(address), "latest"]), |url, b| {
            u128::from_str_radix(b.as_str().unwrap_or("").trim_start_matches("0x"), 16)
                .map_err(|_| format!("{url} returned unexpected reply to eth_getBalance"))
        })?;
        Ok((sent, balance))
    }
}

/// Plain error when `eth_rpc_module` isn't loaded in Basecamp.
pub const LOGOS_ETH_NOT_LOADED: &str =
    "The Logos Ethereum module isn't loaded in Basecamp: install and load eth_rpc_module, or choose JSON-RPC in Settings";
/// Default timeout for `eth_rpc_module` SDK calls.
pub const ETH_MODULE_TIMEOUT_DEFAULT: Duration = Duration::from_secs(10);
/// Extended timeout for heavy `eth_rpc_module` reads (`eth_getLogs` and `eth_getProof`).
pub const ETH_MODULE_TIMEOUT_HEAVY: Duration = Duration::from_secs(20);

/// Timeout budget for one JSON-RPC method sent through `eth_rpc_module.raw_rpc`.
pub fn eth_module_timeout(rpc_method: &str) -> Duration {
    match rpc_method {
        "eth_getLogs" | "eth_getProof" => ETH_MODULE_TIMEOUT_HEAVY,
        _ => ETH_MODULE_TIMEOUT_DEFAULT,
    }
}

/// Failure kinds returned by the `eth_rpc_module` transport and envelope parser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EthModuleFail {
    /// `eth_rpc_module` is not loaded in Basecamp.
    NotLoaded,
    /// `eth_rpc_module` answered `code: "unknown_chain"`.
    UnknownChain { chain_id: Option<u64>, message: String },
    /// Upstream JSON-RPC error (`code: "rpc"`), e.g. revert, block range too large, unknown method.
    Rpc { code: Option<i64>, message: String },
    /// SDK call or upstream timed out.
    Timeout,
    /// Other module/upstream/dispatch/parse failure (never a raw JSON envelope).
    Upstream { code: Option<String>, message: String },
}

impl EthModuleFail {
    /// Formats a failure for a specific JSON-RPC method, keeping reverts and span limits in the
    /// same plain shape `JsonRpc` uses and never leaking raw JSON envelopes.
    pub fn format_for_method(&self, chain_id: u64, rpc_method: &str) -> String {
        match self {
            EthModuleFail::NotLoaded => LOGOS_ETH_NOT_LOADED.to_owned(),
            EthModuleFail::UnknownChain { chain_id: reported, .. } => format!(
                "Chain {} isn't configured in the Logos Ethereum module; set its endpoint in the Ethereum RPC app (eth_rpc_ui), or choose JSON-RPC in Settings",
                reported.unwrap_or(chain_id)
            ),
            EthModuleFail::Timeout => format!(
                "The Logos Ethereum module did not answer in time ({rpc_method}); try again, or choose JSON-RPC in Settings"
            ),
            EthModuleFail::Rpc { message, .. } => format!(
                "Logos Ethereum module refused {rpc_method}: {}",
                shorten_provider_message(message)
            ),
            EthModuleFail::Upstream { message, .. } => {
                let short = shorten_provider_message(message);
                if short.is_empty() {
                    format!(
                        "The Logos Ethereum module failed on {rpc_method}; try again, or choose JSON-RPC in Settings"
                    )
                } else {
                    format!("The Logos Ethereum module failed on {rpc_method}: {short}")
                }
            }
        }
    }

    pub fn is_pruned_proof(&self) -> bool {
        match self {
            EthModuleFail::Rpc { message, .. } | EthModuleFail::Upstream { message, .. } => {
                is_pruned_proof_error(message)
            }
            _ => false,
        }
    }
}

/// Whether an error string is a setup problem on `eth_rpc_module` (not loaded or chain not configured),
/// so contract probes do not mistake it for a missing contract method.
pub fn is_eth_module_setup_error(err: &str) -> bool {
    let s = err.to_ascii_lowercase();
    s.contains("isn't loaded in basecamp") || s.contains("isn't configured in the logos ethereum module")
}

/// Whether a provider's `eth_getProof` error means it does not keep historical state (pruned node).
pub fn is_pruned_proof_error(err: &str) -> bool {
    let s = err.to_ascii_lowercase();
    [
        "missing trie node",
        "pruned",
        "state is not available",
        "state not available",
        "no state available",
        "historical state",
        "distance to target block exceeds",
        "exceeds maximum proof window",
        "old data not available",
        "block is too old",
        "trie node",
        "history has been pruned",
        "does not keep historical state",
    ]
    .iter()
    .any(|k| s.contains(k))
}

/// Shortens an upstream provider error to one plain line and strips any raw JSON envelope.
pub fn shorten_provider_message(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let unwrapped = if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(obj) = v.as_object() {
                let inner = obj
                    .get("error")
                    .and_then(|e| {
                        e.as_str()
                            .or_else(|| e.get("message").and_then(Value::as_str))
                    })
                    .or_else(|| obj.get("message").and_then(Value::as_str))
                    .unwrap_or("upstream error");
                let data = obj
                    .get("data")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|d| !d.is_empty() && !inner.contains(d));
                match data {
                    Some(d) => format!("{inner}: {d}"),
                    None => inner.to_owned(),
                }
            } else {
                trimmed.to_owned()
            }
        } else {
            trimmed.to_owned()
        }
    } else {
        trimmed.to_owned()
    };
    let collapsed: String = unwrapped.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_CHARS: usize = 200;
    if collapsed.chars().count() <= MAX_CHARS {
        collapsed
    } else {
        let cut: String = collapsed.chars().take(MAX_CHARS - 1).collect();
        format!("{}…", cut.trim_end())
    }
}

fn strip_rpc_prefix(s: &str) -> (Option<i64>, String) {
    let trimmed = s.trim();
    if let Some(rest) = trimmed
        .strip_prefix("rpc error ")
        .or_else(|| trimmed.strip_prefix("RPC error "))
    {
        if let Some((code_str, msg)) = rest.split_once(": ") {
            if let Ok(code) = code_str.trim().parse::<i64>() {
                return (Some(code), msg.trim().to_owned());
            }
        }
    }
    (None, trimmed.to_owned())
}

fn extract_chain_id_from_error(s: &str) -> Option<u64> {
    let lower = s.to_ascii_lowercase();
    let idx = lower.find("chain ")?;
    let after = &s[idx + 6..];
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u64>().ok()
    }
}

/// Parses one `eth_rpc_module` reply envelope (either the module's reply text/JSON directly,
/// double-serialised JSON text from Basecamp, or a `logosctl call` wrapper from fixtures).
pub fn parse_eth_module_envelope(raw: &Value) -> Result<Value, EthModuleFail> {
    let inner_val: Value = if let Some(status) = raw.get("status").and_then(Value::as_str) {
        if raw.get("ok").is_none() {
            if status == "error" {
                let code = raw.get("code").and_then(Value::as_str);
                let nested_code = raw.get("error").and_then(|e| e.get("code")).and_then(Value::as_str);
                let nested_msg = raw.get("error").and_then(|e| e.get("message")).and_then(Value::as_str);
                let top_msg = raw.get("message").and_then(Value::as_str);
                if matches!(code, Some("MODULE_NOT_LOADED"))
                    || top_msg.is_some_and(|m| m.contains("is not loaded"))
                {
                    return Err(EthModuleFail::NotLoaded);
                }
                let msg = nested_msg.or(top_msg).unwrap_or("module call failed");
                return Err(EthModuleFail::Upstream {
                    code: nested_code.or(code).map(str::to_owned),
                    message: shorten_provider_message(msg),
                });
            }
            raw.get("result").cloned().unwrap_or(Value::Null)
        } else {
            raw.clone()
        }
    } else {
        raw.clone()
    };

    let mut val = inner_val;
    for _ in 0..2 {
        match val.as_str().map(serde_json::from_str::<Value>) {
            Some(Ok(parsed)) => val = parsed,
            _ => break,
        }
    }

    let Some(obj) = val.as_object() else {
        return Err(EthModuleFail::Upstream {
            code: Some("bad_reply".into()),
            message: "unexpected non-JSON reply from Logos Ethereum module".into(),
        });
    };

    match obj.get("ok").and_then(Value::as_bool) {
        Some(true) => {
            if let Some(res) = obj.get("result") {
                Ok(res.clone())
            } else {
                Ok(val)
            }
        }
        Some(false) => {
            let code = obj.get("code").and_then(Value::as_str);
            let raw_err = obj
                .get("error")
                .and_then(Value::as_str)
                .or_else(|| obj.get("message").and_then(Value::as_str))
                .unwrap_or("unknown error");
            let combined = match obj.get("data").filter(|d| !d.is_null()) {
                Some(Value::String(d)) if !d.trim().is_empty() && !raw_err.contains(d.trim()) => {
                    format!("{raw_err}: {}", d.trim())
                }
                _ => raw_err.to_owned(),
            };
            match code {
                Some("unknown_chain") => Err(EthModuleFail::UnknownChain {
                    chain_id: extract_chain_id_from_error(&combined),
                    message: shorten_provider_message(&combined),
                }),
                Some("rpc") => {
                    let (rpc_code, msg) = strip_rpc_prefix(&combined);
                    Err(EthModuleFail::Rpc {
                        code: rpc_code,
                        message: shorten_provider_message(&msg),
                    })
                }
                Some("timeout") => Err(EthModuleFail::Timeout),
                _ => {
                    let lower = combined.to_ascii_lowercase();
                    if lower.contains("timed out") || lower.contains("timeout") {
                        Err(EthModuleFail::Timeout)
                    } else {
                        Err(EthModuleFail::Upstream {
                            code: code.map(str::to_owned),
                            message: shorten_provider_message(&combined),
                        })
                    }
                }
            }
        }
        None => Err(EthModuleFail::Upstream {
            code: Some("bad_reply".into()),
            message: "unexpected reply from Logos Ethereum module".into(),
        }),
    }
}

/// Classifies a `PluginCallFailed` message from `LogosModuleSDK` calling `eth_rpc_module`,
/// mirroring `wallet.rs` `classify_transport_fail`.
pub fn classify_eth_transport_fail(message: &str) -> EthModuleFail {
    let parsed = serde_json::from_str::<Value>(message).ok();
    let code = parsed.as_ref().and_then(|v| v["code"].as_str());
    let msg = parsed.as_ref().and_then(|v| v["message"].as_str()).unwrap_or(message);
    let said = code.unwrap_or(message);
    if [
        "object_unavailable",
        "Module not connected",
        "Module source unavailable",
        "no listener",
        "MODULE_NOT_LOADED",
        "is not loaded",
        "Failed to create protocol client",
    ]
    .iter()
    .any(|c| said.contains(c) || msg.contains(c))
    {
        return EthModuleFail::NotLoaded;
    }
    let lower_said = said.to_ascii_lowercase();
    let lower_msg = msg.to_ascii_lowercase();
    if lower_said.contains("timeout")
        || lower_said.contains("timed out")
        || lower_msg.contains("timeout")
        || lower_msg.contains("timed out")
    {
        return EthModuleFail::Timeout;
    }
    if msg.trim().is_empty() || msg.starts_with("lp_invoke failed") {
        return EthModuleFail::Timeout;
    }
    EthModuleFail::Upstream {
        code: code.map(str::to_owned),
        message: shorten_provider_message(msg),
    }
}

/// Maps `logos_rust_sdk::LogosError` from an `eth_rpc_module` call to [`EthModuleFail`].
pub fn classify_eth_sdk_error(err: logos_rust_sdk::LogosError) -> EthModuleFail {
    match err {
        logos_rust_sdk::LogosError::PluginCallFailed { message, .. } => classify_eth_transport_fail(&message),
        logos_rust_sdk::LogosError::InvalidTimeout { .. } => EthModuleFail::Timeout,
        logos_rust_sdk::LogosError::JsonError(m) => EthModuleFail::Upstream {
            code: Some("bad_reply".into()),
            message: shorten_provider_message(&m),
        },
        logos_rust_sdk::LogosError::Other(m) => classify_eth_transport_fail(&m),
        _ => EthModuleFail::NotLoaded,
    }
}

/// Transport to Basecamp's `eth_rpc_module` core module.
pub trait EthModuleTransport: Send + Sync {
    /// Calls `eth_rpc_module.raw_rpc(chain_id, method, params_json)` and parses its envelope.
    fn raw_rpc(&self, chain_id: u64, method: &str, params: &Value) -> Result<Value, EthModuleFail>;
    /// Calls another method on `eth_rpc_module` (`verified_proxy_status`, `config_status`, `block_number`, …)
    /// and parses its envelope.
    fn call_module(&self, method: &str, args: &Value) -> Result<Value, EthModuleFail> {
        let _ = (method, args);
        Err(EthModuleFail::NotLoaded)
    }
}

#[cfg(not(test))]
pub struct SdkEthModuleTransport;

#[cfg(not(test))]
impl EthModuleTransport for SdkEthModuleTransport {
    fn raw_rpc(&self, chain_id: u64, method: &str, params: &Value) -> Result<Value, EthModuleFail> {
        use logos_rust_sdk::LogosModuleSDK;
        let args = json!([chain_id, method, params.to_string()]);
        let raw = LogosModuleSDK::new()
            .plugin("eth_rpc_module")
            .call_json_with_timeout("raw_rpc", &args, eth_module_timeout(method))
            .map_err(classify_eth_sdk_error)?;
        parse_eth_module_envelope(&raw)
    }

    fn call_module(&self, method: &str, args: &Value) -> Result<Value, EthModuleFail> {
        use logos_rust_sdk::LogosModuleSDK;
        let raw = LogosModuleSDK::new()
            .plugin("eth_rpc_module")
            .call_json_with_timeout(method, args, ETH_MODULE_TIMEOUT_DEFAULT)
            .map_err(classify_eth_sdk_error)?;
        parse_eth_module_envelope(&raw)
    }
}

#[cfg(test)]
pub struct UnloadedEthModuleTransport;

#[cfg(test)]
impl EthModuleTransport for UnloadedEthModuleTransport {
    fn raw_rpc(&self, _chain_id: u64, _method: &str, _params: &Value) -> Result<Value, EthModuleFail> {
        Err(EthModuleFail::NotLoaded)
    }

    fn call_module(&self, _method: &str, _args: &Value) -> Result<Value, EthModuleFail> {
        Err(EthModuleFail::NotLoaded)
    }
}

/// Default transport: real `LogosModuleSDK` outside tests, unloaded stand-in in tests.
pub fn default_eth_module_transport() -> std::sync::Arc<dyn EthModuleTransport> {
    #[cfg(not(test))]
    {
        std::sync::Arc::new(SdkEthModuleTransport)
    }
    #[cfg(test)]
    {
        std::sync::Arc::new(UnloadedEthModuleTransport)
    }
}

/// Verified proxy state reported by `eth_rpc_module.verified_proxy_status(chain_id)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifiedProxyState {
    On,
    RequiredNotReady,
    Off,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedProxyInfo {
    pub state: VerifiedProxyState,
    pub mode: String,
    pub usable: bool,
    pub blocking: bool,
    pub message: String,
}

pub fn parse_verified_proxy_status(v: &Value) -> VerifiedProxyInfo {
    let mode = v["mode"].as_str().unwrap_or("off").to_owned();
    let usable = v["usable"].as_bool().unwrap_or(false);
    let blocking = v["blocking"].as_bool().unwrap_or(false);
    let message = v["message"].as_str().unwrap_or("").to_owned();
    let state = match mode.as_str() {
        "required" if usable => VerifiedProxyState::On,
        "required" => VerifiedProxyState::RequiredNotReady,
        "off" => VerifiedProxyState::Off,
        _ if usable => VerifiedProxyState::On,
        _ => VerifiedProxyState::Unknown,
    };
    VerifiedProxyInfo { state, mode, usable, blocking, message }
}

/// Tracks whether `eth_rpc_module.init_defaults()` has succeeded for the current module session.
///
/// The lock is never held across a transport call (take, read, drop, call, take, set).
/// `epoch` bumps on every `reset()` (including when a call reports `NotLoaded`) so any cached
/// `verified_proxy_status` from an earlier session is automatically invalidated.
#[derive(Default)]
pub struct EthModuleInitState {
    inner: std::sync::Mutex<(bool, u64)>,
}

impl EthModuleInitState {
    pub fn new() -> Self {
        Self { inner: std::sync::Mutex::new((false, 0)) }
    }

    /// Current session epoch (incremented on every `reset()`).
    pub fn epoch(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).1
    }

    /// Clears the "done" mark and bumps the session epoch so the next `eth_rpc_module` call runs
    /// `init_defaults()` and re-probes `verified_proxy_status` first (called after
    /// `set_eth_source("logos_module")` or after a call fails with `NotLoaded`).
    pub fn reset(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.0 = false;
        g.1 = g.1.wrapping_add(1);
    }

    #[cfg(test)]
    pub fn is_done(&self) -> bool {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).0
    }

    /// Calls `eth_rpc_module.init_defaults()` (no arguments) before the first other call on
    /// `transport`. Never holds the lock across the call. An `init_defaults` error does not stop
    /// the caller's read; only a successful reply (`Ok`, whether `applied` is `true` or `false`)
    /// marks initialization done.
    pub fn ensure_initialized(&self, transport: &dyn EthModuleTransport) {
        let already_done = {
            let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            g.0
        };
        if already_done {
            return;
        }
        if transport.call_module("init_defaults", &json!([])).is_ok() {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            g.0 = true;
        }
    }

    /// Clears the "done" mark when a transport call reports `NotLoaded`, so once `eth_rpc_module`
    /// is installed or loaded again the next call runs `init_defaults()` first.
    pub fn note_result<T>(&self, res: &Result<T, EthModuleFail>) {
        if matches!(res, Err(EthModuleFail::NotLoaded)) {
            self.reset();
        }
    }
}

pub fn probe_verified_proxy(transport: &dyn EthModuleTransport, chain_id: u64) -> VerifiedProxyState {
    match transport.call_module("verified_proxy_status", &json!([chain_id])) {
        Ok(v) => parse_verified_proxy_status(&v).state,
        Err(_) => VerifiedProxyState::Unknown,
    }
}

/// Ensures `init_defaults()` has run, then reads `verified_proxy_status(chain_id)`.
/// Returns `(state, cacheable)` where `cacheable` is `true` ONLY when `verified_proxy_status`
/// succeeded (never caching `Unknown` across transient timeouts, 5xx/upstream errors, or NotLoaded).
pub fn probe_verified_proxy_with_init(
    transport: &dyn EthModuleTransport,
    init: &EthModuleInitState,
    chain_id: u64,
) -> (VerifiedProxyState, bool) {
    init.ensure_initialized(transport);
    let res = transport.call_module("verified_proxy_status", &json!([chain_id]));
    init.note_result(&res);
    match res {
        Ok(v) => (parse_verified_proxy_status(&v).state, true),
        Err(_) => (VerifiedProxyState::Unknown, false),
    }
}

/// Read-only status of `eth_rpc_module` for one chain (returned by `eth_module_status()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EthModuleStatus {
    pub chain_id: u64,
    pub loaded: bool,
    pub chain_configured: bool,
    pub verified_proxy: Option<bool>,
    pub verified_proxy_mode: Option<String>,
    pub verified_proxy_usable: bool,
    pub head_block: Option<u64>,
    pub status: &'static str,
    pub summary: String,
    pub detail: Option<String>,
    pub error: Option<String>,
}

impl EthModuleStatus {
    pub fn to_json(&self) -> Value {
        json!({
            "chain_id": self.chain_id,
            "loaded": self.loaded,
            "chain_configured": self.chain_configured,
            "verified_proxy": self.verified_proxy,
            "verified_proxy_mode": self.verified_proxy_mode,
            "verified_proxy_usable": self.verified_proxy_usable,
            "head_block": self.head_block,
            "status": self.status,
            "summary": self.summary,
            "detail": self.detail,
            "error": self.error,
        })
    }
}

/// Probes `eth_rpc_module` for `chain_id`: seeds defaults via `init_defaults()`, then checks
/// whether it is loaded, chain configured, verified proxy on or off, and the head block it reads.
pub fn probe_eth_module_status(transport: &dyn EthModuleTransport, chain_id: u64) -> EthModuleStatus {
    let init = EthModuleInitState::new();
    probe_eth_module_status_with_init(transport, &init, chain_id)
}

/// Like [`probe_eth_module_status`], sharing `init` with [`LogosEthModule`] across the process.
pub fn probe_eth_module_status_with_init(
    transport: &dyn EthModuleTransport,
    init: &EthModuleInitState,
    chain_id: u64,
) -> EthModuleStatus {
    init.ensure_initialized(transport);
    let cfg_res = transport.call_module("config_status", &json!([]));
    init.note_result(&cfg_res);
    let cfg = match cfg_res {
        Ok(v) => v,
        Err(EthModuleFail::NotLoaded) => {
            let msg = LOGOS_ETH_NOT_LOADED.to_owned();
            return EthModuleStatus {
                chain_id,
                loaded: false,
                chain_configured: false,
                verified_proxy: None,
                verified_proxy_mode: None,
                verified_proxy_usable: false,
                head_block: None,
                status: "not_loaded",
                summary: "Not loaded in Basecamp".to_owned(),
                detail: Some(msg.clone()),
                error: Some(msg),
            };
        }
        Err(e) => {
            let msg = e.format_for_method(chain_id, "config_status");
            return EthModuleStatus {
                chain_id,
                loaded: true,
                chain_configured: false,
                verified_proxy: None,
                verified_proxy_mode: None,
                verified_proxy_usable: false,
                head_block: None,
                status: "error",
                summary: "Loaded · could not read configuration".to_owned(),
                detail: Some(msg.clone()),
                error: Some(msg),
            };
        }
    };

    let configured = cfg["chains"].as_array().is_some_and(|chains| {
        chains.iter().any(|c| {
            c["chainId"].as_u64() == Some(chain_id)
                && c["state"].as_str() == Some("configured")
                && c["enabled"].as_bool() != Some(false)
        })
    });

    let vp_res = transport.call_module("verified_proxy_status", &json!([chain_id]));
    init.note_result(&vp_res);
    let vp = vp_res.ok().map(|v| parse_verified_proxy_status(&v));
    let verified_proxy = vp.as_ref().map(|info| matches!(info.state, VerifiedProxyState::On));
    let verified_proxy_mode = vp.as_ref().map(|info| info.mode.clone());
    let verified_proxy_usable = vp.as_ref().is_some_and(|info| info.usable);
    let vp_label = match vp.as_ref().map(|i| i.state) {
        Some(VerifiedProxyState::On) => "verified proxy on",
        Some(VerifiedProxyState::RequiredNotReady) => "verified proxy required (not ready)",
        Some(VerifiedProxyState::Off) => "verified proxy off",
        _ => "verified proxy unknown",
    };

    if !configured {
        let msg = EthModuleFail::UnknownChain {
            chain_id: Some(chain_id),
            message: format!("no configuration for chain {chain_id}"),
        }
        .format_for_method(chain_id, "config_status");
        return EthModuleStatus {
            chain_id,
            loaded: true,
            chain_configured: false,
            verified_proxy,
            verified_proxy_mode,
            verified_proxy_usable,
            head_block: None,
            status: "unconfigured",
            summary: format!("Loaded · chain {chain_id} not configured"),
            detail: Some(msg.clone()),
            error: Some(msg),
        };
    }

    let bn_res = transport.call_module("block_number", &json!([chain_id]));
    init.note_result(&bn_res);
    match bn_res {
        Ok(v) => match quantity(&v) {
            Some(head) => EthModuleStatus {
                chain_id,
                loaded: true,
                chain_configured: true,
                verified_proxy,
                verified_proxy_mode,
                verified_proxy_usable,
                head_block: Some(head),
                status: "ready",
                summary: format!(
                    "Loaded · chain {chain_id} configured · {vp_label} · head block {}",
                    util::format_amount(u128::from(head), 0)
                ),
                detail: None,
                error: None,
            },
            None => {
                let msg = "The Logos Ethereum module returned an unreadable block number".to_owned();
                EthModuleStatus {
                    chain_id,
                    loaded: true,
                    chain_configured: true,
                    verified_proxy,
                    verified_proxy_mode,
                    verified_proxy_usable,
                    head_block: None,
                    status: "error",
                    summary: format!("Loaded · chain {chain_id} configured · {vp_label} · could not read head block"),
                    detail: Some(msg.clone()),
                    error: Some(msg),
                }
            }
        },
        Err(EthModuleFail::UnknownChain { .. }) => {
            let msg = EthModuleFail::UnknownChain {
                chain_id: Some(chain_id),
                message: format!("no configuration for chain {chain_id}"),
            }
            .format_for_method(chain_id, "block_number");
            EthModuleStatus {
                chain_id,
                loaded: true,
                chain_configured: false,
                verified_proxy,
                verified_proxy_mode,
                verified_proxy_usable,
                head_block: None,
                status: "unconfigured",
                summary: format!("Loaded · chain {chain_id} not configured"),
                detail: Some(msg.clone()),
                error: Some(msg),
            }
        }
        Err(e) => {
            let msg = e.format_for_method(chain_id, "block_number");
            EthModuleStatus {
                chain_id,
                loaded: true,
                chain_configured: true,
                verified_proxy,
                verified_proxy_mode,
                verified_proxy_usable,
                head_block: None,
                status: "error",
                summary: format!("Loaded · chain {chain_id} configured · {vp_label} · could not read head block"),
                detail: Some(msg.clone()),
                error: Some(msg),
            }
        }
    }
}

/// The Logos Ethereum core module (`eth_rpc_module` with optional `verified_proxy`), wired via
/// [`EthModuleTransport`].
pub struct LogosEthModule {
    pub chain_id: u64,
    transport: std::sync::Arc<dyn EthModuleTransport>,
    verified_proxy: VerifiedProxyState,
    init: std::sync::Arc<EthModuleInitState>,
}

impl LogosEthModule {
    /// Creates a source for `chain_id`, calling `init_defaults()` and `verified_proxy_status(chain_id)`.
    pub fn new(chain_id: u64, transport: std::sync::Arc<dyn EthModuleTransport>) -> Self {
        let init = std::sync::Arc::new(EthModuleInitState::new());
        let (verified_proxy, _) = probe_verified_proxy_with_init(transport.as_ref(), &init, chain_id);
        Self { chain_id, transport, verified_proxy, init }
    }

    /// Creates a source with a pre-read `verified_proxy` state and its own initialization state.
    pub fn with_verified_proxy(
        chain_id: u64,
        transport: std::sync::Arc<dyn EthModuleTransport>,
        verified_proxy: VerifiedProxyState,
    ) -> Self {
        Self::with_state(chain_id, transport, verified_proxy, std::sync::Arc::new(EthModuleInitState::new()))
    }

    /// Creates a source sharing a process-wide [`EthModuleInitState`].
    pub fn with_state(
        chain_id: u64,
        transport: std::sync::Arc<dyn EthModuleTransport>,
        verified_proxy: VerifiedProxyState,
        init: std::sync::Arc<EthModuleInitState>,
    ) -> Self {
        Self { chain_id, transport, verified_proxy, init }
    }

    fn raw_checked(&self, method: &str, params: &Value) -> Result<Value, EthModuleFail> {
        self.init.ensure_initialized(self.transport.as_ref());
        let res = self.transport.raw_rpc(self.chain_id, method, params);
        self.init.note_result(&res);
        res
    }

    fn raw(&self, method: &str, params: Value) -> Result<Value, String> {
        self.raw_checked(method, &params)
            .map_err(|f| f.format_for_method(self.chain_id, method))
    }
}

impl EthSource for LogosEthModule {
    fn describe(&self) -> String {
        match self.verified_proxy {
            VerifiedProxyState::On => "Logos Ethereum module (verified proxy on)".to_owned(),
            VerifiedProxyState::RequiredNotReady => "Logos Ethereum module (verified proxy required, not ready)".to_owned(),
            VerifiedProxyState::Off => "Logos Ethereum module (verified proxy off)".to_owned(),
            VerifiedProxyState::Unknown => "Logos Ethereum module".to_owned(),
        }
    }

    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let r = self.raw("eth_call", json!([{ "to": hex0x(to), "data": hex0x(data) }, "latest"]))?;
        let s = r.as_str().ok_or_else(|| "Logos Ethereum module returned non-hex reply to eth_call".to_owned())?;
        hex_bytes(s)
    }

    fn call_from(&self, from: &[u8; 20], to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let r = self.raw("eth_call", json!([{ "from": hex0x(from), "to": hex0x(to), "data": hex0x(data) }, "latest"]))?;
        let s = r.as_str().ok_or_else(|| "Logos Ethereum module returned non-hex reply to eth_call".to_owned())?;
        hex_bytes(s)
    }

    fn block(&self, tag: &str) -> Result<BlockInfo, String> {
        let b = self.raw("eth_getBlockByNumber", json!([tag, false]))?;
        block_info(&b).ok_or_else(|| format!("Logos Ethereum module has no {tag} block"))
    }

    fn block_by_hash(&self, hash: &str) -> Result<Option<BlockInfo>, String> {
        let b = self.raw("eth_getBlockByHash", json!([hash, false]))?;
        if b.is_null() {
            Ok(None)
        } else {
            block_info(&b)
                .map(Some)
                .ok_or_else(|| "Logos Ethereum module returned unexpected reply to eth_getBlockByHash".to_owned())
        }
    }

    fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
        let b = self.raw("eth_getBlockByHash", json!([hash, false]))?;
        if b.is_null() {
            Ok(None)
        } else if b.is_object() {
            Ok(Some(b))
        } else {
            Err("Logos Ethereum module returned unexpected reply to eth_getBlockByHash".to_owned())
        }
    }

    fn get_proof(&self, address: &[u8; 20], keys: &[[u8; 32]], block_number: u64) -> Result<Value, String> {
        let keys_hex: Vec<String> = keys.iter().map(|k| hex0x(k)).collect();
        let params = json!([hex0x(address), keys_hex, format!("0x{block_number:x}")]);
        let r = match self.raw_checked("eth_getProof", &params) {
            Ok(v) => v,
            Err(fail) if fail.is_pruned_proof() => {
                let raw_msg = match &fail {
                    EthModuleFail::Rpc { message, .. } | EthModuleFail::Upstream { message, .. } => {
                        shorten_provider_message(message)
                    }
                    _ => String::new(),
                };
                return Err(format!(
                    "The Logos Ethereum module's provider does not keep historical state for storage proofs ({raw_msg}). Choose JSON-RPC in Settings and set an archive endpoint under \"RPC for storage proofs\" (or set an archive endpoint for chain {} in the Ethereum RPC app (eth_rpc_ui)).",
                    self.chain_id
                ));
            }
            Err(fail) => return Err(fail.format_for_method(self.chain_id, "eth_getProof")),
        };
        if r.is_null() {
            return Err("Logos Ethereum module returned null for eth_getProof".to_owned());
        }
        Ok(r)
    }

    fn logs(&self, address: &[u8; 20], topic0: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        let r = self.raw(
            "eth_getLogs",
            json!([{ "address": hex0x(address), "topics": [hex0x(topic0)], "fromBlock": format!("0x{from:x}"), "toBlock": format!("0x{to:x}") }]),
        )?;
        r.as_array()
            .cloned()
            .ok_or_else(|| "Logos Ethereum module answered eth_getLogs without a list".to_owned())
    }

    fn code_len(&self, address: &[u8; 20]) -> Result<usize, String> {
        let r = self.raw("eth_getCode", json!([hex0x(address), "latest"]))?;
        let s = r.as_str().ok_or_else(|| "Logos Ethereum module returned non-hex reply to eth_getCode".to_owned())?;
        Ok(hex_bytes(s)?.len())
    }

    fn chain_id(&self) -> Result<u64, String> {
        quantity(&self.raw("eth_chainId", json!([]))?).ok_or_else(|| "no chain id".to_owned())
    }

    fn history(&self, address: &[u8; 20]) -> Result<(u64, u128), String> {
        let sent = quantity(&self.raw("eth_getTransactionCount", json!([hex0x(address), "latest"]))?)
            .ok_or("no transaction count")?;
        let b = self.raw("eth_getBalance", json!([hex0x(address), "latest"]))?;
        let balance = u128::from_str_radix(b.as_str().unwrap_or("").trim_start_matches("0x"), 16)
            .map_err(|_| "no balance".to_owned())?;
        Ok((sent, balance))
    }
}

// ── ABI ─────────────────────────────────────────────────────────────────

pub fn word_address(a: &[u8; 20]) -> [u8; 32] {
    let mut w = [0u8; 32];
    w[12..].copy_from_slice(a);
    w
}

pub fn word_u64(v: u64) -> [u8; 32] {
    let mut w = [0u8; 32];
    w[24..].copy_from_slice(&v.to_be_bytes());
    w
}

/// Call data: selector of `signature`, then the static words.
pub fn calldata(signature: &str, words: &[[u8; 32]]) -> Vec<u8> {
    let mut out = selector(signature).to_vec();
    for w in words {
        out.extend_from_slice(w);
    }
    out
}

pub struct Words<'a>(pub &'a [u8]);

impl Words<'_> {
    pub fn word(&self, i: usize) -> Result<[u8; 32], String> {
        self.0.get(i * 32..i * 32 + 32).map(|s| s.try_into().unwrap()).ok_or_else(|| "short ABI answer".to_owned())
    }
    pub fn boolean(&self, i: usize) -> Result<bool, String> {
        Ok(self.word(i)?[31] != 0)
    }
    pub fn u64(&self, i: usize) -> Result<u64, String> {
        let w = self.word(i)?;
        if w[..24].iter().any(|b| *b != 0) {
            return Err("ABI value above u64".to_owned());
        }
        Ok(u64::from_be_bytes(w[24..].try_into().unwrap()))
    }
    /// A uint256 as decimal text (exact, whatever its size).
    pub fn dec(&self, i: usize) -> Result<String, String> {
        Ok(u256_dec(&self.word(i)?))
    }
    pub fn address(&self, i: usize) -> Result<[u8; 20], String> {
        Ok(self.word(i)?[12..].try_into().unwrap())
    }
    /// A dynamic `uint256[]` whose offset is in head word `i`.
    pub fn dec_array(&self, i: usize) -> Result<Vec<String>, String> {
        let offset = self.u64(i)? as usize;
        if offset % 32 != 0 {
            return Err("misaligned ABI array".to_owned());
        }
        let at = offset / 32;
        let len = self.u64(at)? as usize;
        if len > 64 {
            return Err("ABI array too long".to_owned());
        }
        (0..len).map(|k| self.dec(at + 1 + k)).collect()
    }
}

/// A 256-bit big-endian number as decimal text.
pub fn u256_dec(word: &[u8; 32]) -> String {
    let mut n = *word;
    if n.iter().all(|b| *b == 0) {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    while n.iter().any(|b| *b != 0) {
        let mut rem = 0u32;
        for b in n.iter_mut() {
            let cur = (rem << 8) | *b as u32;
            *b = (cur / 10) as u8;
            rem = cur % 10;
        }
        digits.push(b'0' + rem as u8);
    }
    digits.reverse();
    String::from_utf8(digits).unwrap()
}

/// The `Deposit` event's topic.
pub fn deposit_topic() -> [u8; 32] {
    crate::util::keccak(b"Deposit(address,uint32,bytes32,uint64,bytes32)")
}

/// A `Deposit` log as the RPC returns it.
pub fn parse_deposit_log(log: &Value) -> Result<DepositEvent, String> {
    let topics = log["topics"].as_array().ok_or("a log without topics")?;
    let token_word = crate::util::hex32(topics.get(1).and_then(Value::as_str).ok_or("a Deposit log without its token topic")?)?;
    let data = hex_bytes(log["data"].as_str().unwrap_or_default())?;
    let w = Words(&data);
    Ok(DepositEvent {
        token: token_word[12..].try_into().unwrap(),
        denom_index: u32::try_from(w.u64(0)?).map_err(|_| "a Deposit log's denomination index doesn't fit in u32".to_owned())?,
        commitment: w.word(1)?,
        leaf_index: w.u64(2)?,
        root: w.word(3)?,
        block: quantity(&log["blockNumber"]).ok_or("a log without a block number")?,
        tx: log["transactionHash"].as_str().unwrap_or_default().to_owned(),
    })
}

fn shrink_span(span: u64, err: &str) -> Option<u64> {
    if span <= 1 || !is_span_limit(err) {
        return None;
    }
    if let Some(max_span) = parse_span_limit(err) {
        if max_span < span {
            return Some(max_span.max(1));
        }
    }
    Some((span / 2).max(1))
}

fn all_expected_present(events: &[DepositEvent], expected: u64) -> bool {
    events.len() as u64 >= expected && events.iter().take(expected as usize).enumerate().all(|(i, e)| e.leaf_index == i as u64)
}

/// Whether `cached` and `newest` (each sorted & deduped by `leaf_index`) together hold `0..expected`.
fn all_expected_present_combined(cached: &[DepositEvent], newest: &[DepositEvent], expected: u64) -> bool {
    if ((cached.len() + newest.len()) as u64) < expected {
        return false;
    }
    let (mut i, mut j, mut want) = (0usize, 0usize, 0u64);
    while want < expected {
        match (cached.get(i).map(|e| e.leaf_index), newest.get(j).map(|e| e.leaf_index)) {
            (Some(x), Some(y)) if x == want && y == want => {
                i += 1;
                j += 1;
                want += 1;
            }
            (Some(x), _) if x == want => {
                i += 1;
                want += 1;
            }
            (_, Some(y)) if y == want => {
                j += 1;
                want += 1;
            }
            _ => return false,
        }
    }
    true
}

fn has_leaf_gap(events: &[DepositEvent]) -> bool {
    events.iter().enumerate().any(|(i, e)| e.leaf_index != i as u64)
}

/// Public-data cache file path for one `(chain_id, vault)` pair in the module's data folder.
pub fn vault_cache_path(data_dir: &Path, chain_id: u64, vault: &[u8; 20]) -> PathBuf {
    data_dir.join("vault-logs").join(format!("{chain_id}-{}.json", to_hex(vault)))
}

/// Deletes every cached vault-log file for `chain_id` in `data_dir/vault-logs/` (called when the
/// user changes the Ethereum RPC for that chain, so a cache built on another RPC never sticks).
pub fn clear_vault_caches_for_chain(data_dir: &Path, chain_id: u64) {
    let dir = data_dir.join("vault-logs");
    let prefix = format!("{chain_id}-");
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(s) = name.to_str() {
            if s.starts_with(&prefix) && s.ends_with(".json") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Deletes every cached vault-log file in `data_dir/vault-logs/` (called when switching
/// Ethereum source between direct RPC and `eth_rpc_module`).
pub fn clear_all_vault_caches(data_dir: &Path) {
    let dir = data_dir.join("vault-logs");
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(s) = name.to_str() {
            if s.ends_with(".json") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

struct CachedVault {
    last_block: u64,
    events: Vec<DepositEvent>,
}

/// Optional Merkle root consistency verifier for cached vault `Deposit` events.
pub struct VaultRootCheck<'a> {
    pub cfg_id: [u8; 32],
    pub denoms: &'a dyn Fn(&[u8; 20], u32) -> Option<u128>,
}

/// Rebuilds the vault's Merkle root from `events` (in leaf order `0..events.len()`) and checks
/// that it matches the last event's logged `root`.
pub fn vault_events_root_matches(events: &[DepositEvent], check: &VaultRootCheck<'_>) -> bool {
    if events.is_empty() {
        return true;
    }
    if has_leaf_gap(events) {
        return false;
    }
    let mut leaves = Vec::with_capacity(events.len());
    for ev in events {
        let Some(denom) = (check.denoms)(&ev.token, ev.denom_index) else {
            return false;
        };
        leaves.push(crate::store::deposit_leaf(&check.cfg_id, &ev.token, denom, &ev.commitment));
    }
    let last_idx = leaves.len() - 1;
    let path = crate::relayed::merkle_path(&leaves, last_idx);
    let root = crate::relayed::merkle_root(&leaves[last_idx], last_idx as u64, &path);
    root == events[last_idx].root
}

fn load_vault_cache(
    path: &Path,
    chain_id: u64,
    vault: &[u8; 20],
    from: u64,
    fin: u64,
    root_check: Option<&VaultRootCheck<'_>>,
) -> Option<CachedVault> {
    let v = util::read_json(path)?;
    if v["version"].as_u64()? != 1 {
        return None;
    }
    if v["chain_id"].as_u64()? != chain_id {
        return None;
    }
    if !v["vault"].as_str()?.eq_ignore_ascii_case(&addr_hex(vault)) {
        return None;
    }
    if v["from_block"].as_u64()? != from {
        return None;
    }
    let last_block = v["last_block"].as_u64()?;
    if last_block < from || last_block > fin {
        return None;
    }
    let mut events: Vec<DepositEvent> = v["events"]
        .as_array()?
        .iter()
        .map(DepositEvent::from_json)
        .collect::<Option<Vec<_>>>()?;
    events.retain(|e| e.block >= from && e.block <= last_block && e.block <= fin);
    events.sort_by_key(|e| e.leaf_index);
    events.dedup_by_key(|e| e.leaf_index);
    if has_leaf_gap(&events) {
        let _ = std::fs::remove_file(path);
        return None;
    }
    if let Some(check) = root_check {
        if !vault_events_root_matches(&events, check) {
            let _ = std::fs::remove_file(path);
            return None;
        }
    }
    Some(CachedVault { last_block, events })
}

fn save_vault_cache(path: &Path, chain_id: u64, vault: &[u8; 20], from: u64, last_block: u64, fin: u64, events: &[DepositEvent]) {
    let clamped = last_block.min(fin);
    let safe_events: Vec<Value> = events.iter().filter(|e| e.block >= from && e.block <= clamped && e.block <= fin).map(DepositEvent::to_json).collect();
    let doc = json!({
        "version": 1,
        "chain_id": chain_id,
        "vault": addr_hex(vault),
        "from_block": from,
        "last_block": clamped,
        "events": safe_events,
    });
    let _ = util::write_private(path, doc.to_string().as_bytes());
}

/// Shared vault deposit reader:
/// - adapts immediately to RPC span limits (using stated maxima like Tenderly's 1,400 directly),
/// - reads blocks after `finalized` FIRST (never cached on disk, so a reorg cannot stick, and a
///   fresh deposit after finalized doesn't force scanning every finalized block up to head); when
///   the unfinalized tail needs more than one budget, its partial progress is kept in memory only
///   in `reader.tail_by_vault` and dropped when it completes, when `finalized` moves past it, or
///   when the RPC changes,
/// - stops the finalized scan as soon as cached + newest events together hold `0..expected-1`,
/// - never keeps an incomplete or gapped cache (deletes it if a finalized scan comes up short),
/// - caps each call to `budget` and saves contiguous partial progress before `finalized` so the
///   next call resumes where it stopped.
#[allow(clippy::too_many_arguments)]
pub fn read_vault_deposits(
    eth: &dyn EthSource,
    data_dir: &Path,
    chain_id: u64,
    vault: &[u8; 20],
    from: u64,
    finalized: u64,
    latest: u64,
    expected: u64,
    budget: Duration,
    reader: &mut ReaderState,
) -> Result<DepositRead, String> {
    read_vault_deposits_checked(eth, data_dir, chain_id, vault, from, finalized, latest, expected, budget, reader, None)
}

/// Typed error from a vault deposit or exit log read (`read_vault_deposits_typed`,
/// `sendback::exit_tree_typed`). Distinguishes a short read while fallback providers remain to try
/// (transient outage) from a short read on a user-set RPC with no fallbacks (permanent "choose
/// another RPC" guidance).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultReadError {
    pub message: String,
    pub short_read: bool,
    pub transient: bool,
}

impl VaultReadError {
    pub fn from_eth_err(message: String) -> Self {
        let transient = crate::retry::is_eth_outage(&message);
        Self { message, short_read: false, transient }
    }

    pub fn short_deposits(eth: &dyn EthSource, got: usize, expected: u64, from: u64) -> Self {
        let has_fb = eth.has_fallbacks();
        let message = if has_fb {
            format!(
                "{} returned {got} of the vault's {expected} deposit events (logs from block {from}); trying again",
                eth.describe()
            )
        } else {
            format!(
                "{} returned {got} of the vault's {expected} deposit events (logs from block {from}); its log history may be cut short: choose another Ethereum RPC in Settings",
                eth.describe()
            )
        };
        Self { message, short_read: true, transient: has_fb }
    }
}

/// Like [`read_vault_deposits`], but when `root_check` is `Some`, verifies that any cached
/// finalized file's rebuilt Merkle root matches its last event's logged `root` before trusting it.
#[allow(clippy::too_many_arguments)]
pub fn read_vault_deposits_checked(
    eth: &dyn EthSource,
    data_dir: &Path,
    chain_id: u64,
    vault: &[u8; 20],
    from: u64,
    finalized: u64,
    latest: u64,
    expected: u64,
    budget: Duration,
    reader: &mut ReaderState,
    root_check: Option<&VaultRootCheck<'_>>,
) -> Result<DepositRead, String> {
    read_vault_deposits_typed(
        eth, data_dir, chain_id, vault, from, finalized, latest, expected, budget, reader, root_check,
    )
    .map_err(|e| e.message)
}

/// Typed version of [`read_vault_deposits_checked`], returning [`VaultReadError`] so callers can
/// classify short reads by typed `short_read` / `transient` flags instead of substring matching.
#[allow(clippy::too_many_arguments)]
pub fn read_vault_deposits_typed(
    eth: &dyn EthSource,
    data_dir: &Path,
    chain_id: u64,
    vault: &[u8; 20],
    from: u64,
    finalized: u64,
    latest: u64,
    expected: u64,
    budget: Duration,
    reader: &mut ReaderState,
    root_check: Option<&VaultRootCheck<'_>>,
) -> Result<DepositRead, VaultReadError> {
    let started = Instant::now();
    let cache_path = vault_cache_path(data_dir, chain_id, vault);
    let tail_key = (chain_id, *vault);
    if from > latest {
        reader.tail_by_vault.remove(&tail_key);
        if expected > 0 {
            // Only remove an unverified cache; preserve a root-verified cache when a lagging RPC
            // transiently reports `latest < from`.
            if root_check.is_none() {
                let _ = std::fs::remove_file(&cache_path);
            }
            return Err(VaultReadError::short_deposits(eth, 0, expected, from));
        }
        return Ok(DepositRead::Done(Vec::new()));
    }
    let fin = finalized.min(latest);
    let total_blocks = latest.saturating_sub(from) + 1;
    let (initial_cached_events, initial_last_cached, scan_from) = match load_vault_cache(&cache_path, chain_id, vault, from, fin, root_check) {
        Some(c) => (c.events, Some(c.last_block), c.last_block.saturating_add(1)),
        None => (Vec::new(), None, from),
    };
    let had_verified_cache = initial_last_cached.is_some() && root_check.is_some();
    let cache_verified = |events: &[DepositEvent]| -> bool {
        !has_leaf_gap(events) && root_check.is_none_or(|c| vault_events_root_matches(events, c))
    };
    // When a finalized range comes up short of `expected` (or hits a leaf gap), repair the on-disk
    // cache idempotently: keep ALL verified events and pull `last_block` back to the last verified
    // event's block so the next scan resumes just after it (`last_ev.block + 1`). Never drop a
    // verified event or delete a verified cache file across consecutive short reads.
    let repair_or_delete_cache = || {
        if had_verified_cache {
            if let Some(last_ev) = initial_cached_events.last() {
                if cache_verified(&initial_cached_events) && last_ev.block >= from {
                    let target_block = last_ev.block;
                    if initial_last_cached.is_none_or(|lb| lb > target_block) {
                        save_vault_cache(&cache_path, chain_id, vault, from, target_block, fin, &initial_cached_events);
                    }
                    return;
                }
            }
        }
        let _ = std::fs::remove_file(&cache_path);
    };

    let topic = deposit_topic();
    let _scope = read_scope(eth);
    let primary_key = eth.provider_key();
    let has_fb = eth.has_fallbacks();
    let tail_from = from.max(fin.saturating_add(1));

    loop {
        let mut cached_events = initial_cached_events.clone();
        let mut last_cached = initial_last_cached;
        let mut made_progress = false;
        let mut attempt_providers: Vec<String> = Vec::new();

        // Phase 1: blocks after finalized first, NEVER cached on disk (so a reorg cannot stick, and a
        // fresh deposit after finalized doesn't force scanning every finalized block up to head).
        // When the tail needs more than one budget, keep its progress and events in memory only until
        // the scan finishes, finalized moves past it, or the RPC changes.
        let mut newest_events: Vec<DepositEvent> = Vec::new();
        let mut resumed_tail = false;
        let mut tail_scanned_to: Option<u64> = None;

        if tail_from <= latest && !all_expected_present(&cached_events, expected) {
            let mut start = tail_from;
            if let Some(mut saved) = reader.tail_by_vault.remove(&tail_key) {
                if saved.tail_from <= tail_from && tail_from <= saved.scanned_to && saved.scanned_to <= latest {
                    if tail_from > saved.tail_from {
                        saved.events.retain(|e| e.block >= tail_from);
                    }
                    newest_events = saved.events;
                    tail_scanned_to = Some(saved.scanned_to);
                    start = saved.scanned_to.saturating_add(1);
                    resumed_tail = true;
                }
                // Otherwise finalized moved past the saved tail (`tail_from > saved.scanned_to`) or
                // head/finalized regressed: drop it and start fresh from `tail_from`.
            }

            let mut tail_chunks = 0u64;
            while start <= latest {
                if tail_chunks > 0 && started.elapsed() >= budget {
                    newest_events.sort_by_key(|e| e.leaf_index);
                    newest_events.dedup_by_key(|e| e.leaf_index);
                    if let Some(st) = tail_scanned_to {
                        reader.tail_by_vault.insert(
                            tail_key,
                            TailProgress { tail_from, scanned_to: st, events: newest_events },
                        );
                    }
                    let fin_scanned = last_cached.map_or(0, |lb| lb.saturating_sub(from) + 1);
                    let tail_scanned = tail_scanned_to.map_or(0, |st| st.saturating_sub(tail_from) + 1);
                    let scanned = fin_scanned.saturating_add(tail_scanned).min(total_blocks);
                    return Ok(DepositRead::Reading(ScanProgress {
                        scanned,
                        total: total_blocks,
                        last_block: tail_scanned_to.or(last_cached).unwrap_or(from.saturating_sub(1)),
                        target_block: latest,
                    }));
                }
                // Start each chunk from the currently active provider's working span (primary when
                // healthy, working fallback when primary failed or was marked short in this read).
                let active_key = eth.active_provider();
                let mut chunk_span = reader.span_for(chain_id, &active_key);
                loop {
                    let end = start.saturating_add(chunk_span - 1).min(latest);
                    match eth.logs(vault, &topic, start, end) {
                        Ok(logs) => {
                            for (owner, cap) in eth.provider_spans_snapshot() {
                                reader.record_provider_hard_cap(chain_id, &owner, &primary_key, has_fb, cap);
                            }
                            let used = eth.active_provider();
                            if !attempt_providers.contains(&used) {
                                attempt_providers.push(used.clone());
                            }
                            reader.record_clean_read(chain_id, &used, &primary_key, has_fb);
                            let mut parsed = Vec::with_capacity(logs.len());
                            for log in logs {
                                match parse_deposit_log(&log) {
                                    Ok(ev) => parsed.push(ev),
                                    Err(e) => {
                                        // Never save half-parsed chunk logs; preserve earlier verified tail progress.
                                        if let Some(st) = tail_scanned_to {
                                            newest_events.sort_by_key(|e| e.leaf_index);
                                            newest_events.dedup_by_key(|e| e.leaf_index);
                                            reader.tail_by_vault.insert(
                                                tail_key,
                                                TailProgress { tail_from, scanned_to: st, events: newest_events },
                                            );
                                        }
                                        return Err(VaultReadError::from_eth_err(e));
                                    }
                                }
                            }
                            newest_events.extend(parsed);
                            tail_scanned_to = Some(end);
                            tail_chunks += 1;
                            start = end + 1;
                            break;
                        }
                        Err(e) => {
                            for (owner, cap) in eth.provider_spans_snapshot() {
                                reader.record_provider_hard_cap(chain_id, &owner, &primary_key, has_fb, cap);
                            }
                            if let Some(smaller) = shrink_span(chunk_span, &e) {
                                chunk_span = smaller;
                                let owner = if has_fb {
                                    provider_span_error_owner(&e).unwrap_or_else(|| primary_key.clone())
                                } else {
                                    primary_key.clone()
                                };
                                if parse_span_limit(&e).is_some() {
                                    reader.record_provider_hard_cap(chain_id, &owner, &primary_key, has_fb, smaller);
                                } else {
                                    reader.record_provider_soft_span(chain_id, &owner, &primary_key, has_fb, smaller);
                                }
                                continue;
                            }
                            if let Some(st) = tail_scanned_to {
                                newest_events.sort_by_key(|e| e.leaf_index);
                                newest_events.dedup_by_key(|e| e.leaf_index);
                                reader.tail_by_vault.insert(
                                    tail_key,
                                    TailProgress { tail_from, scanned_to: st, events: newest_events },
                                );
                            }
                            return Err(VaultReadError::from_eth_err(e));
                        }
                    }
                }
            }
            newest_events.sort_by_key(|e| e.leaf_index);
            newest_events.dedup_by_key(|e| e.leaf_index);
        } else {
            reader.tail_by_vault.remove(&tail_key);
        }

        // Phase 2: finalized blocks (cached to disk ONLY after the completeness check below, or
        // mid-scan before finalized if events so far are contiguous). Stop as soon as cached + newest
        // events together hold leaf indices 0..expected-1.
        let mut scanned_finalized = false;
        if scan_from <= fin && !all_expected_present_combined(&cached_events, &newest_events, expected) {
            scanned_finalized = true;
            let mut fin_chunks = 0u64;
            let mut start = scan_from;
            while start <= fin {
                if fin_chunks > 0 && started.elapsed() >= budget {
                    if made_progress {
                        if let Some(lb) = last_cached {
                            if lb < fin && cache_verified(&cached_events) {
                                save_vault_cache(&cache_path, chain_id, vault, from, lb, fin, &cached_events);
                            } else if has_leaf_gap(&cached_events) {
                                repair_or_delete_cache();
                            }
                        }
                    }
                    if resumed_tail {
                        if let Some(st) = tail_scanned_to {
                            reader.tail_by_vault.insert(
                                tail_key,
                                TailProgress { tail_from, scanned_to: st, events: newest_events },
                            );
                        }
                    }
                    let scanned = last_cached.map_or(0, |lb| lb.saturating_sub(from) + 1).min(total_blocks);
                    return Ok(DepositRead::Reading(ScanProgress {
                        scanned,
                        total: total_blocks,
                        last_block: last_cached.unwrap_or(from.saturating_sub(1)),
                        target_block: latest,
                    }));
                }
                // Start each chunk from the currently active provider's own working span.
                let active_key = eth.active_provider();
                let mut chunk_span = reader.span_for(chain_id, &active_key);
                loop {
                    let end = start.saturating_add(chunk_span - 1).min(fin);
                    match eth.logs(vault, &topic, start, end) {
                        Ok(logs) => {
                            for (owner, cap) in eth.provider_spans_snapshot() {
                                reader.record_provider_hard_cap(chain_id, &owner, &primary_key, has_fb, cap);
                            }
                            let used = eth.active_provider();
                            if !attempt_providers.contains(&used) {
                                attempt_providers.push(used.clone());
                            }
                            reader.record_clean_read(chain_id, &used, &primary_key, has_fb);
                            let had = !logs.is_empty();
                            let mut parsed = Vec::with_capacity(logs.len());
                            for log in logs {
                                match parse_deposit_log(&log) {
                                    Ok(ev) => {
                                        if ev.block <= fin {
                                            parsed.push(ev);
                                        }
                                    }
                                    Err(e) => {
                                        // Never advance `last_cached` or save half-parsed chunk logs; preserve
                                        // earlier verified chunks and any in-memory tail progress.
                                        if made_progress {
                                            if let Some(lb) = last_cached {
                                                if lb < fin && cache_verified(&cached_events) {
                                                    save_vault_cache(&cache_path, chain_id, vault, from, lb, fin, &cached_events);
                                                }
                                            }
                                        }
                                        if resumed_tail {
                                            if let Some(st) = tail_scanned_to {
                                                reader.tail_by_vault.insert(
                                                    tail_key,
                                                    TailProgress { tail_from, scanned_to: st, events: newest_events },
                                                );
                                            }
                                        }
                                        return Err(VaultReadError::from_eth_err(e));
                                    }
                                }
                            }
                            cached_events.extend(parsed);
                            if had {
                                cached_events.sort_by_key(|e| e.leaf_index);
                                cached_events.dedup_by_key(|e| e.leaf_index);
                            }
                            last_cached = Some(end);
                            made_progress = true;
                            fin_chunks += 1;
                            start = end + 1;
                            break;
                        }
                        Err(e) => {
                            for (owner, cap) in eth.provider_spans_snapshot() {
                                reader.record_provider_hard_cap(chain_id, &owner, &primary_key, has_fb, cap);
                            }
                            if let Some(smaller) = shrink_span(chunk_span, &e) {
                                chunk_span = smaller;
                                let owner = if has_fb {
                                    provider_span_error_owner(&e).unwrap_or_else(|| primary_key.clone())
                                } else {
                                    primary_key.clone()
                                };
                                if parse_span_limit(&e).is_some() {
                                    reader.record_provider_hard_cap(chain_id, &owner, &primary_key, has_fb, smaller);
                                } else {
                                    reader.record_provider_soft_span(chain_id, &owner, &primary_key, has_fb, smaller);
                                }
                                continue;
                            }
                            if made_progress {
                                if let Some(lb) = last_cached {
                                    if lb < fin && cache_verified(&cached_events) {
                                        save_vault_cache(&cache_path, chain_id, vault, from, lb, fin, &cached_events);
                                    } else if has_leaf_gap(&cached_events) {
                                        repair_or_delete_cache();
                                    }
                                }
                            }
                            if resumed_tail {
                                if let Some(st) = tail_scanned_to {
                                    reader.tail_by_vault.insert(
                                        tail_key,
                                        TailProgress { tail_from, scanned_to: st, events: newest_events },
                                    );
                                }
                            }
                            return Err(VaultReadError::from_eth_err(e));
                        }
                    }
                }
                if all_expected_present_combined(&cached_events, &newest_events, expected) {
                    break;
                }
            }
        }

        // Check completeness BEFORE saving the cache; on a short read, try the next fallback
        // provider for that range before returning any outage/error or touching the cache.
        let mut out = cached_events.clone();
        out.extend(newest_events);
        out.sort_by_key(|e| e.leaf_index);
        out.dedup_by_key(|e| e.leaf_index);
        if (out.len() as u64) < expected || has_leaf_gap(&out) {
            if let Some(short_provider) = attempt_providers.first() {
                if eth.mark_provider_short(short_provider) {
                    reader.tail_by_vault.remove(&tail_key);
                    continue;
                }
            }
            let finalized_came_back_short = scanned_finalized || tail_from > latest || has_leaf_gap(&cached_events);
            if finalized_came_back_short {
                repair_or_delete_cache();
            }
            return Err(VaultReadError::short_deposits(eth, out.len(), expected, from));
        }
        if from <= fin && (made_progress || last_cached.is_none_or(|lb| lb < fin)) && cache_verified(&cached_events) {
            save_vault_cache(&cache_path, chain_id, vault, from, fin, fin, &cached_events);
        }
        return Ok(DepositRead::Done(out));
    }
}

/// Reads all logs matching `topic0` on `address` across `from..=to`, tracking span limits per
/// provider so a fallback provider's smaller limit never shrinks or poisons the primary provider.
/// Returns `(logs, learned_provider_hard_caps)`.
pub fn read_logs_range_with_spans(
    eth: &dyn EthSource,
    address: &[u8; 20],
    topic0: &[u8; 32],
    from: u64,
    to: u64,
    hints: &mut ChainSpanHints,
) -> Result<(Vec<Value>, Vec<(String, u64)>), String> {
    let _scope = read_scope(eth);
    let primary_key = eth.provider_key();
    let has_fb = eth.has_fallbacks();
    let mut learned: HashMap<String, u64> = HashMap::new();
    let mut note_hard = |owner: String, cap: u64, hints: &mut ChainSpanHints| {
        let clamped = cap.clamp(1, DEFAULT_LOG_SPAN);
        hints.record_hard(&owner, &primary_key, has_fb, clamped);
        learned
            .entry(owner)
            .and_modify(|s| *s = (*s).min(clamped))
            .or_insert(clamped);
    };
    if from > to {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut out = Vec::new();
    let mut start = from;
    while start <= to {
        // Start each chunk from the currently active provider's own working span.
        let active_key = eth.active_provider();
        let mut chunk_span = hints.span_for(&active_key);
        loop {
            let end = start.saturating_add(chunk_span - 1).min(to);
            match eth.logs(address, topic0, start, end) {
                Ok(logs) => {
                    for (owner, cap) in eth.provider_spans_snapshot() {
                        note_hard(owner, cap, hints);
                    }
                    let used = eth.active_provider();
                    if !hints.used_providers.contains(&used) {
                        hints.used_providers.push(used.clone());
                    }
                    hints.record_clean_read(&used, &primary_key, has_fb);
                    out.extend(logs);
                    start = end + 1;
                    break;
                }
                Err(e) => {
                    for (owner, cap) in eth.provider_spans_snapshot() {
                        note_hard(owner, cap, hints);
                    }
                    if let Some(smaller) = shrink_span(chunk_span, &e) {
                        chunk_span = smaller;
                        let owner = if has_fb {
                            provider_span_error_owner(&e).unwrap_or_else(|| primary_key.clone())
                        } else {
                            primary_key.clone()
                        };
                        if parse_span_limit(&e).is_some() {
                            note_hard(owner, smaller, hints);
                        } else {
                            hints.record_soft(&owner, &primary_key, has_fb, smaller);
                        }
                    } else {
                        return Err(e);
                    }
                }
            }
        }
    }
    Ok((out, learned.into_iter().collect()))
}

/// Reads all logs matching `topic0` on `address` across `from..=to`, shrinking the block span
/// automatically when an RPC refuses a range as too wide. Returns `(logs, primary_span)`.
pub fn read_logs_range(
    eth: &dyn EthSource,
    address: &[u8; 20],
    topic0: &[u8; 32],
    from: u64,
    to: u64,
    span_hint: Option<u64>,
) -> Result<(Vec<Value>, u64), String> {
    let mut hints = ChainSpanHints {
        chain_default: span_hint.filter(|&s| s > 0).map(|s| s.clamp(1, DEFAULT_LOG_SPAN)),
        ..Default::default()
    };
    let (out, _) = read_logs_range_with_spans(eth, address, topic0, from, to, &mut hints)?;
    Ok((out, hints.span_for(&eth.provider_key())))
}

/// Every `Deposit` of `vault` since `from`, in leaf order, read in spans the endpoint accepts.
/// Fewer events than `expected` (the vault's `depositCount()`) is an error, never "no deposits".
pub fn deposit_events(eth: &dyn EthSource, vault: &[u8; 20], from: u64, to: u64, expected: u64) -> Result<Vec<DepositEvent>, String> {
    let mut span: u64 = DEFAULT_LOG_SPAN;
    let topic = deposit_topic();
    let mut out = Vec::new();
    let mut start = from;
    while start <= to {
        let end = start.saturating_add(span - 1).min(to);
        match eth.logs(vault, &topic, start, end) {
            Ok(logs) => {
                for log in logs {
                    out.push(parse_deposit_log(&log)?);
                }
                start = end + 1;
            }
            Err(e) => {
                if let Some(smaller) = shrink_span(span, &e) {
                    span = smaller;
                } else {
                    return Err(e);
                }
            }
        }
    }
    out.sort_by_key(|e| e.leaf_index);
    out.dedup_by_key(|e| e.leaf_index);
    if (out.len() as u64) < expected || out.iter().enumerate().any(|(i, e)| e.leaf_index != i as u64) {
        return Err(VaultReadError::short_deposits(eth, out.len(), expected, from).message);
    }
    Ok(out)
}

pub fn addr_hex(a: &[u8; 20]) -> String {
    format!("0x{}", to_hex(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source that refuses log spans over 1,000 blocks, as thirdweb's public Sepolia RPC does.
    struct Narrow(Vec<Value>);
    impl EthSource for Narrow {
        fn describe(&self) -> String {
            "narrow".into()
        }
        fn call(&self, _: &[u8; 20], _: &[u8]) -> Result<Vec<u8>, String> {
            Err("no".into())
        }
        fn block(&self, _: &str) -> Result<BlockInfo, String> {
            Err("no".into())
        }
        fn block_by_hash(&self, _: &str) -> Result<Option<BlockInfo>, String> {
            Ok(None)
        }
        fn logs(&self, _: &[u8; 20], _: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
            if to - from + 1 > 1000 {
                return Err("x refused eth_getLogs: Maximum allowed number of requested blocks is 1000".into());
            }
            Ok(self.0.iter().filter(|l| quantity(&l["blockNumber"]).is_some_and(|b| b >= from && b <= to)).cloned().collect())
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> {
            Ok(0)
        }
        fn chain_id(&self) -> Result<u64, String> {
            Ok(1)
        }
    }

    #[test]
    fn a_narrow_endpoint_gets_smaller_log_spans_and_a_busy_one_is_said_calmly() {
        let logs: Value = serde_json::from_str(include_str!("../testdata/eth/logs.json")).unwrap();
        let list = logs["result"].as_array().unwrap().clone();
        let first = quantity(&list[0]["blockNumber"]).unwrap();
        let last = quantity(&list[list.len() - 1]["blockNumber"]).unwrap();
        let got = deposit_events(&Narrow(list.clone()), &[0; 20], first - 20_000, last + 5, list.len() as u64).unwrap();
        assert_eq!(got.len(), list.len());
        assert!(endpoint_limit("https://x refused eth_getLogs: pruned history unavailable"));
        assert!(endpoint_limit("the Ethereum RPC https://x failed: https://x: status code 429"));
        assert!(!endpoint_limit("https://x refused eth_call: execution reverted"));
    }

    #[test]
    fn u256_decimal_is_exact() {
        let mut w = [0u8; 32];
        assert_eq!(u256_dec(&w), "0");
        w[31] = 0xff;
        assert_eq!(u256_dec(&w), "255");
        let max = [0xffu8; 32];
        assert_eq!(u256_dec(&max), "115792089237316195423570985008687907853269984665640564039457584007913129639935");
    }

    #[test]
    fn the_deposit_topic_is_the_vaults() {
        // topics[0] of the v2 vault's Deposit logs on Sepolia (recorded in testdata/eth/logs.json).
        let logs: Value = serde_json::from_str(include_str!("../testdata/eth/logs.json")).unwrap();
        let first = &logs["result"][0];
        assert_eq!(first["topics"][0].as_str().unwrap(), hex0x(&deposit_topic()));
        let e = parse_deposit_log(first).unwrap();
        assert_eq!(e.leaf_index, 0);
        assert_eq!(e.block, 12_122_993);
        assert_eq!(hex0x(&e.commitment), "0xa50e0f44940eca30735460fa9b657d6ab948fc422b29b1293be0f7e5d6b7ad2e");
    }

    fn make_deposit_log(vault: &[u8; 20], leaf_index: u64, block: u64, commitment: [u8; 32]) -> Value {
        let mut data = Vec::new();
        data.extend_from_slice(&word_u64(0)); // denom_index
        data.extend_from_slice(&commitment);
        data.extend_from_slice(&word_u64(leaf_index));
        data.extend_from_slice(&util::sha256(&[b"root", &leaf_index.to_be_bytes()]));
        json!({
            "address": addr_hex(vault),
            "blockNumber": format!("0x{block:x}"),
            "transactionHash": format!("0x{}", to_hex(&util::sha256(&[b"tx", &leaf_index.to_be_bytes()]))),
            "topics": [hex0x(&deposit_topic()), hex0x(&[0u8; 32])],
            "data": hex0x(&data),
            "removed": false,
        })
    }

    #[test]
    fn tenderly_exact_error_sets_span_1400_directly_and_keeps_data_field() {
        let err_obj = json!({
            "code": -32602,
            "message": "invalid params",
            "data": "Block range too large: maximum 1400 blocks without an access key. Try [0xb8fb60, 0xb900d8], or use an access key for larger ranges."
        });
        let formatted = format!("https://sepolia.gateway.tenderly.co refused eth_getLogs: {}", format_rpc_error(&err_obj));
        assert!(formatted.contains("Block range too large: maximum 1400 blocks"), "{formatted}");
        assert!(is_span_limit(&formatted));
        assert_eq!(parse_span_limit(&formatted), Some(1400));
        assert!(is_span_limit("https://sepolia.drpc.org refused eth_getLogs: ranges over 100 blocks"));
        assert_eq!(parse_span_limit("ranges over 100 blocks"), Some(100));
        assert!(is_span_limit("https://1rpc.io/sepolia refused eth_getLogs: eth_getLogs is limited to 0 - 50 blocks range"));
        assert_eq!(parse_span_limit("limited to 0 - 50 blocks range"), Some(50));
        assert_eq!(parse_span_limit("Maximum allowed number of requested blocks is 1000"), Some(1000));

        struct TenderlyMock {
            logs: Vec<Value>,
            err: String,
            ranges: std::sync::Mutex<Vec<(u64, u64)>>,
        }
        impl EthSource for TenderlyMock {
            fn describe(&self) -> String { "tenderly-mock".into() }
            fn call(&self, _: &[u8; 20], _: &[u8]) -> Result<Vec<u8>, String> { Err("unused".into()) }
            fn block(&self, _: &str) -> Result<BlockInfo, String> { Err("unused".into()) }
            fn block_by_hash(&self, _: &str) -> Result<Option<BlockInfo>, String> { Ok(None) }
            fn logs(&self, _: &[u8; 20], _: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
                self.ranges.lock().unwrap().push((from, to));
                if to - from + 1 > 1400 {
                    return Err(self.err.clone());
                }
                Ok(self.logs.iter().filter(|l| quantity(&l["blockNumber"]).is_some_and(|b| b >= from && b <= to)).cloned().collect())
            }
            fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(0) }
            fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
        }

        let vault = [0x11u8; 20];
        let from = 12_122_976u64;
        let finalized = from + 4_500;
        let latest = finalized + 20;
        let logs = vec![
            make_deposit_log(&vault, 0, from + 10, [1u8; 32]),
            make_deposit_log(&vault, 1, from + 4_000, [2u8; 32]),
        ];
        let mock = TenderlyMock { logs, err: formatted, ranges: std::sync::Mutex::new(Vec::new()) };
        let dir = std::env::temp_dir().join(format!("lez-bridge-tenderly-{}-{}", std::process::id(), util::now_ms()));
        let mut reader = ReaderState::default();
        let res = read_vault_deposits(&mock, &dir, 11_155_111, &vault, from, finalized, latest, 2, Duration::from_secs(8), &mut reader).unwrap();
        let evs = match res {
            DepositRead::Done(e) => e,
            DepositRead::Reading(p) => panic!("expected Done, got {p:?}"),
        };
        assert_eq!(evs.len(), 2);
        assert_eq!(reader.span_by_chain.get(&11_155_111), Some(&1400));
        let ranges = mock.ranges.lock().unwrap();
        // Newest blocks after finalized are read first, then the full finalized span (>1400) is refused
        // and the VERY NEXT request jumps straight to 1400 (no halving).
        assert_eq!(ranges[0], (finalized + 1, latest));
        assert_eq!(ranges[1], (from, finalized));
        assert_eq!(ranges[2], (from, from + 1400 - 1));
        assert_eq!(ranges[3], (from + 1400, from + 2800 - 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vault_cache_resumes_and_never_caches_blocks_after_finalized() {
        struct MockChain {
            logs: std::sync::Mutex<Vec<Value>>,
            ranges: std::sync::Mutex<Vec<(u64, u64)>>,
            delay: std::sync::Mutex<Duration>,
        }
        impl EthSource for MockChain {
            fn describe(&self) -> String { "mock-chain".into() }
            fn call(&self, _: &[u8; 20], _: &[u8]) -> Result<Vec<u8>, String> { Err("unused".into()) }
            fn block(&self, _: &str) -> Result<BlockInfo, String> { Err("unused".into()) }
            fn block_by_hash(&self, _: &str) -> Result<Option<BlockInfo>, String> { Ok(None) }
            fn logs(&self, _: &[u8; 20], _: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
                self.ranges.lock().unwrap().push((from, to));
                let d = *self.delay.lock().unwrap();
                if !d.is_zero() {
                    std::thread::sleep(d);
                }
                if to - from + 1 > 1000 {
                    return Err("mock refused eth_getLogs: Maximum allowed number of requested blocks is 1000".into());
                }
                Ok(self.logs.lock().unwrap().iter().filter(|l| quantity(&l["blockNumber"]).is_some_and(|b| b >= from && b <= to)).cloned().collect())
            }
            fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(0) }
            fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
        }

        let vault = [0x22u8; 20];
        let from = 10_000u64;
        let finalized = 12_999u64; // 3 chunks of 1000: [10000..10999], [11000..11999], [12000..12999]
        let latest = 13_050u64;
        let mock = MockChain {
            logs: std::sync::Mutex::new(vec![
                make_deposit_log(&vault, 0, 10_050, [0xaa; 32]),
                make_deposit_log(&vault, 1, 12_500, [0xbb; 32]),
                make_deposit_log(&vault, 2, 13_010, [0xcc; 32]), // unfinalized (> finalized)
            ]),
            ranges: std::sync::Mutex::new(Vec::new()),
            delay: std::sync::Mutex::new(Duration::from_millis(20)),
        };
        let dir = std::env::temp_dir().join(format!("lez-bridge-cache-{}-{}", std::process::id(), util::now_ms()));
        let mut reader = ReaderState::default();
        reader.span_by_chain.insert(11_155_111, 1000);

        // Call 1 with a 15ms budget: chunk 1 (20ms) finishes, budget exceeded -> returns Reading with progress saved.
        let r1 = read_vault_deposits(&mock, &dir, 11_155_111, &vault, from, finalized, latest, 3, Duration::from_millis(15), &mut reader).unwrap();
        let p1 = match r1 {
            DepositRead::Reading(p) => p,
            DepositRead::Done(_) => panic!("expected Reading on tight budget"),
        };
        assert_eq!(p1.last_block, 10_999);
        assert_eq!(p1.scanned, 1000);
        assert_eq!(p1.total, latest - from + 1);

        // Call 2 with generous budget: resumes strictly at 11_000 (never re-reads 10_000..10_999) and finishes.
        *mock.delay.lock().unwrap() = Duration::ZERO;
        mock.ranges.lock().unwrap().clear();
        let r2 = read_vault_deposits(&mock, &dir, 11_155_111, &vault, from, finalized, latest, 3, Duration::from_secs(8), &mut reader).unwrap();
        let evs = match r2 {
            DepositRead::Done(e) => e,
            DepositRead::Reading(p) => panic!("expected Done on second call, got {p:?}"),
        };
        assert_eq!(evs.len(), 3);
        assert_eq!(evs[2].commitment, [0xcc; 32]);
        let call2_ranges = mock.ranges.lock().unwrap().clone();
        assert_eq!(call2_ranges[0], (finalized + 1, latest), "reads newest blocks after finalized first: {call2_ranges:?}");
        assert_eq!(call2_ranges[1].0, 11_000, "resumed finalized scan right after cached last_block: {call2_ranges:?}");
        assert!(call2_ranges.iter().all(|(f, _)| *f >= 11_000), "never rescanned cached blocks: {call2_ranges:?}");

        // Inspect cache file: last_block == finalized, and the unfinalized leaf at 13_010 is NEVER cached.
        let cached_doc = util::read_json(&vault_cache_path(&dir, 11_155_111, &vault)).expect("cache file exists");
        assert_eq!(cached_doc["last_block"].as_u64(), Some(finalized));
        assert_eq!(cached_doc["events"].as_array().unwrap().len(), 2);
        assert!(cached_doc["events"].as_array().unwrap().iter().all(|e| e["block"].as_u64().unwrap() <= finalized));

        // Simulate a reorg after finalized: leaf 2 at 13_010 is replaced by commitment 0xdd at 13_012.
        mock.logs.lock().unwrap()[2] = make_deposit_log(&vault, 2, 13_012, [0xdd; 32]);
        mock.ranges.lock().unwrap().clear();
        let r3 = read_vault_deposits(&mock, &dir, 11_155_111, &vault, from, finalized, latest, 3, Duration::from_secs(8), &mut reader).unwrap();
        let evs3 = match r3 {
            DepositRead::Done(e) => e,
            DepositRead::Reading(p) => panic!("expected Done on third call, got {p:?}"),
        };
        assert_eq!(evs3[2].commitment, [0xdd; 32], "post-reorg unfinalized event read fresh");
        // Finalized blocks were NOT re-read; only the unfinalized tail (finalized + 1 ..= latest) was queried.
        let call3_ranges = mock.ranges.lock().unwrap().clone();
        assert_eq!(call3_ranges, vec![(finalized + 1, latest)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_deposit_after_finalized_reads_newest_first_and_stops_finalized_scan_early() {
        struct CountingMock {
            logs: Vec<Value>,
            max_span: u64,
            ranges: std::sync::Mutex<Vec<(u64, u64)>>,
        }
        impl EthSource for CountingMock {
            fn describe(&self) -> String { "counting-mock".into() }
            fn call(&self, _: &[u8; 20], _: &[u8]) -> Result<Vec<u8>, String> { Err("unused".into()) }
            fn block(&self, _: &str) -> Result<BlockInfo, String> { Err("unused".into()) }
            fn block_by_hash(&self, _: &str) -> Result<Option<BlockInfo>, String> { Ok(None) }
            fn logs(&self, _: &[u8; 20], _: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
                self.ranges.lock().unwrap().push((from, to));
                if to - from + 1 > self.max_span {
                    return Err(format!("mock refused eth_getLogs: maximum {} blocks", self.max_span));
                }
                Ok(self.logs.iter().filter(|l| quantity(&l["blockNumber"]).is_some_and(|b| b >= from && b <= to)).cloned().collect())
            }
            fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(0) }
            fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
        }

        let vault = [0x33u8; 20];
        let from = 12_143_640u64;
        let finalized = 12_377_178u64; // ~233,538 blocks (like live v5 -> ~167 chunks if fully scanned)
        let latest = 12_377_242u64;
        let span_limit = 1400u64;
        let last_fin_dep_offset = 3_500u64;
        let mock = CountingMock {
            logs: vec![
                make_deposit_log(&vault, 0, from + 500, [0x01; 32]),
                make_deposit_log(&vault, 1, from + 1_200, [0x02; 32]),
                make_deposit_log(&vault, 2, from + 2_500, [0x03; 32]),
                make_deposit_log(&vault, 3, from + last_fin_dep_offset, [0x04; 32]),
                make_deposit_log(&vault, 4, finalized + 10, [0x05; 32]), // fresh deposit after finalized
            ],
            max_span: span_limit,
            ranges: std::sync::Mutex::new(Vec::new()),
        };
        let dir = std::env::temp_dir().join(format!("lez-bridge-fresh-{}-{}", std::process::id(), util::now_ms()));
        let mut reader = ReaderState::default();
        reader.span_by_chain.insert(11_155_111, span_limit);
        let res = read_vault_deposits(&mock, &dir, 11_155_111, &vault, from, finalized, latest, 5, Duration::from_secs(8), &mut reader).unwrap();
        let evs = match res {
            DepositRead::Done(e) => e,
            DepositRead::Reading(p) => panic!("expected Done, got {p:?}"),
        };
        assert_eq!(evs.len(), 5);
        assert_eq!(evs[4].commitment, [0x05; 32]);
        let ranges = mock.ranges.lock().unwrap();
        assert_eq!(ranges[0], (finalized + 1, latest), "newest blocks after finalized read first");
        // 1 call for (finalized+1..=latest) + ceil((3500+1)/1400) = 3 finalized calls = 4 calls total (not ~168!).
        let expected_calls = (last_fin_dep_offset / span_limit + 1) as usize + 1;
        assert_eq!(ranges.len(), expected_calls, "stopped finalized scan early once cached + newest held 0..4: {ranges:?}");
        // Unfinalized leaf 4 is never cached.
        let cached_doc = util::read_json(&vault_cache_path(&dir, 11_155_111, &vault)).expect("cache file exists");
        assert_eq!(cached_doc["events"].as_array().unwrap().len(), 4);
        assert!(cached_doc["events"].as_array().unwrap().iter().all(|e| e["block"].as_u64().unwrap() <= finalized));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incomplete_or_gapped_finalized_scan_deletes_cache_and_never_saves_it() {
        struct ShortRpc {
            logs: Vec<Value>,
        }
        impl EthSource for ShortRpc {
            fn describe(&self) -> String { "short-rpc".into() }
            fn call(&self, _: &[u8; 20], _: &[u8]) -> Result<Vec<u8>, String> { Err("unused".into()) }
            fn block(&self, _: &str) -> Result<BlockInfo, String> { Err("unused".into()) }
            fn block_by_hash(&self, _: &str) -> Result<Option<BlockInfo>, String> { Ok(None) }
            fn logs(&self, _: &[u8; 20], _: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
                Ok(self.logs.iter().filter(|l| quantity(&l["blockNumber"]).is_some_and(|b| b >= from && b <= to)).cloned().collect())
            }
            fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(0) }
            fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
        }

        let vault = [0x44u8; 20];
        let from = 10_000u64;
        let finalized = 12_000u64;
        let latest = 12_050u64;
        let dir = std::env::temp_dir().join(format!("lez-bridge-incomplete-{}-{}", std::process::id(), util::now_ms()));
        let cache = vault_cache_path(&dir, 11_155_111, &vault);

        // Case 1: fewer events than expected (pruned RPC silently omits leaf 1), with a pre-existing partial cache.
        save_vault_cache(&cache, 11_155_111, &vault, from, 10_500, finalized, &[DepositEvent {
            token: [0; 20], denom_index: 0, commitment: [1; 32], leaf_index: 0, root: [2; 32], block: 10_100, tx: "0x1".into(),
        }]);
        assert!(cache.exists());
        let short_rpc = ShortRpc { logs: vec![make_deposit_log(&vault, 0, 10_100, [1; 32])] };
        let mut reader = ReaderState::default();
        reader.span_by_chain.insert(11_155_111, 1000);
        let err = read_vault_deposits(&short_rpc, &dir, 11_155_111, &vault, from, finalized, latest, 2, Duration::from_secs(8), &mut reader).unwrap_err();
        assert!(err.contains("returned 1 of the vault's 2"), "{err}");
        assert!(!cache.exists(), "incomplete scan must delete cache file");

        // Case 2: gapped events (leaf 0 and leaf 2, missing leaf 1).
        let gapped_rpc = ShortRpc {
            logs: vec![
                make_deposit_log(&vault, 0, 10_100, [1; 32]),
                make_deposit_log(&vault, 2, 11_500, [3; 32]),
            ],
        };
        let err2 = read_vault_deposits(&gapped_rpc, &dir, 11_155_111, &vault, from, finalized, latest, 2, Duration::from_secs(8), &mut reader).unwrap_err();
        assert!(err2.contains("returned 2 of the vault's 2"), "{err2}");
        assert!(!cache.exists(), "gapped scan must never save a cache file");

        // Case 3: clear_vault_caches_for_chain removes only that chain's files.
        let other_vault = [0x55u8; 20];
        let sep_cache = vault_cache_path(&dir, 11_155_111, &vault);
        let main_cache = vault_cache_path(&dir, 1, &other_vault);
        save_vault_cache(&sep_cache, 11_155_111, &vault, from, finalized, finalized, &[]);
        save_vault_cache(&main_cache, 1, &other_vault, from, finalized, finalized, &[]);
        assert!(sep_cache.exists() && main_cache.exists());
        clear_vault_caches_for_chain(&dir, 11_155_111);
        assert!(!sep_cache.exists(), "Sepolia cache cleared");
        assert!(main_cache.exists(), "other chain cache untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unfinalized_tail_makes_progress_across_budgets_never_writes_tail_to_disk_and_drops_on_finality_or_rpc_change() {
        struct SlowTailRpc {
            logs: Vec<Value>,
            max_span: u64,
            delay: Duration,
            ranges: std::sync::Mutex<Vec<(u64, u64)>>,
        }
        impl EthSource for SlowTailRpc {
            fn describe(&self) -> String { "slow-tail-rpc".into() }
            fn call(&self, _: &[u8; 20], _: &[u8]) -> Result<Vec<u8>, String> { Err("unused".into()) }
            fn block(&self, _: &str) -> Result<BlockInfo, String> { Err("unused".into()) }
            fn block_by_hash(&self, _: &str) -> Result<Option<BlockInfo>, String> { Ok(None) }
            fn logs(&self, _: &[u8; 20], _: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
                self.ranges.lock().unwrap().push((from, to));
                if !self.delay.is_zero() {
                    std::thread::sleep(self.delay);
                }
                if to - from + 1 > self.max_span {
                    return Err(format!("mock refused eth_getLogs: maximum {} blocks", self.max_span));
                }
                Ok(self.logs.iter().filter(|l| quantity(&l["blockNumber"]).is_some_and(|b| b >= from && b <= to)).cloned().collect())
            }
            fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(0) }
            fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
        }

        let vault = [0x66u8; 20];
        let from = 10_000u64;
        let finalized = 10_099u64; // 1 finalized chunk of 100 blocks
        let latest = 11_099u64; // 10 unfinalized chunks of 100 blocks (10_100..=11_099)
        let mock = SlowTailRpc {
            logs: vec![
                make_deposit_log(&vault, 0, 10_050, [0xa0; 32]), // finalized
                make_deposit_log(&vault, 1, 10_150, [0xa1; 32]), // unfinalized, chunk 1
                make_deposit_log(&vault, 2, 11_050, [0xa2; 32]), // unfinalized, chunk 10
            ],
            max_span: 100,
            delay: Duration::from_millis(12),
            ranges: std::sync::Mutex::new(Vec::new()),
        };
        let dir = std::env::temp_dir().join(format!("lez-bridge-tail-{}-{}", std::process::id(), util::now_ms()));
        let cache = vault_cache_path(&dir, 11_155_111, &vault);
        let mut reader = ReaderState::default();
        reader.span_by_chain.insert(11_155_111, 100);
        // Budget of ~1 chunk (10 ms < 12 ms delay per call).
        let budget = Duration::from_millis(10);

        let mut calls = 0usize;
        let mut done_events = None;
        let mut last_scanned = 0u64;
        for _ in 0..15 {
            calls += 1;
            match read_vault_deposits(&mock, &dir, 11_155_111, &vault, from, finalized, latest, 3, budget, &mut reader).unwrap() {
                DepositRead::Reading(p) => {
                    assert!(p.scanned > last_scanned, "progress must advance across calls: {p:?} vs {last_scanned}");
                    last_scanned = p.scanned;
                    // Tail progress lives ONLY in memory, never on disk.
                    assert!(!cache.exists(), "must not write unfinalized tail progress to cache file on call {calls}");
                    assert!(reader.tail_by_vault.contains_key(&(11_155_111, vault)));
                }
                DepositRead::Done(evs) => {
                    done_events = Some(evs);
                    break;
                }
            }
        }
        let evs = done_events.expect("10-chunk tail must finish within 15 calls");
        assert!((9..=12).contains(&calls), "expected ~10 calls for 10-chunk tail, took {calls}");
        assert_eq!(evs.len(), 3);
        assert_eq!(evs[0].commitment, [0xa0; 32]);
        assert_eq!(evs[1].commitment, [0xa1; 32], "chunk-1 unfinalized event preserved in memory across calls");
        assert_eq!(evs[2].commitment, [0xa2; 32], "chunk-10 unfinalized event read at end of tail");
        assert!(!reader.tail_by_vault.contains_key(&(11_155_111, vault)), "tail state dropped once Done");

        // Cache file holds ONLY finalized events (last_block == finalized, never anything > finalized).
        let cached_doc = util::read_json(&cache).expect("cache file exists after Done");
        assert_eq!(cached_doc["last_block"].as_u64(), Some(finalized));
        let cached_arr = cached_doc["events"].as_array().unwrap();
        assert_eq!(cached_arr.len(), 1);
        assert!(cached_arr.iter().all(|e| e["block"].as_u64().unwrap() <= finalized));

        // Dropping tail progress when finalized moves past it:
        // Start a multi-budget tail scan (stops after chunk 1: 10_100..=10_199).
        mock.ranges.lock().unwrap().clear();
        let r = read_vault_deposits(&mock, &dir, 11_155_111, &vault, from, finalized, latest, 3, budget, &mut reader).unwrap();
        assert!(matches!(r, DepositRead::Reading(_)));
        assert_eq!(reader.tail_by_vault.get(&(11_155_111, vault)).unwrap().scanned_to, 10_199);
        // Now finalized jumps to 10_500 (past saved tail 10_199): saved tail must be dropped and new tail starts at 10_501.
        mock.ranges.lock().unwrap().clear();
        let r2 = read_vault_deposits(&mock, &dir, 11_155_111, &vault, from, 10_500, latest, 3, budget, &mut reader).unwrap();
        assert!(matches!(r2, DepositRead::Reading(_)));
        let next_ranges = mock.ranges.lock().unwrap().clone();
        assert_eq!(next_ranges[0], (10_501, 10_600), "dropped stale tail when finalized moved past it: {next_ranges:?}");

        // Dropping tail progress when RPC changes (`clear_chain`):
        assert!(reader.tail_by_vault.contains_key(&(11_155_111, vault)));
        let other_vault = [0x77u8; 20];
        reader.tail_by_vault.insert((1, other_vault), TailProgress { tail_from: 10, scanned_to: 20, events: vec![] });
        reader.clear_chain(11_155_111);
        assert!(!reader.tail_by_vault.contains_key(&(11_155_111, vault)), "tail dropped on chain RPC change");
        assert!(reader.tail_by_vault.contains_key(&(1, other_vault)), "other chain tail untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_vault_cache_rejects_and_deletes_cache_when_rebuilt_root_disagrees() {
        let vault = [0x88u8; 20];
        let token = [0x00u8; 20];
        let cfg_id = [0x42u8; 32];
        let denom = 10_000_000_000_000_000u128;
        let from = 10_000u64;
        let fin = 10_500u64;

        let c0 = [0x11u8; 32];
        let c1 = [0x22u8; 32];
        let l0 = crate::store::deposit_leaf(&cfg_id, &token, denom, &c0);
        let l1 = crate::store::deposit_leaf(&cfg_id, &token, denom, &c1);
        let p0 = crate::relayed::merkle_path(&[l0], 0);
        let r0 = crate::relayed::merkle_root(&l0, 0, &p0);
        let p1 = crate::relayed::merkle_path(&[l0, l1], 1);
        let r1 = crate::relayed::merkle_root(&l1, 1, &p1);

        let good_events = vec![
            DepositEvent { token, denom_index: 0, commitment: c0, leaf_index: 0, root: r0, block: 10_100, tx: "0x01".into() },
            DepositEvent { token, denom_index: 0, commitment: c1, leaf_index: 1, root: r1, block: 10_200, tx: "0x02".into() },
        ];
        let dir = std::env::temp_dir().join(format!("lez-bridge-root-cache-{}-{}", std::process::id(), util::now_ms()));
        let cache = vault_cache_path(&dir, 11_155_111, &vault);
        save_vault_cache(&cache, 11_155_111, &vault, from, fin, fin, &good_events);

        let denom_fn = |t: &[u8; 20], idx: u32| (*t == token && idx == 0).then_some(denom);
        let check = VaultRootCheck { cfg_id, denoms: &denom_fn };
        let loaded = load_vault_cache(&cache, 11_155_111, &vault, from, fin, Some(&check));
        assert!(loaded.is_some(), "valid cache with matching rebuilt root must load");
        assert!(cache.exists());

        // Tamper with leaf 0's commitment while keeping the logged root r1 intact.
        let mut tampered = good_events.clone();
        tampered[0].commitment[0] ^= 0xff;
        save_vault_cache(&cache, 11_155_111, &vault, from, fin, fin, &tampered);
        assert!(cache.exists());
        let rejected = load_vault_cache(&cache, 11_155_111, &vault, from, fin, Some(&check));
        assert!(rejected.is_none(), "cache with changed commitment must be rejected");
        assert!(!cache.exists(), "rejected cache file must be deleted");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn eth_json_reply_rejects_body_over_4mb_as_non_transient() {
        let ok_body = br#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#;
        let parsed = read_eth_json_reply("https://sepolia.example/", "eth_call", std::io::Cursor::new(ok_body), util::MAX_RPC_REPLY_BYTES).unwrap();
        assert_eq!(parsed["result"], "0x1");

        let oversized = vec![b' '; util::MAX_RPC_REPLY_BYTES + 1];
        let err = read_eth_json_reply("https://sepolia.example/", "eth_call", std::io::Cursor::new(oversized), util::MAX_RPC_REPLY_BYTES).unwrap_err();
        assert!(err.contains("larger than 4 MB"), "{err}");
        assert!(!endpoint_limit(&err), "oversized reply must not trigger fallback as an endpoint limit: {err}");
        assert!(!crate::vault::is_transient_rpc_error(&err), "oversized reply must not be treated as transient: {err}");
    }

    #[test]
    fn parse_deposit_log_rejects_denom_index_over_u32_max() {
        let make_log = |denom_idx: u64| {
            let mut data = Vec::with_capacity(4 * 32);
            data.extend_from_slice(&word_u64(denom_idx));
            data.extend_from_slice(&[0x11u8; 32]);
            data.extend_from_slice(&word_u64(0));
            data.extend_from_slice(&[0x22u8; 32]);
            json!({
                "blockNumber": "0x10",
                "transactionHash": "0x01",
                "topics": [hex0x(&deposit_topic()), hex0x(&[0u8; 32])],
                "data": hex0x(&data),
            })
        };
        let ok = parse_deposit_log(&make_log(u64::from(u32::MAX))).unwrap();
        assert_eq!(ok.denom_index, u32::MAX);
        let err = parse_deposit_log(&make_log(u64::from(u32::MAX) + 1)).unwrap_err();
        assert!(err.contains("u32"), "{err}");
    }

    fn check_all_27_ethfix_envelopes(fixtures: &serde_json::Map<String, Value>) {
        assert_eq!(fixtures.len(), 27, "expected all 27 eth_rpc_module fixtures");
        let get = |name: &str| fixtures.get(name).unwrap_or_else(|| panic!("missing fixture {name}"));

        // 01: init_defaults -> Ok(object)
        let r01 = parse_eth_module_envelope(get("01-init_defaults.json")).unwrap();
        assert_eq!(r01["applied"], true);
        assert_eq!(r01["seeded"]["11155111"][0], "*");

        // 02: set_network_scope -> Ok(object)
        let r02 = parse_eth_module_envelope(get("02-scope.json")).unwrap();
        assert_eq!(r02["scope"], "both");

        // 03: config_status -> Ok(object)
        let r03 = parse_eth_module_envelope(get("03-config_status.json")).unwrap();
        assert_eq!(r03["state"], "configured");
        assert_eq!(r03["chains"].as_array().unwrap().len(), 3);

        // 04: get_chain_config -> Ok(object)
        let r04 = parse_eth_module_envelope(get("04-chain_config.json")).unwrap();
        assert_eq!(r04["config"]["name"], "Sepolia");

        // 05: block_number -> Ok("0xbd332d")
        let r05 = parse_eth_module_envelope(get("05-block_number.json")).unwrap();
        assert_eq!(quantity(&r05), Some(0xbd332d));

        // 06: eth_chainId -> Ok("0xaa36a7")
        let r06 = parse_eth_module_envelope(get("06-chain_id.json")).unwrap();
        assert_eq!(quantity(&r06), Some(11_155_111));

        // 07: finalized block -> Ok(block object)
        let r07 = parse_eth_module_envelope(get("07-block_finalized.json")).unwrap();
        let b07 = block_info(&r07).unwrap();
        assert_eq!(b07.number, 0xbd32e3);
        assert!(b07.hash.starts_with("0xb82c"));

        // 08: block by hash -> Ok(block object)
        let r08 = parse_eth_module_envelope(get("08-block_by_hash.json")).unwrap();
        assert_eq!(block_info(&r08).unwrap().number, 0xbd32e3);

        // 09: missing block by hash -> Ok(Null)
        let r09 = parse_eth_module_envelope(get("09-block_by_hash_missing.json")).unwrap();
        assert!(r09.is_null());

        // 10: eth_call admin() -> Ok(hex word)
        let r10 = parse_eth_module_envelope(get("10-eth_call_admin.json")).unwrap();
        let bytes10 = hex_bytes(r10.as_str().unwrap()).unwrap();
        assert_eq!(bytes10.len(), 32);

        // 11: eth_call revert -> Err(Rpc { code: Some(3), message: "execution reverted" })
        let e11 = parse_eth_module_envelope(get("11-eth_call_revert.json")).unwrap_err();
        assert_eq!(
            e11,
            EthModuleFail::Rpc { code: Some(3), message: "execution reverted".to_owned() }
        );

        // 12: typed call dispatch error -> Err(Upstream { code: Some("dispatch_failed"), ... })
        let e12 = parse_eth_module_envelope(get("12-typed_call.json")).unwrap_err();
        assert!(matches!(
            e12,
            EthModuleFail::Upstream { code: Some(ref c), ref message }
                if c == "dispatch_failed" && message.contains("expected integer at arg2")
        ));

        // 13: eth_getCode -> Ok(non-empty hex bytecode)
        let r13 = parse_eth_module_envelope(get("13-get_code.json")).unwrap();
        assert!(!hex_bytes(r13.as_str().unwrap()).unwrap().is_empty());

        // 14: eth_getLogs small -> Ok(array of logs)
        let r14 = parse_eth_module_envelope(get("14-logs_small.json")).unwrap();
        assert!(!r14.as_array().unwrap().is_empty());

        // 15: eth_getLogs huge -> Err(Rpc { code: Some(-32701), message: "exceed maximum block range: 50000" })
        let e15 = parse_eth_module_envelope(get("15-logs_huge.json")).unwrap_err();
        assert_eq!(
            e15,
            EthModuleFail::Rpc {
                code: Some(-32701),
                message: "exceed maximum block range: 50000".to_owned(),
            }
        );
        let fmt15 = e15.format_for_method(11_155_111, "eth_getLogs");
        assert!(is_span_limit(&fmt15), "{fmt15}");
        assert_eq!(parse_span_limit(&fmt15), Some(50_000));

        // 16: eth_getProof -> Ok(proof object)
        let r16 = parse_eth_module_envelope(get("16-get_proof.json")).unwrap();
        assert!(r16["accountProof"].is_array() && r16["storageProof"].is_array());

        // 17: eth_getTransactionCount -> Ok("0x1")
        let r17 = parse_eth_module_envelope(get("17-tx_count.json")).unwrap();
        assert_eq!(quantity(&r17), Some(1));

        // 18: eth_getBalance -> Ok("0x22d54fb3923b0000")
        let r18 = parse_eth_module_envelope(get("18-balance.json")).unwrap();
        assert_eq!(r18.as_str(), Some("0x22d54fb3923b0000"));

        // 19: bad method -> Err(Rpc { code: Some(-32601), message: "Method not found" })
        let e19 = parse_eth_module_envelope(get("19-bad_method.json")).unwrap_err();
        assert_eq!(
            e19,
            EthModuleFail::Rpc { code: Some(-32601), message: "Method not found".to_owned() }
        );

        // 20: bad chain -> Err(UnknownChain { chain_id: Some(424242), ... })
        let e20 = parse_eth_module_envelope(get("20-bad_chain.json")).unwrap_err();
        assert_eq!(
            e20,
            EthModuleFail::UnknownChain {
                chain_id: Some(424242),
                message: "no configuration for chain 424242".to_owned(),
            }
        );

        // 21: missing receipt -> Ok(Null)
        let r21 = parse_eth_module_envelope(get("21-receipt_missing.json")).unwrap();
        assert!(r21.is_null());

        // 22: module not loaded -> Err(NotLoaded)
        let e22 = parse_eth_module_envelope(get("22-not_loaded.json")).unwrap_err();
        assert_eq!(e22, EthModuleFail::NotLoaded);

        // 23: verified_proxy_status -> Ok(object), parsed as Off
        let r23 = parse_eth_module_envelope(get("23-verified_proxy_status.json")).unwrap();
        let vp = parse_verified_proxy_status(&r23);
        assert_eq!(vp.state, VerifiedProxyState::Off);
        assert_eq!(vp.mode, "off");
        assert!(!vp.usable);

        // 24: list_chains -> Ok(object)
        let r24 = parse_eth_module_envelope(get("24-list_chains.json")).unwrap();
        assert_eq!(r24["chains"], json!([1, 560048, 11155111]));

        // 25: scope mainnets -> Ok(object)
        let r25 = parse_eth_module_envelope(get("25-scope_mainnets.json")).unwrap();
        assert_eq!(r25["scope"], "mainnets");

        // 26: out_of_scope block_number -> Ok("0xbd3333")
        let r26 = parse_eth_module_envelope(get("26-out_of_scope.json")).unwrap();
        assert_eq!(quantity(&r26), Some(0xbd3333));

        // 27: out_of_scope raw_rpc eth_chainId -> Ok("0xaa36a7")
        let r27 = parse_eth_module_envelope(get("27-out_of_scope_raw.json")).unwrap();
        assert_eq!(quantity(&r27), Some(11_155_111));
    }

    #[test]
    fn eth_module_parser_handles_all_27_fixtures_and_double_encoded_sdk_replies() {
        let bundled: Value = serde_json::from_str(include_str!("../testdata/eth/eth_rpc_module.json")).unwrap();
        check_all_27_ethfix_envelopes(bundled.as_object().unwrap());

        // Also parse every raw captured file in .job/ref/ethfix/ directly when present in the workspace.
        let job_ethfix = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.job/ref/ethfix");
        if job_ethfix.is_dir() {
            let mut live = serde_json::Map::new();
            for entry in std::fs::read_dir(&job_ethfix).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(".json") {
                    let v: Value = serde_json::from_str(&std::fs::read_to_string(entry.path()).unwrap()).unwrap();
                    live.insert(name, v);
                }
            }
            check_all_27_ethfix_envelopes(&live);
        }

        // Direct SDK reply text (single-encoded and double-encoded JSON string).
        let direct = Value::String(r#"{"ok":true,"result":"0xaa36a7","route":"direct"}"#.to_owned());
        assert_eq!(parse_eth_module_envelope(&direct).unwrap(), json!("0xaa36a7"));
        let double = Value::String(direct.to_string());
        assert_eq!(parse_eth_module_envelope(&double).unwrap(), json!("0xaa36a7"));

        // Non-JSON or envelope without `ok` never leaks raw JSON.
        let bad = parse_eth_module_envelope(&Value::String("<html>502</html>".into())).unwrap_err();
        assert!(matches!(bad, EthModuleFail::Upstream { .. }));
        let formatted_bad = bad.format_for_method(11_155_111, "eth_call");
        assert!(!formatted_bad.contains('{'), "{formatted_bad}");
    }

    #[test]
    fn eth_module_sdk_error_classification_and_timeouts_match_contract() {
        assert_eq!(eth_module_timeout("eth_getLogs"), Duration::from_secs(20));
        assert_eq!(eth_module_timeout("eth_getProof"), Duration::from_secs(20));
        assert_eq!(eth_module_timeout("eth_call"), Duration::from_secs(10));
        assert_eq!(eth_module_timeout("eth_getBlockByNumber"), Duration::from_secs(10));

        // Missing module cases mirror wallet.rs classify_transport_fail.
        for msg in [
            r#"{"code":"object_unavailable","message":"Module eth_rpc_module not loaded","origin":"host"}"#,
            "Module not connected",
            "Module source unavailable",
            "no listener for eth_rpc_module",
            "Module 'eth_rpc_module' is not loaded",
        ] {
            let fail = classify_eth_sdk_error(logos_rust_sdk::LogosError::PluginCallFailed {
                plugin: "eth_rpc_module".into(),
                method: "raw_rpc".into(),
                message: msg.into(),
            });
            assert_eq!(fail, EthModuleFail::NotLoaded, "{msg}");
            assert_eq!(fail.format_for_method(11_155_111, "eth_call"), LOGOS_ETH_NOT_LOADED);
        }

        // Timeout case -> transient error string ("did not answer ... in time").
        let t = classify_eth_transport_fail("call timed out after 10000ms");
        assert_eq!(t, EthModuleFail::Timeout);
        let tfmt = t.format_for_method(11_155_111, "eth_call");
        assert!(crate::vault::is_transient_rpc_error(&tfmt), "{tfmt}");

        // Upstream JSON error inside PluginCallFailed is unwrapped and shortened, never raw JSON.
        let long_msg = format!(r#"{{"code":"upstream","message":"{}"}}"#, "x".repeat(300));
        let u = classify_eth_transport_fail(&long_msg);
        let ufmt = u.format_for_method(11_155_111, "eth_call");
        assert!(!ufmt.contains('{'), "{ufmt}");
        assert!(ufmt.ends_with('…'), "{ufmt}");
        assert!(ufmt.len() < 280, "{ufmt}");
    }

    #[test]
    fn logos_eth_module_replays_every_eth_source_method_from_fixtures() {
        let fx: Value = serde_json::from_str(include_str!("../testdata/eth/eth_rpc_module.json")).unwrap();
        let fx_clone = fx.clone();
        struct ReplayTransport {
            fx: Value,
            calls: std::sync::Mutex<Vec<(u64, String, Value)>>,
            vp_mode: String,
            vp_usable: bool,
        }
        impl EthModuleTransport for ReplayTransport {
            fn raw_rpc(&self, chain_id: u64, method: &str, params: &Value) -> Result<Value, EthModuleFail> {
                self.calls.lock().unwrap().push((chain_id, method.to_owned(), params.clone()));
                let key = match method {
                    "eth_chainId" => "06-chain_id.json",
                    "eth_getBlockByNumber" => "07-block_finalized.json",
                    "eth_getBlockByHash" => {
                        if params[0].as_str() == Some("0x0000000000000000000000000000000000000000000000000000000000000000") {
                            "09-block_by_hash_missing.json"
                        } else {
                            "08-block_by_hash.json"
                        }
                    }
                    "eth_call" => "10-eth_call_admin.json",
                    "eth_getCode" => "13-get_code.json",
                    "eth_getLogs" => "14-logs_small.json",
                    "eth_getProof" => "16-get_proof.json",
                    "eth_getTransactionCount" => "17-tx_count.json",
                    "eth_getBalance" => "18-balance.json",
                    _ => "19-bad_method.json",
                };
                parse_eth_module_envelope(&self.fx[key])
            }
            fn call_module(&self, method: &str, _args: &Value) -> Result<Value, EthModuleFail> {
                if method == "verified_proxy_status" {
                    return Ok(json!({
                        "ok": true,
                        "chainId": 11_155_111,
                        "mode": self.vp_mode,
                        "state": if self.vp_usable { "ready" } else { "disabled" },
                        "usable": self.vp_usable,
                        "blocking": false,
                        "message": "",
                    }));
                }
                parse_eth_module_envelope(&self.fx["03-config_status.json"])
            }
        }

        let transport = std::sync::Arc::new(ReplayTransport {
            fx: fx_clone,
            calls: std::sync::Mutex::new(Vec::new()),
            vp_mode: "off".into(),
            vp_usable: false,
        });
        let src = LogosEthModule::new(11_155_111, transport.clone());
        assert_eq!(src.describe(), "Logos Ethereum module (verified proxy off)");
        assert_eq!(src.chain_id().unwrap(), 11_155_111);

        let admin_bytes = src.call(&[0xaa; 20], &calldata("admin()", &[])).unwrap();
        assert_eq!(admin_bytes.len(), 32);
        let admin_from = src.call_from(&[0xbb; 20], &[0xaa; 20], &calldata("admin()", &[])).unwrap();
        assert_eq!(admin_from, admin_bytes);
        let batch = src.calls(&[0xaa; 20], &[calldata("admin()", &[]), calldata("freezer()", &[])]).unwrap();
        assert_eq!(batch.len(), 2);
        assert!(batch[0].is_ok() && batch[1].is_ok());

        let blk = src.block("finalized").unwrap();
        assert_eq!(blk.number, 0xbd32e3);
        let by_hash = src.block_by_hash(&blk.hash).unwrap().unwrap();
        assert_eq!(by_hash.number, 0xbd32e3);
        assert!(src.block_by_hash("0x0000000000000000000000000000000000000000000000000000000000000000").unwrap().is_none());
        assert!(src.block_json_by_hash(&blk.hash).unwrap().is_some());
        assert!(src.block_json_by_hash("0x0000000000000000000000000000000000000000000000000000000000000000").unwrap().is_none());

        let proof = src.get_proof(&[0xaa; 20], &[[0u8; 32]], blk.number).unwrap();
        assert!(proof["accountProof"].is_array());
        let logs = src.logs(&[0xaa; 20], &deposit_topic(), 12_147_000, 12_163_000).unwrap();
        assert_eq!(logs.len(), 2);
        assert!(src.code_len(&[0xaa; 20]).unwrap() > 0);
        let (tx_count, balance) = src.history(&[0xaa; 20]).unwrap();
        assert_eq!(tx_count, 1);
        assert_eq!(balance, 0x22d54fb3923b0000);

        // Verify call_from passes `from` in params[0].
        {
            let recorded = transport.calls.lock().unwrap();
            let from_call = recorded.iter().find(|(_, m, p)| m == "eth_call" && p[0].get("from").is_some());
            assert!(from_call.is_some(), "call_from must forward `from` address");
        }

        // Verified proxy on / required-not-ready / unknown descriptions.
        let on_src = LogosEthModule::with_verified_proxy(11_155_111, transport.clone(), VerifiedProxyState::On);
        assert_eq!(on_src.describe(), "Logos Ethereum module (verified proxy on)");
        let req_src = LogosEthModule::with_verified_proxy(11_155_111, transport.clone(), VerifiedProxyState::RequiredNotReady);
        assert!(req_src.describe().contains("verified proxy required"));
        let unk_src = LogosEthModule::with_verified_proxy(11_155_111, transport, VerifiedProxyState::Unknown);
        assert_eq!(unk_src.describe(), "Logos Ethereum module");
    }

    #[test]
    fn logos_eth_module_reverts_match_json_rpc_across_vault_and_admin_callers() {
        let fx: Value = serde_json::from_str(include_str!("../testdata/eth/eth_rpc_module.json")).unwrap();
        let revert_fixture = fx["11-eth_call_revert.json"].clone();

        // 1) Bare revert from fixture 11 matches JsonRpc's bare revert in decode_revert + is_transient_rpc_error.
        let mod_revert_err = parse_eth_module_envelope(&revert_fixture)
            .unwrap_err()
            .format_for_method(11_155_111, "eth_call");
        let rpc_revert_err = format!(
            "https://sepolia.example/ refused eth_call: {}",
            format_rpc_error(&json!({ "code": 3, "message": "execution reverted" }))
        );
        assert!(!crate::vault::is_transient_rpc_error(&mod_revert_err));
        assert!(!crate::vault::is_transient_rpc_error(&rpc_revert_err));
        assert!(mod_revert_err.contains("execution reverted"), "{mod_revert_err}");
        assert!(rpc_revert_err.contains("execution reverted"), "{rpc_revert_err}");

        // 2) Custom error revert (TimelockRequired() and Error(string)) decode identically.
        let tl_sel = hex0x(&selector("TimelockRequired()"));
        let mod_tl_env = json!({
            "ok": false,
            "code": "rpc",
            "error": format!("rpc error 3: execution reverted: {tl_sel}")
        });
        let mod_tl_err = parse_eth_module_envelope(&mod_tl_env)
            .unwrap_err()
            .format_for_method(11_155_111, "eth_call");
        let rpc_tl_err = format!("https://sepolia.example/ refused eth_call: execution reverted: {tl_sel}");
        assert_eq!(
            crate::admin_eth::decode_revert(&mod_tl_err),
            crate::admin_eth::decode_revert(&rpc_tl_err)
        );
        assert_eq!(
            crate::admin_eth::decode_revert(&mod_tl_err),
            crate::admin_eth::RevertKind::TimelockRequired
        );

        // 3) admin_eth::read_vault_roles treats adminDelay() revert from LogosEthModule as None ("no timelock"),
        //    matching JsonRpc; and vault::read + vault::probe_committee_gate_at treat reverts identically too.
        struct RolesTransport {
            revert_fx: Value,
            admin_word: String,
        }
        impl EthModuleTransport for RolesTransport {
            fn raw_rpc(&self, _chain_id: u64, method: &str, params: &Value) -> Result<Value, EthModuleFail> {
                assert_eq!(method, "eth_call");
                let data = params[0]["data"].as_str().unwrap_or("");
                let admin_delay_sel = hex0x(&selector("adminDelay()"));
                let reclaims_sel = hex0x(&selector("reclaimsFrozen()"));
                let contest_sel = hex0x(&selector("CONTEST_WINDOW()"));
                if data.starts_with(&admin_delay_sel) || data.starts_with(&reclaims_sel) || data.starts_with(&contest_sel) {
                    return parse_eth_module_envelope(&self.revert_fx);
                }
                Ok(Value::String(self.admin_word.clone()))
            }
        }
        let admin_word = parse_eth_module_envelope(&fx["10-eth_call_admin.json"])
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned();
        let mod_src = LogosEthModule::with_verified_proxy(
            11_155_111,
            std::sync::Arc::new(RolesTransport { revert_fx: revert_fixture.clone(), admin_word: admin_word.clone() }),
            VerifiedProxyState::Off,
        );
        struct JsonRpcLikeRoles {
            admin_word: Vec<u8>,
        }
        impl EthSource for JsonRpcLikeRoles {
            fn describe(&self) -> String { "json-rpc-mock".into() }
            fn call(&self, _: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
                if data == calldata("adminDelay()", &[])
                    || data == calldata("reclaimsFrozen()", &[])
                    || data == calldata("CONTEST_WINDOW()", &[])
                {
                    return Err("https://sepolia.example/ refused eth_call: execution reverted".into());
                }
                Ok(self.admin_word.clone())
            }
            fn block(&self, _: &str) -> Result<BlockInfo, String> { Err("unused".into()) }
            fn block_by_hash(&self, _: &str) -> Result<Option<BlockInfo>, String> { Ok(None) }
            fn logs(&self, _: &[u8; 20], _: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> { Ok(vec![]) }
            fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(0) }
            fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
        }
        let rpc_src = JsonRpcLikeRoles { admin_word: hex_bytes(&admin_word).unwrap() };
        let vault = [0x11u8; 20];

        // Caller path A: admin_eth::read_vault_roles (adminDelay() revert -> None "no timelock").
        let roles_mod = crate::admin_eth::read_vault_roles(&mod_src, &vault).unwrap();
        let roles_rpc = crate::admin_eth::read_vault_roles(&rpc_src, &vault).unwrap();
        assert_eq!(roles_mod.admin_delay_s, None);
        assert_eq!(roles_mod.admin_delay_s, roles_rpc.admin_delay_s);
        assert_eq!(roles_mod.admin, roles_rpc.admin);

        // Caller path B: vault::probe_committee_gate_at (CONTEST_WINDOW() revert -> Ok(None)).
        assert_eq!(crate::vault::probe_committee_gate_at(&mod_src, &vault).unwrap(), None);
        assert_eq!(crate::vault::probe_committee_gate_at(&rpc_src, &vault).unwrap(), None);

        // Setup failures (NotLoaded / UnknownChain) must NOT be misread as Ok(None) or "no timelock".
        let unloaded = LogosEthModule::with_verified_proxy(
            11_155_111,
            std::sync::Arc::new(UnloadedEthModuleTransport),
            VerifiedProxyState::Unknown,
        );
        assert!(crate::admin_eth::read_vault_roles(&unloaded, &vault).is_err());
        let gate_err = crate::vault::probe_committee_gate_at(&unloaded, &vault).unwrap_err();
        assert_eq!(gate_err, LOGOS_ETH_NOT_LOADED);

        // Caller path C: vault::read (adminDelay() and reclaimsFrozen() revert -> null in JSON on both).
        struct VaultReadTransport {
            revert_fx: Value,
        }
        impl EthModuleTransport for VaultReadTransport {
            fn raw_rpc(&self, _chain_id: u64, _method: &str, params: &Value) -> Result<Value, EthModuleFail> {
                let data = params[0]["data"].as_str().unwrap_or("");
                if data.starts_with(&hex0x(&selector("adminDelay()")))
                    || data.starts_with(&hex0x(&selector("reclaimsFrozen()")))
                {
                    return parse_eth_module_envelope(&self.revert_fx);
                }
                // globalCapState() returns 5 words; all other global calls fit in 1 word.
                if data.starts_with(&hex0x(&selector("globalCapState()"))) {
                    return Ok(Value::String(format!("0x{}", "00".repeat(32 * 5))));
                }
                Ok(Value::String(format!("0x{}", "00".repeat(32))))
            }
        }
        let vr_src = LogosEthModule::with_verified_proxy(
            11_155_111,
            std::sync::Arc::new(VaultReadTransport { revert_fx: revert_fixture }),
            VerifiedProxyState::Off,
        );
        let vr = crate::vault::read(&vr_src, &vault, &[], &[]).unwrap();
        assert!(vr["admin_delay_s"].is_null(), "{vr}");
        assert!(vr["reclaims_frozen"].is_null(), "{vr}");
    }

    #[test]
    fn logos_eth_module_logs_shrinks_span_on_huge_range_fixture_and_finishes_scan() {
        let fx: Value = serde_json::from_str(include_str!("../testdata/eth/eth_rpc_module.json")).unwrap();
        let huge_fx = fx["15-logs_huge.json"].clone();
        let small_logs = parse_eth_module_envelope(&fx["14-logs_small.json"])
            .unwrap()
            .as_array()
            .unwrap()
            .clone();
        // Fixture 14 has leaf_index 0 at block 0xb95cf1 (12_147_953) and leaf_index 1 at block 0xb95d32 (12_148_018).
        let vault = util::eth_address("0xafbdf192434e9888bb23dae6f2d15eea6246ed10").unwrap();
        let from = 12_100_000u64;
        let to = 12_150_000u64; // > DEFAULT_LOG_SPAN (45,000), and mock refuses spans > 10,000 with fixture 15!

        struct ShrinkingLogsTransport {
            huge_fx: Value,
            logs: Vec<Value>,
            max_span: u64,
            seen_ranges: std::sync::Mutex<Vec<(u64, u64)>>,
        }
        impl EthModuleTransport for ShrinkingLogsTransport {
            fn raw_rpc(&self, _chain_id: u64, method: &str, params: &Value) -> Result<Value, EthModuleFail> {
                assert_eq!(method, "eth_getLogs");
                let f = quantity(&params[0]["fromBlock"]).unwrap();
                let t = quantity(&params[0]["toBlock"]).unwrap();
                self.seen_ranges.lock().unwrap().push((f, t));
                if t - f + 1 > self.max_span {
                    return parse_eth_module_envelope(&self.huge_fx);
                }
                let matched: Vec<Value> = self
                    .logs
                    .iter()
                    .filter(|l| quantity(&l["blockNumber"]).is_some_and(|b| b >= f && b <= t))
                    .cloned()
                    .collect();
                Ok(Value::Array(matched))
            }
        }

        let transport = std::sync::Arc::new(ShrinkingLogsTransport {
            huge_fx,
            logs: small_logs,
            max_span: 10_000,
            seen_ranges: std::sync::Mutex::new(Vec::new()),
        });
        let src = LogosEthModule::with_verified_proxy(11_155_111, transport.clone(), VerifiedProxyState::Off);
        let events = deposit_events(&src, &vault, from, to, 2).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].leaf_index, 0);
        assert_eq!(events[1].leaf_index, 1);
        let ranges = transport.seen_ranges.lock().unwrap();
        assert!(ranges.len() > 2, "expected shrink retries: {ranges:?}");
        assert_eq!(ranges[0].1 - ranges[0].0 + 1, DEFAULT_LOG_SPAN);
        assert!(ranges.last().unwrap().1 - ranges.last().unwrap().0 + 1 <= 10_000);
    }

    #[test]
    fn logos_eth_module_errors_for_missing_module_unknown_chain_and_pruned_proof_are_plain() {
        let fx: Value = serde_json::from_str(include_str!("../testdata/eth/eth_rpc_module.json")).unwrap();

        // Module missing
        let unloaded = LogosEthModule::with_verified_proxy(
            11_155_111,
            std::sync::Arc::new(UnloadedEthModuleTransport),
            VerifiedProxyState::Unknown,
        );
        let err = unloaded.chain_id().unwrap_err();
        assert_eq!(err, LOGOS_ETH_NOT_LOADED);
        assert!(!err.contains('{'));

        // Chain missing (fixture 20)
        struct ChainMissingTransport(Value);
        impl EthModuleTransport for ChainMissingTransport {
            fn raw_rpc(&self, _: u64, _: &str, _: &Value) -> Result<Value, EthModuleFail> {
                parse_eth_module_envelope(&self.0)
            }
        }
        let bad_chain = LogosEthModule::with_verified_proxy(
            424_242,
            std::sync::Arc::new(ChainMissingTransport(fx["20-bad_chain.json"].clone())),
            VerifiedProxyState::Unknown,
        );
        let err_chain = bad_chain.chain_id().unwrap_err();
        assert!(err_chain.contains("424242") && err_chain.contains("isn't configured"), "{err_chain}");
        assert!(err_chain.contains("Ethereum RPC app (eth_rpc_ui)"), "{err_chain}");
        assert!(!err_chain.contains("Ethereum settings"), "{err_chain}");
        assert!(!err_chain.contains('{'));

        // Pruned provider on eth_getProof
        struct PrunedProofTransport;
        impl EthModuleTransport for PrunedProofTransport {
            fn raw_rpc(&self, _: u64, method: &str, _: &Value) -> Result<Value, EthModuleFail> {
                assert_eq!(method, "eth_getProof");
                Err(EthModuleFail::Rpc {
                    code: Some(-32000),
                    message: "missing trie node 0xabc (path ) state is not available".into(),
                })
            }
        }
        let pruned = LogosEthModule::with_verified_proxy(
            11_155_111,
            std::sync::Arc::new(PrunedProofTransport),
            VerifiedProxyState::Off,
        );
        let err_proof = pruned.get_proof(&[0x11; 20], &[[0u8; 32]], 12_000_000).unwrap_err();
        assert!(err_proof.contains("historical state"), "{err_proof}");
        assert!(err_proof.contains("RPC for storage proofs"), "{err_proof}");
        assert!(err_proof.contains("Ethereum RPC app (eth_rpc_ui)"), "{err_proof}");
        assert!(!err_proof.contains("Ethereum settings"), "{err_proof}");
        assert!(!err_proof.contains('{'));
    }

    #[test]
    fn probe_eth_module_status_covers_ready_proxy_on_not_loaded_and_unconfigured() {
        let fx: Value = serde_json::from_str(include_str!("../testdata/eth/eth_rpc_module.json")).unwrap();

        // 1) Not loaded
        let st_unloaded = probe_eth_module_status(&UnloadedEthModuleTransport, 11_155_111);
        assert!(!st_unloaded.loaded);
        assert_eq!(st_unloaded.status, "not_loaded");
        assert_eq!(st_unloaded.error.as_deref(), Some(LOGOS_ETH_NOT_LOADED));

        // 2) Ready with fixtures (Sepolia configured, verified proxy off, head block 0xbd332d = 12,399,405)
        struct FixtureStatusTransport {
            fx: Value,
            proxy_on: bool,
        }
        impl EthModuleTransport for FixtureStatusTransport {
            fn raw_rpc(&self, _: u64, _: &str, _: &Value) -> Result<Value, EthModuleFail> {
                Err(EthModuleFail::NotLoaded)
            }
            fn call_module(&self, method: &str, args: &Value) -> Result<Value, EthModuleFail> {
                match method {
                    "config_status" => parse_eth_module_envelope(&self.fx["03-config_status.json"]),
                    "verified_proxy_status" => {
                        if self.proxy_on {
                            Ok(json!({
                                "ok": true,
                                "chainId": args[0],
                                "mode": "required",
                                "state": "ready",
                                "usable": true,
                                "blocking": false,
                                "message": "Verified proxy ready",
                            }))
                        } else {
                            parse_eth_module_envelope(&self.fx["23-verified_proxy_status.json"])
                        }
                    }
                    "block_number" => {
                        if args[0].as_u64() == Some(11_155_111) {
                            parse_eth_module_envelope(&self.fx["05-block_number.json"])
                        } else {
                            parse_eth_module_envelope(&self.fx["20-bad_chain.json"])
                        }
                    }
                    _ => Err(EthModuleFail::NotLoaded),
                }
            }
        }

        let st_ready = probe_eth_module_status(&FixtureStatusTransport { fx: fx.clone(), proxy_on: false }, 11_155_111);
        assert!(st_ready.loaded && st_ready.chain_configured);
        assert_eq!(st_ready.verified_proxy, Some(false));
        assert_eq!(st_ready.head_block, Some(0xbd332d));
        assert_eq!(st_ready.status, "ready");
        assert!(st_ready.summary.contains("12,399,405") && st_ready.summary.contains("verified proxy off"), "{}", st_ready.summary);

        let st_on = probe_eth_module_status(&FixtureStatusTransport { fx: fx.clone(), proxy_on: true }, 11_155_111);
        assert_eq!(st_on.verified_proxy, Some(true));
        assert!(st_on.summary.contains("verified proxy on"), "{}", st_on.summary);

        // 3) Loaded, chain not configured (424242 not in 03-config_status.json)
        let st_unconf = probe_eth_module_status(&FixtureStatusTransport { fx, proxy_on: false }, 424_242);
        assert!(st_unconf.loaded && !st_unconf.chain_configured);
        assert_eq!(st_unconf.status, "unconfigured");
        assert!(st_unconf.summary.contains("424242 not configured"), "{}", st_unconf.summary);
        let unconf_detail = st_unconf.detail.as_deref().unwrap();
        assert!(unconf_detail.contains("Ethereum RPC app (eth_rpc_ui)"), "{unconf_detail}");
        assert!(!unconf_detail.contains("Ethereum settings"), "{unconf_detail}");
        assert_eq!(st_unconf.error.as_deref(), Some(unconf_detail));

        // Check that the v2-demo __unconfigured fixture matches the live error sentence.
        let unconf_fx_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/v2-demo/eth_module_status__unconfigured.json");
        if unconf_fx_path.exists() {
            let unconf_fx: Value = serde_json::from_str(&std::fs::read_to_string(&unconf_fx_path).unwrap()).unwrap();
            let live_unconf = EthModuleFail::UnknownChain {
                chain_id: Some(11_155_111),
                message: "no configuration for chain 11155111".into(),
            }
            .format_for_method(11_155_111, "config_status");
            assert_eq!(unconf_fx["value"]["detail"].as_str(), Some(live_unconf.as_str()));
            assert_eq!(unconf_fx["value"]["error"].as_str(), Some(live_unconf.as_str()));
        }
    }

    #[test]
    fn logos_eth_module_init_defaults_runs_once_first_retries_after_not_loaded_and_never_blocks_reads() {
        let fx: Value = serde_json::from_str(include_str!("../testdata/eth/eth_rpc_module.json")).unwrap();

        #[derive(Clone, Debug, PartialEq, Eq)]
        enum InitReply {
            AppliedTrue,
            AppliedFalse,
            UpstreamError,
        }

        struct RecordingTransport {
            fx: Value,
            calls: std::sync::Mutex<Vec<(String, Value)>>,
            loaded: std::sync::atomic::AtomicBool,
            seeded: std::sync::atomic::AtomicBool,
            init_reply: std::sync::Mutex<InitReply>,
            fail_raw_unknown_chain_even_when_seeded: std::sync::atomic::AtomicBool,
        }

        impl RecordingTransport {
            fn new(fx: Value) -> Self {
                Self {
                    fx,
                    calls: std::sync::Mutex::new(Vec::new()),
                    loaded: std::sync::atomic::AtomicBool::new(true),
                    seeded: std::sync::atomic::AtomicBool::new(false),
                    init_reply: std::sync::Mutex::new(InitReply::AppliedTrue),
                    fail_raw_unknown_chain_even_when_seeded: std::sync::atomic::AtomicBool::new(false),
                }
            }

            fn take_calls(&self) -> Vec<(String, Value)> {
                std::mem::take(&mut *self.calls.lock().unwrap())
            }
        }

        impl EthModuleTransport for RecordingTransport {
            fn raw_rpc(&self, chain_id: u64, method: &str, params: &Value) -> Result<Value, EthModuleFail> {
                self.calls.lock().unwrap().push((format!("raw_rpc:{method}"), params.clone()));
                if !self.loaded.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(EthModuleFail::NotLoaded);
                }
                if !self.seeded.load(std::sync::atomic::Ordering::SeqCst)
                    || self.fail_raw_unknown_chain_even_when_seeded.load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(EthModuleFail::UnknownChain {
                        chain_id: Some(chain_id),
                        message: format!("no configuration for chain {chain_id}"),
                    });
                }
                match method {
                    "eth_chainId" => parse_eth_module_envelope(&self.fx["06-chain_id.json"]),
                    "eth_getBlockByNumber" => parse_eth_module_envelope(&self.fx["07-block_finalized.json"]),
                    "eth_call" => parse_eth_module_envelope(&self.fx["10-eth_call_admin.json"]),
                    "eth_getProof" => parse_eth_module_envelope(&self.fx["16-get_proof.json"]),
                    "eth_getCode" => parse_eth_module_envelope(&self.fx["13-get_code.json"]),
                    _ => Ok(json!("0x0")),
                }
            }

            fn call_module(&self, method: &str, args: &Value) -> Result<Value, EthModuleFail> {
                self.calls.lock().unwrap().push((method.to_owned(), args.clone()));
                if !self.loaded.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(EthModuleFail::NotLoaded);
                }
                match method {
                    "init_defaults" => match *self.init_reply.lock().unwrap() {
                        InitReply::AppliedTrue => {
                            self.seeded.store(true, std::sync::atomic::Ordering::SeqCst);
                            parse_eth_module_envelope(&self.fx["01-init_defaults.json"])
                        }
                        InitReply::AppliedFalse => {
                            self.seeded.store(true, std::sync::atomic::Ordering::SeqCst);
                            Ok(json!({ "ok": true, "applied": false, "seeded": {} }))
                        }
                        InitReply::UpstreamError => Err(EthModuleFail::Upstream {
                            code: Some("init_failed".into()),
                            message: "disk read-only".into(),
                        }),
                    },
                    "config_status" => {
                        if self.seeded.load(std::sync::atomic::Ordering::SeqCst) {
                            parse_eth_module_envelope(&self.fx["03-config_status.json"])
                        } else {
                            Ok(json!({ "ok": true, "state": "unconfigured", "chains": [] }))
                        }
                    }
                    "verified_proxy_status" => parse_eth_module_envelope(&self.fx["23-verified_proxy_status.json"]),
                    "block_number" => {
                        if self.seeded.load(std::sync::atomic::Ordering::SeqCst) {
                            parse_eth_module_envelope(&self.fx["05-block_number.json"])
                        } else {
                            parse_eth_module_envelope(&self.fx["20-bad_chain.json"])
                        }
                    }
                    _ => Err(EthModuleFail::NotLoaded),
                }
            }
        }

        // 1) Fresh module: init_defaults([]) comes first (even before verified_proxy_status) and
        //    only once across many reads (chain_id, call, block, get_proof, code_len).
        let t = std::sync::Arc::new(RecordingTransport::new(fx.clone()));
        let src = LogosEthModule::new(11_155_111, t.clone());
        assert_eq!(src.chain_id().unwrap(), 11_155_111);
        assert_eq!(src.call(&[0xaa; 20], &calldata("admin()", &[])).unwrap().len(), 32);
        assert_eq!(src.block("finalized").unwrap().number, 0xbd32e3);
        assert!(src.get_proof(&[0xaa; 20], &[[0u8; 32]], 0xbd32e3).unwrap()["accountProof"].is_array());
        assert!(src.code_len(&[0xaa; 20]).unwrap() > 0);
        let calls = t.take_calls();
        assert_eq!(calls[0], ("init_defaults".to_owned(), json!([])), "init_defaults must be the first call: {calls:?}");
        assert_eq!(calls[1].0, "verified_proxy_status");
        assert_eq!(
            calls.iter().filter(|(m, _)| m == "init_defaults").count(),
            1,
            "init_defaults must run only once across many reads: {calls:?}"
        );

        // 2) Loaded -> NotLoaded -> reloaded (fresh/unseeded again): init_defaults runs again once.
        t.loaded.store(false, std::sync::atomic::Ordering::SeqCst);
        t.seeded.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(src.chain_id().unwrap_err(), LOGOS_ETH_NOT_LOADED);
        let unloaded_calls = t.take_calls();
        assert_eq!(unloaded_calls.iter().filter(|(m, _)| m == "init_defaults").count(), 0);
        assert!(!src.init.is_done(), "NotLoaded must clear the done mark");

        t.loaded.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(src.chain_id().unwrap(), 11_155_111);
        assert_eq!(src.chain_id().unwrap(), 11_155_111);
        let reloaded_calls = t.take_calls();
        assert_eq!(reloaded_calls[0], ("init_defaults".to_owned(), json!([])));
        assert_eq!(reloaded_calls.iter().filter(|(m, _)| m == "init_defaults").count(), 1, "{reloaded_calls:?}");

        // 3) Starts NotLoaded -> later loaded: init_defaults runs again and seeds on first success.
        let t_late = std::sync::Arc::new(RecordingTransport::new(fx.clone()));
        t_late.loaded.store(false, std::sync::atomic::Ordering::SeqCst);
        let src_late = LogosEthModule::with_verified_proxy(11_155_111, t_late.clone(), VerifiedProxyState::Off);
        assert_eq!(src_late.chain_id().unwrap_err(), LOGOS_ETH_NOT_LOADED);
        t_late.take_calls();
        t_late.loaded.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(src_late.chain_id().unwrap(), 11_155_111);
        assert_eq!(src_late.chain_id().unwrap(), 11_155_111);
        let late_calls = t_late.take_calls();
        assert_eq!(late_calls[0], ("init_defaults".to_owned(), json!([])));
        assert_eq!(late_calls.iter().filter(|(m, _)| m == "init_defaults").count(), 1, "{late_calls:?}");

        // 4) applied: false is not an error, marks done, and lets the read run.
        let t_false = std::sync::Arc::new(RecordingTransport::new(fx.clone()));
        *t_false.init_reply.lock().unwrap() = InitReply::AppliedFalse;
        let src_false = LogosEthModule::with_verified_proxy(11_155_111, t_false.clone(), VerifiedProxyState::Off);
        assert_eq!(src_false.chain_id().unwrap(), 11_155_111);
        assert_eq!(src_false.chain_id().unwrap(), 11_155_111);
        let false_calls = t_false.take_calls();
        assert_eq!(false_calls[0], ("init_defaults".to_owned(), json!([])));
        assert_eq!(false_calls.iter().filter(|(m, _)| m == "init_defaults").count(), 1, "{false_calls:?}");

        // 5) An init_defaults error does NOT stop the read: the read runs and reports its own result/error.
        let t_err = std::sync::Arc::new(RecordingTransport::new(fx.clone()));
        *t_err.init_reply.lock().unwrap() = InitReply::UpstreamError;
        t_err.seeded.store(true, std::sync::atomic::Ordering::SeqCst);
        let src_err = LogosEthModule::with_verified_proxy(11_155_111, t_err.clone(), VerifiedProxyState::Off);
        assert_eq!(src_err.chain_id().unwrap(), 11_155_111);
        let err_ok_calls = t_err.take_calls();
        assert_eq!(err_ok_calls[0], ("init_defaults".to_owned(), json!([])));
        assert_eq!(err_ok_calls[1].0, "raw_rpc:eth_chainId");

        // When the read itself also fails, the caller gets the read's own error (not init_defaults's).
        t_err.fail_raw_unknown_chain_even_when_seeded.store(true, std::sync::atomic::Ordering::SeqCst);
        let read_err = src_err.chain_id().unwrap_err();
        assert!(read_err.contains("isn't configured"), "expected read's own error, got: {read_err}");
        assert!(!read_err.contains("disk read-only"), "must not surface init_defaults error: {read_err}");

        // 6) probe_eth_module_status calls init_defaults first so a fresh module reports ready.
        let t_status = std::sync::Arc::new(RecordingTransport::new(fx));
        let st = probe_eth_module_status(t_status.as_ref(), 11_155_111);
        assert_eq!(st.status, "ready", "{st:?}");
        assert!(st.loaded && st.chain_configured);
        assert_eq!(st.head_block, Some(0xbd332d));
        let st_calls = t_status.take_calls();
        assert_eq!(st_calls[0], ("init_defaults".to_owned(), json!([])));
        assert_eq!(st_calls[1].0, "config_status");

        // 7) Lock is not held across the init_defaults transport call (re-entering EthModuleInitState does not deadlock).
        struct LockCheckTransport {
            init: std::sync::Arc<EthModuleInitState>,
            saw_unlocked: std::sync::atomic::AtomicBool,
        }
        impl EthModuleTransport for LockCheckTransport {
            fn raw_rpc(&self, _: u64, _: &str, _: &Value) -> Result<Value, EthModuleFail> {
                Ok(json!("0xaa36a7"))
            }
            fn call_module(&self, method: &str, _: &Value) -> Result<Value, EthModuleFail> {
                if method == "init_defaults" {
                    assert!(!self.init.is_done());
                    self.init.reset();
                    self.saw_unlocked.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(json!({ "ok": true, "applied": true }))
            }
        }
        let shared_init = std::sync::Arc::new(EthModuleInitState::new());
        let lock_t = std::sync::Arc::new(LockCheckTransport {
            init: shared_init.clone(),
            saw_unlocked: std::sync::atomic::AtomicBool::new(false),
        });
        let lock_src = LogosEthModule::with_state(11_155_111, lock_t.clone(), VerifiedProxyState::Off, shared_init.clone());
        assert_eq!(lock_src.chain_id().unwrap(), 11_155_111);
        assert!(lock_t.saw_unlocked.load(std::sync::atomic::Ordering::SeqCst));
        assert!(shared_init.is_done());
    }
}
