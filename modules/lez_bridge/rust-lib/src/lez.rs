// SPDX-License-Identifier: MIT OR Apache-2.0
//! LEZ reads over plain JSON-RPC, from this module's own process, with no LEZ library and no
//! CLI: the bridge Config, the root and nullifier PDAs, accounts' nonces and balances, a
//! transaction's block, and the claim relay's two methods (`bridge_relayInfo`,
//! `bridge_relayClaim`), which the bridge test network's RPC filter serves
//! (`public-demo/proxy/lez-rpc-proxy.py --relay`). Layouts: `public-demo/WALLET-READ.md`.
//!
//! The Names Wallet path of a public claim needs nothing else from LEZ: the wallet builds and
//! signs the transaction (`propose_relayed_call`) and the relay sends it. Unlike the CLI, this
//! reads any http(s) endpoint, the public one included: it only reads, and the one write it can
//! make is handing the relay a transaction the wallet signed after the person approved it.

use crate::util::{sha256, to_hex};
use serde_json::{json, Value};
use std::time::Duration;

/// The native token program id (32 zero bytes).
pub const NATIVE: &str = "11111111111111111111111111111111";
/// `for_public_pda`'s prefix (LEZ v0.4.0-rc3 `lee/state_machine/core/src/program/mod.rs`).
const PDA_PREFIX: &[u8; 32] = b"/LEE/v0.2/AccountId/PDA/\0\0\0\0\0\0\0\0";
pub const CONFIG_SEED: [u8; 32] = *b"/RFP022/bridge/config/v1/000000/";
const ROOT_SEED_DOMAIN: &[u8] = b"/RFP022/bridge/root/v1";
const NULLIFIER_SEED_DOMAIN: &[u8] = b"/RFP022/bridge/claim-nullifier/v1";
const ATTEST_STORE_SEED_DOMAIN: &[u8] = b"/RFP021/attest/store/v1";
const ATTEST_ANCHOR_SEED_DOMAIN: &[u8] = b"/RFP021/attest/anchor/v1";
pub const ANCHOR_KIND_BLOCK_HASH: u8 = 1;
pub const ANCHOR_KIND_STATE_ROOT: u8 = 2;

pub fn b58(bytes: &[u8; 32]) -> String {
    bs58::encode(bytes).into_string()
}

/// A public PDA: `SHA256(prefix | program | seed)`.
pub fn pda(program: &[u8; 32], seed: &[u8; 32]) -> [u8; 32] {
    sha256(&[PDA_PREFIX, program, seed])
}

pub fn root_seed(root: &[u8; 32]) -> [u8; 32] {
    sha256(&[ROOT_SEED_DOMAIN, root])
}

pub fn nullifier_seed(nullifier: &[u8; 32]) -> [u8; 32] {
    sha256(&[NULLIFIER_SEED_DOMAIN, nullifier])
}

pub fn attest_store_seed(instance: &[u8; 32]) -> [u8; 32] {
    sha256(&[ATTEST_STORE_SEED_DOMAIN, instance])
}

pub fn attest_store_pda(program: &[u8; 32], instance: &[u8; 32]) -> [u8; 32] {
    pda(program, &attest_store_seed(instance))
}

pub fn attest_anchor_seed(instance: &[u8; 32], kind: u8, value: &[u8; 32]) -> [u8; 32] {
    sha256(&[ATTEST_ANCHOR_SEED_DOMAIN, instance, &[kind], value])
}

pub fn attest_anchor_pda(program: &[u8; 32], instance: &[u8; 32], kind: u8, value: &[u8; 32]) -> [u8; 32] {
    pda(program, &attest_anchor_seed(instance, kind, value))
}

/// An RPC failure, with what it means for the person.
#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    /// `unreachable`, `rate_limited`, `relay_busy`, `relay_unavailable`, `refused`,
    /// `reply_too_large`, `block_too_large`, `out_of_range`.
    pub code: &'static str,
    pub message: String,
    /// Seconds the endpoint asked to wait (HTTP `Retry-After`).
    pub retry_after: Option<u64>,
    /// True when the request failed transiently (transport error / timeout, HTTP 502/503/504,
    /// or Cloudflare origin errors 520..=527 / 530) and a safe read such as `getBlockRange` may
    /// retry it.
    pub transient: bool,
    /// True when the request provably never left or was rejected before submission (connection
    /// refused / DNS failure before sending, HTTP 429, HTTP 503 relay busy, HTTP 502/503 relay
    /// "nothing was sent"). False for ambiguous failures (timeout, 5xx after send, garbage/short
    /// reply) where a write may have reached the relay or chain.
    pub not_sent: bool,
    /// HTTP status code when the failure came from an HTTP error status (e.g. 400, 404, 429, 500, 503).
    pub http_status: Option<u16>,
    /// True when the HTTP body could not be read or parsed as JSON (garbage/truncated reply).
    pub unreadable_reply: bool,
    /// JSON-RPC `error.code` when the response carried a JSON-RPC error object (`None` when absent).
    pub rpc_code: Option<i64>,
    /// True when the reply carried a JSON object body (as opposed to HTML/plain text/empty body).
    pub json_body: bool,
}

impl Problem {
    pub fn new(code: &'static str, message: String) -> Problem {
        Problem {
            code,
            message,
            retry_after: None,
            transient: false,
            not_sent: false,
            http_status: None,
            unreadable_reply: false,
            rpc_code: None,
            json_body: false,
        }
    }

    pub fn transient(code: &'static str, message: String) -> Problem {
        Problem {
            code,
            message,
            retry_after: None,
            transient: true,
            not_sent: false,
            http_status: None,
            unreadable_reply: false,
            rpc_code: None,
            json_body: false,
        }
    }

    pub fn is_transient(&self) -> bool {
        self.transient
    }

    /// True when this failure proves the request never left or was never submitted by the relay,
    /// so re-posting after backoff is safe without waiting out confirm patience.
    pub fn is_not_sent(&self) -> bool {
        self.not_sent || matches!(self.code, "rate_limited" | "relay_busy")
    }
}

/// Where the LEZ reads go. `Http` in the module; tests use [`Rpc::Recorded`].
pub trait LezRpc {
    fn call(&self, method: &str, params: Value) -> Result<Value, Problem>;
    fn describe(&self) -> String;
}

pub struct Http {
    pub url: String,
    pub timeout: Duration,
}

/// Relay/settlement HTTP call timeout in milliseconds (150 s, matching `Http::timeout_for`).
pub(crate) const RELAY_CALL_TIMEOUT_MS: u64 = 150_000;

impl Http {
    pub fn new(url: &str) -> Http {
        Http { url: url.to_owned(), timeout: Duration::from_secs(20) }
    }

    /// Per-method HTTP timeout: 150 s for relay/settlement sends (`bridge_relayClaim`,
    /// `bridge_relayBurn`, `bridge_settle`), 30 s for `getBlockRange` (matching the public
    /// proxy's limit), and `self.timeout` (20 s) for every other read.
    pub(crate) fn timeout_for(&self, method: &str) -> Duration {
        match method {
            // The relay checks, co-signs and submits within one call (up to two minutes).
            "bridge_relayClaim" | "bridge_relayPrivateClaim" | "bridge_relayBurn" | "bridge_settle" => Duration::from_millis(RELAY_CALL_TIMEOUT_MS),
            "getBlockRange" => Duration::from_secs(30),
            _ => self.timeout,
        }
    }
}

/// Clamped bounds (seconds) for an HTTP `Retry-After` header.
pub const MIN_RETRY_AFTER_S: u64 = 1;
pub const MAX_RETRY_AFTER_S: u64 = 60;

/// Parses an HTTP `Retry-After` delay-seconds header, clamping any valid integer into `1..=60`
/// seconds. A missing or unparsable header stays `None`.
pub fn parse_retry_after(header: Option<&str>) -> Option<u64> {
    header?
        .trim()
        .parse::<u64>()
        .ok()
        .map(|s| s.clamp(MIN_RETRY_AFTER_S, MAX_RETRY_AFTER_S))
}

const MAX_RPC_SAID_CHARS: usize = 400;

fn clip_said(s: &str) -> String {
    s.chars().take(MAX_RPC_SAID_CHARS).collect()
}

pub(crate) fn http_status_problem(url: &str, method: &str, code: u16, retry_after: Option<u64>, text: &str) -> Problem {
    let parsed = serde_json::from_str::<Value>(text).ok();
    let json_body = parsed.as_ref().is_some_and(Value::is_object);
    let rpc_code = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(|e| e.get("code"))
        .and_then(Value::as_i64);
    let said = parsed
        .as_ref()
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .or_else(|| v["error"].as_str())
                .map(clip_said)
        })
        .unwrap_or_default();
    let said_low = said.to_ascii_lowercase();
    let mut not_sent = false;
    let mut p = match code {
        429 => {
            not_sent = true;
            Problem::new("rate_limited", format!("the bridge test network's endpoint asks us to slow down ({said}); wait a little and try again"))
        }
        // The RPC proxy answers HTTP 503 "relay busy; retry later" / "settlement busy; retry later"
        // / "faucet busy; retry later" / "server busy; retry later[; nothing was sent]" BEFORE
        // forwarding: nothing was sent.
        503 if said_low.contains("relay busy") => {
            not_sent = true;
            Problem::new("relay_busy", "the bridge's relay is busy with another claim".to_owned())
        }
        503 if said_low.contains("settlement busy") => {
            not_sent = true;
            Problem::new("relay_busy", "the bridge's settlement service is busy; try again shortly".to_owned())
        }
        503 if said_low.contains("faucet busy") => {
            not_sent = true;
            Problem::new("relay_busy", "the bridge's faucet is busy; try again shortly".to_owned())
        }
        503 if said_low.contains("server busy") => {
            not_sent = true;
            Problem::new("relay_busy", "the bridge's endpoint is busy; try again shortly".to_owned())
        }
        // Only an explicit "nothing was sent" proves a 502/503 failed before leaving the proxy.
        502 | 503 if said_low.contains("nothing was sent") => {
            not_sent = true;
            Problem::new("relay_unavailable", "the bridge's relay is not answering right now; nothing was sent".to_owned())
        }
        // Older proxies return an empty HTTP 503 at their connection limit, before forwarding.
        // Non-empty non-JSON 503 (e.g. an HTML gateway error page) stays ambiguous.
        503 if text.trim().is_empty() => {
            not_sent = true;
            Problem::new("unreachable", format!("{url} answered HTTP {code} to {method}"))
        }
        // A bare 502 "relay unavailable" happens on any failure AFTER the proxy forwarded the
        // request (including its 120 s timeout while the relayer is still working): ambiguous!
        502 if said_low.contains("relay") => {
            Problem::new("relay_unavailable", "the bridge's relay is not answering right now".to_owned())
        }
        // Cloudflare origin-connection failures (521 refused, 522 connect timeout, 523 unreachable,
        // 525/526 TLS failed, 530 tunnel down) never reached the origin: nothing was sent.
        // 520 and 524 happen after the origin had the request and stay ambiguous.
        521 | 522 | 523 | 525 | 526 | 530 => {
            not_sent = true;
            Problem::new("unreachable", format!("{url} answered HTTP {code} to {method}{}", if said.is_empty() { String::new() } else { format!(": {said}") }))
        }
        _ => Problem::new("unreachable", format!("{url} answered HTTP {code} to {method}{}", if said.is_empty() { String::new() } else { format!(": {said}") })),
    };
    p.retry_after = retry_after;
    p.transient = matches!(code, 502 | 503 | 504 | 520..=527 | 530);
    p.not_sent = not_sent;
    p.http_status = Some(code);
    p.rpc_code = rpc_code;
    p.json_body = json_body;
    p
}

pub(crate) fn http_transport_problem(url: &str, err: impl std::fmt::Display) -> Problem {
    Problem::transient("unreachable", format!("could not reach {url} ({err})"))
}

pub(crate) fn http_transport_not_sent(url: &str, err: impl std::fmt::Display) -> Problem {
    let mut p = Problem::transient("unreachable", format!("could not reach {url} ({err})"));
    p.not_sent = true;
    p
}

pub(crate) fn http_ureq_transport_problem(url: &str, err: &ureq::Transport) -> Problem {
    let before_send = matches!(
        err.kind(),
        ureq::ErrorKind::Dns
            | ureq::ErrorKind::ConnectionFailed
            | ureq::ErrorKind::InvalidUrl
            | ureq::ErrorKind::UnknownScheme
            | ureq::ErrorKind::ProxyConnect
            | ureq::ErrorKind::ProxyUnauthorized
            | ureq::ErrorKind::InsecureRequestHttpsOnly
    ) || std::error::Error::source(err)
        .and_then(|s| s.downcast_ref::<std::io::Error>())
        .is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionRefused);
    if before_send {
        http_transport_not_sent(url, err)
    } else {
        http_transport_problem(url, err)
    }
}

pub(crate) fn http_body_problem(url: &str, err: &std::io::Error) -> Problem {
    let mut p = Problem::new("unreachable", format!("{url} answered something that isn't JSON: {err}"));
    p.transient = matches!(
        err.kind(),
        std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionAborted
    );
    p.unreadable_reply = true;
    p
}

/// JSON-RPC error code returned by LEZ when a reply exceeds the server's max response size.
pub const JSONRPC_RESPONSE_TOO_BIG: i64 = -32008;

pub(crate) fn rpc_response_result(url: &str, method: &str, v: Value) -> Result<Value, Problem> {
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        let said = clip_said(err["message"].as_str().unwrap_or("error"));
        let rpc_code = err.get("code").and_then(Value::as_i64);
        let mut p = if rpc_code == Some(JSONRPC_RESPONSE_TOO_BIG) {
            let message = format!("{url} answered {method} with a reply too large: {said}");
            if method == "getBlockRange" {
                // Same kind of problem as `reply_too_large_problem`: a smaller range fits.
                Problem::transient("reply_too_large", message)
            } else {
                Problem::new("reply_too_large", message)
            }
        } else {
            Problem::new("refused", format!("{url} refused {method}: {said}"))
        };
        p.rpc_code = rpc_code;
        p.json_body = true;
        return Err(p);
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

pub(crate) fn http_reply_limit(method: &str) -> usize {
    if method == "getBlockRange" {
        crate::util::MAX_BLOCK_RANGE_REPLY_BYTES
    } else {
        crate::util::MAX_RPC_REPLY_BYTES
    }
}

fn reply_too_large_problem(url: &str, method: &str, limit: usize) -> Problem {
    let mb = (limit / (1024 * 1024)).max(1);
    let message = format!("{url} answered {method} with a reply larger than {mb} MB");
    if method == "getBlockRange" {
        // A smaller range fits: the readers halve their range on a transient problem.
        Problem::transient("reply_too_large", message)
    } else {
        Problem::new("reply_too_large", message)
    }
}

pub(crate) fn read_http_json_reply<R: std::io::Read>(url: &str, method: &str, reader: R, limit: usize) -> Result<Value, Problem> {
    let bytes = crate::util::read_bounded(reader, limit).map_err(|e| match e {
        crate::util::BoundedReadError::TooLarge { limit } => reply_too_large_problem(url, method, limit),
        crate::util::BoundedReadError::Io(io_err) => http_body_problem(url, &io_err),
    })?;
    serde_json::from_slice::<Value>(&bytes).map_err(|e| {
        let mut p = Problem::new("unreachable", format!("{url} answered something that isn't JSON: {e}"));
        p.unreadable_reply = true;
        p
    })
}

pub(crate) fn read_http_error_body<R: std::io::Read>(url: &str, method: &str, reader: R, limit: usize) -> Result<String, Problem> {
    match crate::util::read_bounded(reader, limit) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(crate::util::BoundedReadError::TooLarge { limit }) => Err(reply_too_large_problem(url, method, limit)),
        Err(crate::util::BoundedReadError::Io(_)) => Ok(String::new()),
    }
}

impl LezRpc for Http {
    fn describe(&self) -> String {
        self.url.clone()
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        let timeout = self.timeout_for(method);
        let limit = http_reply_limit(method);
        let agent = ureq::AgentBuilder::new().timeout_connect(crate::eth::CONNECT_TIMEOUT).timeout(timeout).user_agent("logos-lez-bridge-module/0.1").build();
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let reply = match agent.post(&self.url).set("Content-Type", "application/json").send_json(body) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let after = parse_retry_after(r.header("Retry-After"));
                let text = read_http_error_body(&self.url, method, r.into_reader(), crate::util::MAX_RPC_REPLY_BYTES)?;
                return Err(http_status_problem(&self.url, method, code, after, &text));
            }
            Err(ureq::Error::Transport(t)) => return Err(http_ureq_transport_problem(&self.url, &t)),
        };
        let v = read_http_json_reply(&self.url, method, reply.into_reader(), limit)?;
        rpc_response_result(&self.url, method, v)
    }
}

/// What a read says when the endpoint kept answering "slow down" past the call's budget.
pub const BUSY_TEXT: &str = "The bridge's endpoint is busy; trying again shortly.";

/// The deployment's endpoint, patient with its rate limits: a read answered HTTP 429 ("slow down",
/// the RPC filter's per-client buckets or the edge's rule) is asked again after the endpoint's
/// `Retry-After` (1 to 10 s), until `budget_ms` is spent; then it answers `rate_limited` with
/// [`BUSY_TEXT`]. A 429 is never "taken", so asking again is safe. The relay's two sends
/// (`bridge_relayClaim`, `bridge_relayBurn`) are passed through: their callers retry on their own
/// schedule (the claim job, the send-back's next poll).
pub struct Patient {
    pub inner: std::sync::Arc<dyn LezRpc + Send + Sync>,
    pub budget_ms: u64,
}

/// The time a call may spend waiting out 429s.
pub const PATIENCE_MS: u64 = 20_000;

impl Patient {
    pub fn new(inner: std::sync::Arc<dyn LezRpc + Send + Sync>) -> Patient {
        Patient { inner, budget_ms: PATIENCE_MS }
    }
}

impl LezRpc for Patient {
    fn describe(&self) -> String {
        self.inner.describe()
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        let started = crate::wallet::clock::now_ms();
        loop {
            match self.inner.call(method, params.clone()) {
                Err(p) if p.code == "rate_limited" && !matches!(method, "bridge_relayClaim" | "bridge_relayPrivateClaim" | "bridge_relayBurn" | "bridge_settle") => {
                    let wait = p.retry_after.unwrap_or(2).clamp(1, 10) * 1000;
                    if crate::wallet::clock::now_ms().saturating_sub(started) + wait > self.budget_ms {
                        return Err(Problem {
                            code: "rate_limited",
                            message: BUSY_TEXT.to_owned(),
                            retry_after: p.retry_after,
                            transient: false,
                            not_sent: true,
                            http_status: Some(429),
                            unreadable_reply: false,
                            rpc_code: None,
                            json_body: false,
                        });
                    }
                    crate::wallet::clock::sleep_ms(wait);
                }
                other => return other,
            }
        }
    }
}

/// The blocks `from..=to` (`getBlockRange`, at most `MAX_RANGE` a call), searched for `needle`:
/// the first block holding it, and the last block read. On a failed read: the block read last
/// before it (so a scan resumes there) and the problem.
///
/// Every `getBlockRange` call takes a permit from the module-wide `BlockPacer`
/// (`crate::lez_blocks::pacer_for`) and honours the shared HTTP 429 pause (up to [`PATIENCE_MS`]
/// per range). `scan_blocks` never sleeps on transient failures: on a transient failure
/// ([`Problem::is_transient`]), it halves its range size (`100 -> 50 -> 25`) and asks the same
/// first block again at once while total elapsed time is under [`SCAN_BUDGET_MS`]. When the budget
/// is spent, after the third transient failure at `<= 25` blocks, or on any non-transient failure
/// immediately, it returns the problem with `last` kept.
pub const MAX_RANGE: u64 = 100;
/// Highest accepted LEZ block height from `getLastBlockId`. Heights at or above this ceiling
/// are refused as real (non-transient) errors so range arithmetic can never overflow `u64`.
pub const MAX_BLOCK_HEIGHT: u64 = u64::MAX - 1_000_000;

/// Parses and range-checks a `getLastBlockId` JSON result.
pub fn parse_tip_height(v: &Value) -> Result<u64, Problem> {
    let Some(tip) = v.as_u64() else {
        return Err(Problem::new("unreachable", "getLastBlockId gave no block height".to_owned()));
    };
    if tip >= MAX_BLOCK_HEIGHT {
        return Err(Problem::new(
            "out_of_range",
            format!("getLastBlockId gave an out-of-range block height ({tip})"),
        ));
    }
    Ok(tip)
}

/// Smallest `getBlockRange` size `scan_blocks` shrinks to after transient failures.
pub const MIN_SCAN_RANGE: u64 = 25;
/// Total time budget (ms) for one `scan_blocks` call before stopping with `last` kept rather than
/// starting another range read or transient retry.
pub const SCAN_BUDGET_MS: u64 = 35_000;
/// Reply latency threshold (ms) below which every read in a poll must finish for the remembered
/// `scan_range` to double back up toward [`MAX_RANGE`].
pub const SCAN_FAST_READ_MS: u64 = 3_000;
/// Number of transient failures at the smallest range size (`<= MIN_SCAN_RANGE`) for the same
/// first block before `scan_blocks` returns the problem with `last` kept.
pub const SCAN_MAX_TRANSIENT_AT_MIN: u32 = 3;

/// Result of [`scan_blocks`]: whether `needle` was found, the last block read cleanly, any
/// problem that stopped the scan, the range size it ended with, how many `getBlockRange` calls
/// were made, and whether every read succeeded quickly (`< SCAN_FAST_READ_MS`).
#[derive(Debug, Clone, PartialEq)]
pub struct ScanResult {
    pub found: Option<u64>,
    pub last: u64,
    pub problem: Option<Problem>,
    pub range_size: u64,
    pub reads: u64,
    pub all_fast: bool,
}

pub fn scan_blocks(
    rpc: &dyn LezRpc,
    data_dir: &std::path::Path,
    needle: &[u8; 32],
    from: u64,
    to: u64,
    start_range: u64,
) -> ScanResult {
    let pacer = crate::lez_blocks::pacer_for(data_dir);
    let started = crate::wallet::clock::now_ms();
    let mut last = from.saturating_sub(1);
    let mut a = from;
    let mut range_size = start_range.clamp(MIN_SCAN_RANGE, MAX_RANGE);
    let mut too_large_ceiling: Option<(u64, u64)> = None;
    let mut had_too_large = false;
    let mut fast_range_streak: u32 = 0;
    let mut reads = 0u64;
    let mut all_fast = true;
    while a <= to {
        if a > from && crate::wallet::clock::now_ms().saturating_sub(started) >= SCAN_BUDGET_MS {
            return ScanResult {
                found: None,
                last,
                problem: Some(Problem::transient(
                    "unreachable",
                    "the Logos block scan reached its time budget; trying again at the next check".to_owned(),
                )),
                range_size,
                reads,
                all_fast: false,
            };
        }
        let mut remaining_rl_ms = PATIENCE_MS;
        let mut transient_at_min: u32 = 0;
        let (b, got) = loop {
            let b = to.min(a.saturating_add(range_size - 1));
            let elapsed_before = crate::wallet::clock::now_ms().saturating_sub(started);
            let budget_left = SCAN_BUDGET_MS.saturating_sub(elapsed_before);
            if reads > 0 && budget_left == 0 {
                return ScanResult {
                    found: None,
                    last,
                    problem: Some(Problem::transient(
                        "unreachable",
                        "the Logos block scan reached its time budget; trying again at the next check".to_owned(),
                    )),
                    range_size,
                    reads,
                    all_fast: false,
                };
            }
            let permit = match pacer.acquire_for_scan(remaining_rl_ms.min(budget_left), budget_left) {
                crate::lez_blocks::ScanAcquire::Acquired { permit, rl_waited_ms } => {
                    if rl_waited_ms > 0 {
                        all_fast = false;
                    }
                    remaining_rl_ms = remaining_rl_ms.saturating_sub(rl_waited_ms);
                    permit
                }
                crate::lez_blocks::ScanAcquire::RateLimited { retry_after } => {
                    return ScanResult {
                        found: None,
                        last,
                        problem: Some(Problem {
                            code: "rate_limited",
                            message: BUSY_TEXT.to_owned(),
                            retry_after: Some(retry_after),
                            transient: false,
                            not_sent: true,
                            http_status: Some(429),
                            unreadable_reply: false,
                            rpc_code: None,
                            json_body: false,
                        }),
                        range_size,
                        reads,
                        all_fast: false,
                    };
                }
                crate::lez_blocks::ScanAcquire::BudgetExceeded => {
                    return ScanResult {
                        found: None,
                        last,
                        problem: Some(Problem::transient(
                            "unreachable",
                            "the Logos block scan reached its time budget; trying again at the next check".to_owned(),
                        )),
                        range_size,
                        reads,
                        all_fast: false,
                    };
                }
            };
            let call_started = crate::wallet::clock::now_ms();
            let res = rpc.call("getBlockRange", json!([a, b]));
            let call_elapsed = crate::wallet::clock::now_ms().saturating_sub(call_started);
            reads += 1;
            match res {
                Ok(v) => {
                    drop(permit);
                    if let Some((_, failed_end)) = too_large_ceiling {
                        if b.saturating_add(1) > failed_end.saturating_add(crate::lez_blocks::TOO_LARGE_CEILING_BLOCKS) {
                            too_large_ceiling = None;
                        }
                    }
                    if call_elapsed >= SCAN_FAST_READ_MS {
                        all_fast = false;
                        fast_range_streak = 0;
                    } else if had_too_large {
                        let max_range = too_large_ceiling
                            .map_or(MAX_RANGE, |(largest_failed, _)| (largest_failed / 2).max(1).min(MAX_RANGE));
                        if range_size < max_range {
                            fast_range_streak += 1;
                            if fast_range_streak >= crate::lez_blocks::FAST_REPLIES_FOR_RANGE_DOUBLE {
                                range_size = (range_size * 2).min(max_range);
                                fast_range_streak = 0;
                            }
                        }
                    }
                    break (b, v);
                }
                Err(p) if p.code == "rate_limited" => {
                    all_fast = false;
                    remaining_rl_ms = remaining_rl_ms.saturating_sub(call_elapsed);
                    let elapsed = crate::wallet::clock::now_ms().saturating_sub(started);
                    let budget_left = SCAN_BUDGET_MS.saturating_sub(elapsed);
                    #[cfg(test)]
                    if crate::wallet::stand_in::has_answers() && !pacer.has_active_worker() {
                        let wait_ms = p.retry_after.unwrap_or(2).clamp(1, 10) * 1000;
                        drop(permit);
                        if elapsed >= SCAN_BUDGET_MS || wait_ms > remaining_rl_ms || wait_ms > budget_left {
                            return ScanResult {
                                found: None,
                                last,
                                problem: Some(Problem {
                                    code: "rate_limited",
                                    message: BUSY_TEXT.to_owned(),
                                    retry_after: p.retry_after,
                                    transient: false,
                                    not_sent: true,
                                    http_status: Some(429),
                                    unreadable_reply: false,
                                    rpc_code: None,
                                    json_body: false,
                                }),
                                range_size,
                                reads,
                                all_fast: false,
                            };
                        }
                        remaining_rl_ms = remaining_rl_ms.saturating_sub(wait_ms);
                        crate::wallet::clock::sleep_ms(wait_ms);
                        continue;
                    }
                    let wait_ms = crate::lez_blocks::clamp_retry_after(p.retry_after).saturating_mul(1_000);
                    permit.note_rate_limited(p.retry_after);
                    if elapsed >= SCAN_BUDGET_MS || wait_ms > remaining_rl_ms || wait_ms > budget_left {
                        return ScanResult {
                            found: None,
                            last,
                            problem: Some(Problem {
                                code: "rate_limited",
                                message: BUSY_TEXT.to_owned(),
                                retry_after: p.retry_after,
                                transient: false,
                                not_sent: true,
                                http_status: Some(429),
                                unreadable_reply: false,
                                rpc_code: None,
                                json_body: false,
                            }),
                            range_size,
                            reads,
                            all_fast: false,
                        };
                    }
                    continue;
                }
                Err(p) if p.code == "reply_too_large" => {
                    drop(permit);
                    all_fast = false;
                    fast_range_streak = 0;
                    let span = b.saturating_sub(a).saturating_add(1);
                    if span <= 1 {
                        return ScanResult {
                            found: None,
                            last,
                            problem: Some(Problem::new(
                                "reply_too_large",
                                format!("Logos block {a} is too large to read"),
                            )),
                            range_size,
                            reads,
                            all_fast: false,
                        };
                    }
                    let half = (span / 2).max(1);
                    range_size = range_size.min(half).max(1);
                    too_large_ceiling = Some(match too_large_ceiling {
                        Some((prev_span, prev_end)) => (prev_span.max(span), prev_end.max(b)),
                        None => (span, b),
                    });
                    had_too_large = true;
                    if crate::wallet::clock::now_ms().saturating_sub(started) >= SCAN_BUDGET_MS {
                        return ScanResult {
                            found: None,
                            last,
                            problem: Some(p),
                            range_size,
                            reads,
                            all_fast: false,
                        };
                    }
                    continue;
                }
                Err(p) if p.is_transient() => {
                    drop(permit);
                    all_fast = false;
                    fast_range_streak = 0;
                    let at_min = b.saturating_sub(a).saturating_add(1) <= MIN_SCAN_RANGE;
                    range_size = range_size.min((range_size / 2).max(MIN_SCAN_RANGE));
                    if at_min {
                        transient_at_min += 1;
                        if transient_at_min >= SCAN_MAX_TRANSIENT_AT_MIN {
                            return ScanResult {
                                found: None,
                                last,
                                problem: Some(p),
                                range_size,
                                reads,
                                all_fast: false,
                            };
                        }
                    }
                    if crate::wallet::clock::now_ms().saturating_sub(started) >= SCAN_BUDGET_MS {
                        return ScanResult {
                            found: None,
                            last,
                            problem: Some(p),
                            range_size,
                            reads,
                            all_fast: false,
                        };
                    }
                    continue;
                }
                Err(p) => {
                    drop(permit);
                    return ScanResult {
                        found: None,
                        last,
                        problem: Some(p),
                        range_size,
                        reads,
                        all_fast: false,
                    };
                }
            }
        };
        let Some(list) = got.as_array() else {
            return ScanResult {
                found: None,
                last,
                problem: Some(Problem::new("unreachable", "getBlockRange gave no list".to_owned())),
                range_size,
                reads,
                all_fast: false,
            };
        };
        let want = b.saturating_sub(a).saturating_add(1) as usize;
        if list.is_empty() {
            return ScanResult {
                found: None,
                last,
                problem: Some(Problem::new(
                    "unreachable",
                    format!("getBlockRange({a}, {b}) returned 0 of {want} blocks"),
                )),
                range_size,
                reads,
                all_fast: false,
            };
        }
        for (k, blk) in list.iter().take(want).enumerate() {
            let blk_num = a + k as u64;
            if blk.is_null() {
                return ScanResult {
                    found: None,
                    last,
                    problem: Some(Problem::transient(
                        "unreachable",
                        format!("block {blk_num} from getBlockRange is missing (null)"),
                    )),
                    range_size,
                    reads,
                    all_fast: false,
                };
            }
            let Some(raw) = state_bytes(blk) else {
                return ScanResult {
                    found: None,
                    last,
                    problem: Some(Problem::new(
                        "unreachable",
                        format!("block {blk_num} from getBlockRange isn't readable bytes"),
                    )),
                    range_size,
                    reads,
                    all_fast: false,
                };
            };
            if raw.len() > crate::util::MAX_SINGLE_BLOCK_BYTES {
                let mb = crate::util::MAX_SINGLE_BLOCK_BYTES / (1024 * 1024);
                return ScanResult {
                    found: None,
                    last,
                    problem: Some(Problem::new(
                        "block_too_large",
                        format!("block {blk_num} from getBlockRange is larger than {mb} MB"),
                    )),
                    range_size,
                    reads,
                    all_fast: false,
                };
            }
            last = blk_num;
            if raw.windows(32).any(|w| w == needle) {
                return ScanResult {
                    found: Some(blk_num),
                    last: blk_num,
                    problem: None,
                    range_size,
                    reads,
                    all_fast: reads > 0 && all_fast,
                };
            }
        }
        if list.len() < want {
            return ScanResult {
                found: None,
                last,
                // A short (non-empty) reply: the readable prefix counts, and the next read asks
                // from there. Transient, so the send-back shows the slow-endpoint note, not an error.
                problem: Some(Problem::transient(
                    "unreachable",
                    format!("getBlockRange({a}, {b}) returned {} of {want} blocks", list.len()),
                )),
                range_size,
                reads,
                all_fast: false,
            };
        }
        last = b;
        if b == to {
            break;
        }
        match b.checked_add(1) {
            Some(next) => a = next,
            None => break,
        }
    }
    ScanResult {
        found: None,
        last,
        problem: None,
        range_size,
        reads,
        all_fast: reads > 0 && all_fast,
    }
}

/// Bytes of a JSON actor state or block entry: an array of numbers (getAccount/getBlockRange) or
/// base64 text. `Value::Null` is `None` (a null block is a missing block, never empty bytes).
pub fn state_bytes(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Array(a) => a.iter().map(|x| x.as_u64().filter(|n| *n < 256).map(|n| n as u8)).collect(),
        Value::String(s) => base64(s),
        _ => None,
    }
}

fn base64(s: &str) -> Option<Vec<u8>> {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = A.iter().position(|a| *a == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// `getAccount`: `None` for an account the chain has never seen.
pub fn account(rpc: &dyn LezRpc, id: &str) -> Result<Option<Value>, Problem> {
    let r = rpc.call("getAccount", json!([id]))?;
    Ok(if r.is_null() { None } else { Some(r) })
}

/// The actor state of `program` in an account (empty when absent).
pub fn actor_state(account: &Value, program: &str) -> Option<Vec<u8>> {
    let v = &account["data"]["actor_states"][program];
    if v.is_null() {
        return Some(Vec::new());
    }
    state_bytes(v)
}

pub fn le_u128(b: &[u8]) -> u128 {
    let mut w = [0u8; 16];
    let n = b.len().min(16);
    w[..n].copy_from_slice(&b[..n]);
    u128::from_le_bytes(w)
}

/// The native balance of an account read with `getAccount` (`None`: never seen = 0).
pub fn native_balance(account: Option<&Value>) -> u128 {
    account.and_then(|a| actor_state(a, NATIVE)).map_or(0, |b| le_u128(&b))
}

/// A token holding: `TokenState::Holdings` (tag 0, u32 n, n × (definition 32, u128)).
pub fn token_balance(account: Option<&Value>, token_program: &str, definition: &[u8; 32]) -> Result<u128, String> {
    let Some(b) = account.and_then(|a| actor_state(a, token_program)) else { return Ok(0) };
    if b.is_empty() {
        return Ok(0);
    }
    let mut r = Reader::new(&b);
    if r.u8()? != 0 {
        return Ok(0);
    }
    let n = r.u32()?;
    for _ in 0..n {
        let d = r.b32()?;
        let v = r.u128()?;
        if &d == definition {
            return Ok(v);
        }
    }
    Ok(0)
}

pub fn nonces(rpc: &dyn LezRpc, ids: &[String]) -> Result<Vec<u128>, Problem> {
    let r = rpc.call("getAccountsNonces", json!([ids]))?;
    let list = r.as_array().ok_or_else(|| Problem::new("unreachable", "getAccountsNonces gave no list".to_owned()))?;
    list.iter()
        .map(|n| {
            let n = if let Some(a) = n.as_array() { a.first().cloned().unwrap_or(Value::Null) } else { n.clone() };
            n.as_u64().map(u128::from).or_else(|| n.as_str().and_then(|s| s.parse().ok())).ok_or_else(|| Problem::new("unreachable", "a nonce that isn't a number".to_owned()))
        })
        .collect()
}

/// `getTransaction`: the block that holds it, or `None` while it is in no block.
pub fn tx_block(rpc: &dyn LezRpc, hash: &str) -> Result<Option<u64>, Problem> {
    let r = rpc.call("getTransaction", json!([hash]))?;
    Ok(r.as_array().and_then(|a| a.get(1)).and_then(Value::as_u64))
}

/// `getTransactionReceipt`: `Some(success)` when the sequencer returns a receipt (`true` = applied,
/// `false` = reverted), or `None` when the sequencer returns `null` (unknown transaction, or a
/// block's trailing fee/clock transaction). Any other answer is malformed and returns a `Problem`.
pub fn tx_receipt(rpc: &dyn LezRpc, hash: &str) -> Result<Option<bool>, Problem> {
    let r = rpc.call("getTransactionReceipt", json!([hash]))?;
    if r.is_null() {
        return Ok(None);
    }
    match r.as_object().and_then(|o| o.get("success")).and_then(Value::as_bool) {
        Some(ok) => Ok(Some(ok)),
        None => Err(Problem::new(
            "unreachable",
            "getTransactionReceipt returned a malformed receipt".to_owned(),
        )),
    }
}

/// How long (in ms) the process remembers per LEZ endpoint URL that it does not serve
/// `getTransactionReceipt` before asking again (one hour).
pub const RECEIPT_UNSUPPORTED_TTL_MS: u64 = 60 * 60 * 1000;

/// JSON-RPC 2.0 error code for "Method not found".
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;

/// Outcome of a `getTransactionReceipt` lookup used by send-back checking and recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxReceipt {
    /// Receipt returned `"success": true`.
    Applied,
    /// Receipt returned `"success": false`.
    Reverted,
    /// Endpoint returned `null` (unknown transaction or no receipt yet), or an unremembered
    /// non-outage error such as JSON-RPC `-32602`/`-32603` or HTTP 400/401/HTML 403.
    Missing,
    /// Endpoint returned a non-null JSON value without a boolean `"success"` field.
    Malformed,
    /// Endpoint refused `getTransactionReceipt` (JSON-RPC `-32601` with any non-transient HTTP
    /// status, or HTTP 403/404/405 with a JSON body), or was remembered as not serving it within
    /// the last hour.
    NotServed,
}

/// True when a `getTransactionReceipt` [`Problem`] means the endpoint does not serve or refuses
/// the method:
/// - a JSON-RPC error with code `-32601` ("method not found"), on a non-transient HTTP status
///   (including 200, 400, 403, 501); or
/// - HTTP 403, 404, or 405 whose body is JSON (any or no JSON-RPC code).
///
/// Transient answers (`p.is_transient()`, e.g. HTTP 502/503/504/52x/530 and transport errors)
/// always return `false` even when their JSON body carries `-32601`, so they back off and retry
/// rather than being remembered for an hour. Other JSON-RPC errors (`-32602`, `-32603`, `-32000`),
/// HTTP 400/401/408, HTML/plain-text error pages (such as a Cloudflare 403 page), HTTP 429 rate
/// limits, busy/unavailable replies, and unreadable replies also return `false`.
pub fn is_receipt_not_served(p: &Problem) -> bool {
    if p.is_transient()
        || p.unreadable_reply
        || matches!(
            p.code,
            "rate_limited" | "relay_busy" | "relay_unavailable" | "reply_too_large"
        )
    {
        return false;
    }
    if p.rpc_code == Some(JSONRPC_METHOD_NOT_FOUND) {
        return true;
    }
    p.json_body && matches!(p.http_status, Some(403 | 404 | 405))
}

#[cfg(not(test))]
static RECEIPT_UNSUPPORTED: std::sync::Mutex<Option<std::collections::HashMap<String, u64>>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
thread_local! {
    static RECEIPT_UNSUPPORTED: std::cell::RefCell<std::collections::HashMap<String, u64>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn receipt_endpoint_key(endpoint: &str) -> Option<String> {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn receipt_entry_active(at: u64, now_ms: u64) -> bool {
    now_ms >= at && now_ms - at < RECEIPT_UNSUPPORTED_TTL_MS
}

/// True when `endpoint` is remembered in-process as not serving `getTransactionReceipt` at `now_ms`.
/// Treats a wall clock moving backwards (`now_ms < at`) as expired.
pub fn receipt_is_known_unsupported(endpoint: &str, now_ms: u64) -> bool {
    let Some(key) = receipt_endpoint_key(endpoint) else {
        return false;
    };
    #[cfg(not(test))]
    {
        let Ok(g) = RECEIPT_UNSUPPORTED.lock() else {
            return false;
        };
        g.as_ref()
            .and_then(|m| m.get(&key).copied())
            .is_some_and(|at| receipt_entry_active(at, now_ms))
    }
    #[cfg(test)]
    {
        RECEIPT_UNSUPPORTED.with(|m| {
            m.borrow()
                .get(&key)
                .copied()
                .is_some_and(|at| receipt_entry_active(at, now_ms))
        })
    }
}

/// Remembers in-process that `endpoint` does not serve `getTransactionReceipt` starting at `now_ms`.
pub fn remember_receipt_unsupported(endpoint: &str, now_ms: u64) {
    let Some(key) = receipt_endpoint_key(endpoint) else {
        return;
    };
    #[cfg(not(test))]
    {
        if let Ok(mut g) = RECEIPT_UNSUPPORTED.lock() {
            g.get_or_insert_with(Default::default).insert(key, now_ms);
        }
    }
    #[cfg(test)]
    {
        RECEIPT_UNSUPPORTED.with(|m| {
            m.borrow_mut().insert(key, now_ms);
        });
    }
}

/// Clears any remembered "receipts not served" entry for `endpoint`.
pub fn clear_receipt_unsupported(endpoint: &str) {
    let Some(key) = receipt_endpoint_key(endpoint) else {
        return;
    };
    #[cfg(not(test))]
    {
        if let Ok(mut g) = RECEIPT_UNSUPPORTED.lock() {
            if let Some(m) = g.as_mut() {
                m.remove(&key);
            }
        }
    }
    #[cfg(test)]
    {
        RECEIPT_UNSUPPORTED.with(|m| {
            m.borrow_mut().remove(&key);
        });
    }
}

/// Clears all remembered "receipts not served" entries for the current test thread.
#[cfg(test)]
pub fn reset_receipt_unsupported() {
    RECEIPT_UNSUPPORTED.with(|m| m.borrow_mut().clear());
}

/// Queries `getTransactionReceipt` with the process-wide 1-hour per-endpoint "not served" cache.
/// Returns `(outcome, called_rpc)`:
/// - While `rpc.describe()` is remembered as not serving receipts, skips the RPC call and returns
///   `Ok((TxReceipt::NotServed, false))`.
/// - On a real "not served" refusal ([`is_receipt_not_served`]), remembers `rpc.describe()` for
///   one hour and returns `Ok((TxReceipt::NotServed, true))`.
/// - On transient, busy, rate-limited, or outage problems (`retry::is_lez_outage`), remembers
///   nothing and returns `Err(p)`.
/// - On any other non-outage error (e.g. JSON-RPC `-32602`/`-32603`, HTTP 400/401, or HTML 403),
///   handles it like `null` (`TxReceipt::Missing`) for this poll WITHOUT remembering the endpoint.
/// - On `null` or a valid receipt (`Applied` / `Reverted`), clears any stale refusal entry (never
///   remembered as not served) and returns `Ok((outcome, true))`.
/// - On a malformed non-null receipt, does not remember the endpoint as not served and returns
///   `Ok((TxReceipt::Malformed, true))`.
pub fn tx_receipt_cached(rpc: &dyn LezRpc, hash: &str) -> Result<(TxReceipt, bool), Problem> {
    let endpoint = rpc.describe();
    let now = crate::retry::clock::now_ms();
    if receipt_is_known_unsupported(&endpoint, now) {
        return Ok((TxReceipt::NotServed, false));
    }
    let r = match rpc.call("getTransactionReceipt", json!([hash])) {
        Ok(v) => v,
        Err(p) if is_receipt_not_served(&p) => {
            remember_receipt_unsupported(&endpoint, now);
            return Ok((TxReceipt::NotServed, true));
        }
        Err(p) if crate::retry::is_lez_outage(&p) => return Err(p),
        Err(_) => return Ok((TxReceipt::Missing, true)),
    };
    if r.is_null() {
        clear_receipt_unsupported(&endpoint);
        return Ok((TxReceipt::Missing, true));
    }
    match r.as_object().and_then(|o| o.get("success")).and_then(Value::as_bool) {
        Some(true) => {
            clear_receipt_unsupported(&endpoint);
            Ok((TxReceipt::Applied, true))
        }
        Some(false) => {
            clear_receipt_unsupported(&endpoint);
            Ok((TxReceipt::Reverted, true))
        }
        None => Ok((TxReceipt::Malformed, true)),
    }
}

/// The relay's payer and caps (`bridge_relayInfo`).
#[derive(Clone, Debug, PartialEq)]
pub struct RelayInfo {
    pub payer: String,
    pub bridge: Option<String>,
    /// LEZ v0.4.0 rotating signing key state (`0x<66 hex chars>`) the payer commits to on its
    /// current nonce; absent on pre-v0.4.0 relays.
    pub payer_next_key: Option<String>,
    pub max_gas: u64,
    pub max_fee: u128,
}

pub fn relay_info(rpc: &dyn LezRpc) -> Result<RelayInfo, Problem> {
    parse_relay_info(&rpc.call("bridge_relayInfo", json!([]))?)
}

/// [`relay_info`] of an answer already read.
pub fn parse_relay_info(v: &Value) -> Result<RelayInfo, Problem> {
    let payer = v["payer"].as_str().filter(|p| crate::util::lez_account(p).is_ok()).ok_or_else(|| Problem::new("relay_unavailable", "the relay names no payer account".to_owned()))?;
    let max_gas = v["max_gas"].as_u64().filter(|g| *g > 0).ok_or_else(|| Problem::new("relay_unavailable", "the relay gives no gas cap".to_owned()))?;
    let max_fee = v["max_fee"].as_str().and_then(|s| s.parse().ok()).or_else(|| v["max_fee"].as_u64().map(u128::from)).filter(|f| *f > 0)
        .ok_or_else(|| Problem::new("relay_unavailable", "the relay gives no fee cap".to_owned()))?;
    Ok(RelayInfo {
        payer: payer.to_owned(),
        bridge: v["bridge"].as_str().map(str::to_owned),
        payer_next_key: v["payer_next_key"].as_str().map(str::to_owned),
        max_gas,
        max_fee,
    })
}

/// What the relay answered to a half-signed claim.
#[derive(Clone, Debug, PartialEq)]
pub enum Relayed {
    Submitted(String),
    Refused { reason: String, retry: bool },
}

/// Hands the relay a transaction the Names Wallet signed (`bridge_relayClaim [hex, false]`). The
/// only write this module makes, and only from a claim job after the person approved it.
pub fn relay_claim(rpc: &dyn LezRpc, tx_hex: &str) -> Result<Relayed, Problem> {
    relay_answer(&rpc.call("bridge_relayClaim", json!([tx_hex, false]))?)
}

/// The relay's answer to any claim it was handed.
pub(crate) fn relay_answer(v: &Value) -> Result<Relayed, Problem> {
    match v.get("ok").and_then(Value::as_bool) {
        Some(true) => {
            let h = v["tx_hash"].as_str().filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()));
            h.map(|h| Relayed::Submitted(h.to_owned()))
                .ok_or_else(|| Problem::transient("relay_unavailable", "the relay said ok but gave no transaction hash".to_owned()))
        }
        Some(false) => Ok(Relayed::Refused {
            reason: v["reason"].as_str().unwrap_or("refused without a reason").chars().take(400).collect(),
            retry: v["retry"] == true,
        }),
        None => Err(Problem::transient("relay_unavailable", "the relay returned an unreadable answer".to_owned())),
    }
}

// ── The bridge Config (borsh, fail-closed) ─────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct TokenEntry {
    pub eth_token: [u8; 20],
    pub definition: [u8; 32],
    pub decimals: u8,
    pub denoms: Vec<u128>,
    pub claimed_value: u128,
    pub burned_value: u128,
    pub registered: bool,
    pub mint_frozen: bool,
    pub burn_frozen: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttestSource {
    pub attest_program: [u8; 32],
    pub attest_instance: [u8; 32],
    pub deposit_root_slot: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BridgeConfig {
    pub cfg_id: [u8; 32],
    pub vault: [u8; 20],
    pub evm_chain_id: u64,
    pub token_program: [u8; 32],
    pub admin: [u8; 32],
    pub freezer: [u8; 32],
    pub attestor: [u8; 32],
    pub mint_frozen: bool,
    pub burn_frozen: bool,
    pub tokens: Vec<TokenEntry>,
    /// 0: stand-in roots (an attestor records them); 1: an RFP-021 attestation.
    pub root_source: u8,
    /// Present when `root_source == 1` (RFP-021 light-client attestation).
    pub attest_source: Option<AttestSource>,
    pub sponsor_amount: u128,
    /// The LEZ chain the bridge was initialised for (its Bedrock channel id). Zero on a bridge
    /// from before the 2026-11-14 security fixes (the live v2 demo), whose `Init` took any value;
    /// the fixed bridge's `Initialize` refuses zero.
    pub lez_chain_id: [u8; 32],
    /// Claims ended for good (the bridge's failsafe); burns and withdrawals go on.
    pub wound_down: bool,
}

impl BridgeConfig {
    /// A bridge from before the 2026-11-14 security fixes: its claim nullifier is
    /// `SHA256("RFP022/nfc" | k)`. The fixed bridge refuses a zero chain id at init, so a zero one
    /// marks the old program.
    #[must_use]
    pub fn pre_fix(&self) -> bool {
        self.lez_chain_id == [0; 32]
    }
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(b: &'a [u8]) -> Self {
        Reader { b, at: 0 }
    }
    /// The Config's last field, which the bridge leaves out until it is set (then one byte `1`).
    fn wound_down(&mut self) -> Result<bool, String> {
        if self.b.get(self.at..) == Some(&[1][..]) {
            self.at += 1;
            return Ok(true);
        }
        Ok(false)
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let s = self.b.get(self.at..self.at + n).ok_or("the bridge's state is shorter than its layout")?;
        self.at += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn bool(&mut self) -> Result<bool, String> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("a flag in the bridge's state is neither 0 nor 1".to_owned()),
        }
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn u128(&mut self) -> Result<u128, String> {
        Ok(u128::from_le_bytes(self.take(16)?.try_into().unwrap()))
    }
    fn b32(&mut self) -> Result<[u8; 32], String> {
        Ok(self.take(32)?.try_into().unwrap())
    }
    fn b20(&mut self) -> Result<[u8; 20], String> {
        Ok(self.take(20)?.try_into().unwrap())
    }
    fn count(&mut self, max: u32) -> Result<u32, String> {
        let n = self.u32()?;
        if n > max {
            return Err("a list in the bridge's state is longer than the program allows".to_owned());
        }
        Ok(n)
    }
}

/// Decodes the Config bytes (layout in WALLET-READ.md §3): every byte consumed, or an error.
pub fn decode_config(b: &[u8]) -> Result<BridgeConfig, String> {
    let mut r = Reader::new(b);
    let cfg_id = r.b32()?;
    let vault = r.b20()?;
    let evm_chain_id = r.u64()?;
    let lez_chain_id = r.b32()?;
    r.b32()?; // zone_id
    let token_program = r.b32()?;
    let admin = r.b32()?;
    if r.bool()? {
        r.b32()?; // pending_admin
    }
    let freezer = r.b32()?;
    let attestor = r.b32()?;
    let mint_frozen = r.bool()?;
    let burn_frozen = r.bool()?;
    let mut tokens = Vec::new();
    for _ in 0..r.count(32)? {
        let eth_token = r.b20()?;
        let definition = r.b32()?;
        let decimals = r.u8()?;
        let mut denoms = Vec::new();
        for _ in 0..r.count(8)? {
            denoms.push(r.u128()?);
        }
        for _ in 0..r.count(8)? {
            r.u64()?; // claims
        }
        for _ in 0..r.count(8)? {
            r.u64()?; // burns
        }
        let claimed_value = r.u128()?;
        let burned_value = r.u128()?;
        let registered = r.bool()?;
        let token_frozen = r.bool()?;
        let token_burn_frozen = r.bool()?;
        tokens.push(TokenEntry {
            eth_token,
            definition,
            decimals,
            denoms,
            claimed_value,
            burned_value,
            registered,
            mint_frozen: token_frozen,
            burn_frozen: token_burn_frozen,
        });
    }
    let root_source = r.u8()?;
    let attest_source = match root_source {
        0 => None,
        1 => {
            let attest_program = r.b32()?;
            let attest_instance = r.b32()?;
            let deposit_root_slot = r.u64()?;
            Some(AttestSource { attest_program, attest_instance, deposit_root_slot })
        }
        _ => return Err("the bridge's root source is of a kind this module doesn't know".to_owned()),
    };
    let sponsor_amount = r.u128()?;
    let wound_down = r.wound_down()?;
    if r.at != b.len() {
        return Err(format!("the bridge's state has {} bytes this module can't read; it may be a newer bridge", b.len() - r.at));
    }
    Ok(BridgeConfig {
        cfg_id,
        vault,
        evm_chain_id,
        token_program,
        admin,
        freezer,
        attestor,
        mint_frozen,
        burn_frozen,
        tokens,
        root_source,
        attest_source,
        sponsor_amount,
        lez_chain_id,
        wound_down,
    })
}

/// Failure from a native LEZ read, carrying whether the cause was an RPC/network outage
/// (`transient`) and optional `retry_after` alongside its plain message so callers do not have
/// to parse text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadError {
    pub message: String,
    /// Plain user-facing message (no raw URLs or HTTP status codes) for notes and status views.
    pub plain: String,
    pub transient: bool,
    pub retry_after: Option<u64>,
}

impl ReadError {
    pub fn from_problem(p: Problem) -> Self {
        let transient = crate::retry::is_lez_outage(&p);
        let plain = crate::retry::plain_lez_problem(&p);
        ReadError { message: p.message, plain, transient, retry_after: p.retry_after }
    }

    pub fn permanent(message: impl Into<String>) -> Self {
        let msg = message.into();
        ReadError { plain: msg.clone(), message: msg, transient: false, retry_after: None }
    }
}

/// The bridge Config as the CLI's `show --json` gives it (CLI-CONTRACT §2.1), read natively, for
/// the Overview and the registry when no `lez-bridge` CLI is set (the Names Wallet mode in
/// Basecamp): every field `shape_registry` reads, the float (the Config account's native balance)
/// included. Fail-closed: every byte read.
pub fn show_json(rpc: &dyn LezRpc, bridge: &[u8; 32]) -> Result<Value, String> {
    show_json_detailed(rpc, bridge).map_err(|e| e.message)
}

/// [`show_json`], carrying whether a failure was transient alongside the error text.
pub fn show_json_detailed(rpc: &dyn LezRpc, bridge: &[u8; 32]) -> Result<Value, ReadError> {
    let id = b58(&pda(bridge, &CONFIG_SEED));
    let acct = account(rpc, &id)
        .map_err(ReadError::from_problem)?
        .ok_or_else(|| ReadError::permanent("there is no bridge Config on this network (it may have been reset)"))?;
    let b = actor_state(&acct, &b58(bridge)).ok_or_else(|| ReadError::permanent("the bridge's state isn't readable"))?;
    let mut r = Reader::new(&b);
    let cfg_id = r.b32().map_err(ReadError::permanent)?;
    let vault = r.b20().map_err(ReadError::permanent)?;
    let evm_chain_id = r.u64().map_err(ReadError::permanent)?;
    let lez_chain_id = r.b32().map_err(ReadError::permanent)?;
    let zone_id = r.b32().map_err(ReadError::permanent)?;
    let token_program = r.b32().map_err(ReadError::permanent)?;
    let admin = r.b32().map_err(ReadError::permanent)?;
    let pending_admin = if r.bool().map_err(ReadError::permanent)? { Some(b58(&r.b32().map_err(ReadError::permanent)?)) } else { None };
    let freezer = r.b32().map_err(ReadError::permanent)?;
    let attestor = r.b32().map_err(ReadError::permanent)?;
    let mint_frozen = r.bool().map_err(ReadError::permanent)?;
    let burn_frozen = r.bool().map_err(ReadError::permanent)?;
    let mut tokens = Vec::new();
    for _ in 0..r.count(32).map_err(ReadError::permanent)? {
        let eth_token = r.b20().map_err(ReadError::permanent)?;
        let definition = r.b32().map_err(ReadError::permanent)?;
        let decimals = r.u8().map_err(ReadError::permanent)?;
        let denoms: Vec<String> = (0..r.count(8).map_err(ReadError::permanent)?)
            .map(|_| r.u128().map(|v| v.to_string()).map_err(ReadError::permanent))
            .collect::<Result<_, _>>()?;
        let claims: Vec<u64> = (0..r.count(8).map_err(ReadError::permanent)?)
            .map(|_| r.u64().map_err(ReadError::permanent))
            .collect::<Result<_, _>>()?;
        let burns: Vec<u64> = (0..r.count(8).map_err(ReadError::permanent)?)
            .map(|_| r.u64().map_err(ReadError::permanent))
            .collect::<Result<_, _>>()?;
        let claimed = r.u128().map_err(ReadError::permanent)?;
        let burned = r.u128().map_err(ReadError::permanent)?;
        let registered = r.bool().map_err(ReadError::permanent)?;
        let t_mint = r.bool().map_err(ReadError::permanent)?;
        let t_burn = r.bool().map_err(ReadError::permanent)?;
        tokens.push(json!({ "eth_token": format!("0x{}", to_hex(&eth_token)), "definition": b58(&definition), "decimals": decimals, "denoms": denoms,
            "claims": claims, "burns": burns, "claimed_value": claimed.to_string(), "burned_value": burned.to_string(),
            "registered": registered, "mint_frozen": t_mint, "burn_frozen": t_burn }));
    }
    let root_source = match r.u8().map_err(ReadError::permanent)? {
        0 => json!({ "kind": "stand-in" }),
        1 => {
            let program = r.b32().map_err(ReadError::permanent)?;
            let instance = r.b32().map_err(ReadError::permanent)?;
            let slot = r.u64().map_err(ReadError::permanent)?;
            json!({ "kind": "rfp-021", "program": b58(&program), "instance": hex32_text(&instance), "slot": slot })
        }
        _ => return Err(ReadError::permanent("the bridge's root source is of a kind this module doesn't know")),
    };
    let sponsor = r.u128().map_err(ReadError::permanent)?;
    let wound_down = r.wound_down().map_err(ReadError::permanent)?;
    if r.at != b.len() {
        return Err(ReadError::permanent(format!(
            "the bridge's state has {} bytes this module can't read; it may be a newer bridge",
            b.len() - r.at
        )));
    }
    Ok(json!({
        "cfg_id": hex32_text(&cfg_id), "vault": format!("0x{}", to_hex(&vault)), "evm_chain_id": evm_chain_id,
        "lez_chain_id": hex32_text(&lez_chain_id), "zone_id": hex32_text(&zone_id), "token_program": b58(&token_program),
        "admin": b58(&admin), "pending_admin": pending_admin, "freezer": b58(&freezer), "attestor": b58(&attestor),
        "mint_frozen": mint_frozen, "burn_frozen": burn_frozen, "wound_down": wound_down, "root_source": root_source,
        "sponsor_amount": sponsor.to_string(), "float": native_balance(Some(&acct)).to_string(), "tokens": tokens,
    }))
}

/// The bridge's Config and native float (config PDA native balance), read from its PDA in one call.
pub fn bridge_config_with_float(rpc: &dyn LezRpc, bridge: &[u8; 32]) -> Result<Option<(BridgeConfig, u128)>, String> {
    bridge_config_with_float_detailed(rpc, bridge).map_err(|e| e.message)
}

/// [`bridge_config_with_float`], carrying typed [`ReadError::transient`] alongside the message.
pub fn bridge_config_with_float_detailed(rpc: &dyn LezRpc, bridge: &[u8; 32]) -> Result<Option<(BridgeConfig, u128)>, ReadError> {
    let id = b58(&pda(bridge, &CONFIG_SEED));
    let acct = account(rpc, &id).map_err(ReadError::from_problem)?;
    let Some(acct) = acct else { return Ok(None) };
    let bytes = actor_state(&acct, &b58(bridge)).ok_or_else(|| ReadError::permanent("the bridge's state isn't readable"))?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let cfg = decode_config(&bytes).map_err(ReadError::permanent)?;
    let float = native_balance(Some(&acct));
    Ok(Some((cfg, float)))
}

/// The bridge's Config, read from its PDA.
pub fn bridge_config(rpc: &dyn LezRpc, bridge: &[u8; 32]) -> Result<Option<BridgeConfig>, String> {
    Ok(bridge_config_with_float(rpc, bridge)?.map(|(c, _)| c))
}

/// [`bridge_config`], carrying typed [`ReadError::transient`] alongside the message.
pub fn bridge_config_detailed(rpc: &dyn LezRpc, bridge: &[u8; 32]) -> Result<Option<BridgeConfig>, ReadError> {
    Ok(bridge_config_with_float_detailed(rpc, bridge)?.map(|(c, _)| c))
}

/// `AccountId::from_system_program_name` in LEZ v0.4.0
/// (`lee/state_machine/core/src/program/mod.rs`): `SYSTEM_UPGRADER_ACCOUNT_ID = [0xFD; 32]`,
/// seed = `SHA256("/LEE/SystemUpgrader/v1/Name\0\0\0\0\0" || zero_pad_32(name))`,
/// program = `pda(SYSTEM_UPGRADER_ACCOUNT_ID, seed)`.
pub fn system_program_id(name: &[u8]) -> [u8; 32] {
    const SYSTEM_UPGRADER: [u8; 32] = [0xFD; 32];
    const PREFIX: &[u8; 32] = b"/LEE/SystemUpgrader/v1/Name\0\0\0\0\0";
    let mut padded = [0u8; 32];
    padded[..name.len()].copy_from_slice(name);
    let seed = sha256(&[PREFIX, &padded]);
    pda(&SYSTEM_UPGRADER, &seed)
}

/// The chain's Bedrock channel id, from the `sequencer_stake` program's config actor (config PDA
/// seed `/LEZ/v0.3/MinSequencerStake/0000`, state `{ channel_params: Option<ChannelParams>,
/// channel_id: Option<[u8; 32]>, .. }`). Tries LEZ v0.4.0's `system_upgrader` PDA first, then
/// falls back to LEZ v0.4.0-rc3's builtin program derivation so live rc3 chains keep reading.
/// `None` if the chain records none. No LEZ program can read this; a client can (security review
/// 2026-11-14, M1).
pub fn chain_channel_id(rpc: &dyn LezRpc) -> Result<Option<[u8; 32]>, String> {
    let candidates = [
        system_program_id(b"sequencer_stake"),
        sha256(&[b"/LEE-BuiltinProgram/v1/AccountId", b"sequencer_stake"]),
    ];
    for program in candidates {
        let id = b58(&pda(&program, b"/LEZ/v0.3/MinSequencerStake/0000"));
        if let Some(acct) = account(rpc, &id).map_err(|p| p.message)? {
            if let Some(bytes) = actor_state(&acct, &b58(&program)) {
                if !bytes.is_empty() {
                    return decode_channel_id(&bytes);
                }
            }
        }
    }
    Ok(None)
}

/// The `channel_id` of a `SequencerStakeConfig` (the fields before it only; the entries after it
/// are not read).
pub fn decode_channel_id(b: &[u8]) -> Result<Option<[u8; 32]>, String> {
    let mut r = Reader::new(b);
    if r.bool()? {
        // ChannelParams (40 bytes in both rc3 and v0.4.0):
        // minimum_sequencer_stake u128, posting_timeframe u32, posting_timeout u32,
        // max_block_size u64, finality_depth u64 (was exit_delay, max_block_size in rc3).
        r.u128()?;
        r.u32()?;
        r.u32()?;
        r.u64()?;
        r.u64()?;
    }
    if r.bool()? { Ok(Some(r.b32()?)) } else { Ok(None) }
}

/// Whether a PDA of the bridge holds state (an attested root, a spent nullifier).
pub fn bridge_pda_used(rpc: &dyn LezRpc, bridge: &[u8; 32], seed: &[u8; 32]) -> Result<bool, Problem> {
    let id = b58(&pda(bridge, seed));
    Ok(account(rpc, &id)?.is_some_and(|a| actor_state(&a, &b58(bridge)).is_some_and(|s| !s.is_empty())))
}

pub fn hex32_text(b: &[u8; 32]) -> String {
    format!("0x{}", to_hex(b))
}

// ── RFP-021 Ethereum light client (borsh, fail-closed) ─────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LcBeaconHeader {
    pub slot: u64,
    pub proposer_index: u64,
    pub parent_root: [u8; 32],
    pub state_root: [u8; 32],
    pub body_root: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LcExecution {
    pub block_hash: [u8; 32],
    pub state_root: Option<[u8; 32]>,
    pub block_number: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LcFinalized {
    pub beacon: LcBeaconHeader,
    pub beacon_root: [u8; 32],
    pub execution: LcExecution,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LcSummary {
    pub instance_id: [u8; 32],
    pub evm_chain_id: u64,
    pub finalized: LcFinalized,
    pub current_committee: [u8; 32],
    pub next_committee: Option<[u8; 32]>,
    pub updates: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LcAnchor {
    BlockHash([u8; 32]),
    StateRoot([u8; 32]),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnchorRecord {
    pub instance_id: [u8; 32],
    pub evm_chain_id: u64,
    pub anchor: LcAnchor,
    pub beacon_slot: u64,
    pub beacon_root: [u8; 32],
    pub block_number: Option<u64>,
}

/// Decodes the RFP-021 light client's store (`LcSummary`), fail-closed: every byte must be consumed.
pub fn decode_lc_summary(b: &[u8]) -> Result<LcSummary, String> {
    let mut r = Reader::new(b);
    let instance_id = r.b32()?;
    let evm_chain_id = r.u64()?;
    let slot = r.u64()?;
    let proposer_index = r.u64()?;
    let parent_root = r.b32()?;
    let state_root = r.b32()?;
    let body_root = r.b32()?;
    let beacon_root = r.b32()?;
    let block_hash = r.b32()?;
    let exec_state_root = if r.bool()? { Some(r.b32()?) } else { None };
    let exec_block_number = if r.bool()? { Some(r.u64()?) } else { None };
    let current_committee = r.b32()?;
    let next_committee = if r.bool()? { Some(r.b32()?) } else { None };
    let updates = r.u64()?;
    if r.at != b.len() {
        return Err(format!(
            "the light client's state has {} bytes this module can't read; it may be a newer program",
            b.len() - r.at
        ));
    }
    Ok(LcSummary {
        instance_id,
        evm_chain_id,
        finalized: LcFinalized {
            beacon: LcBeaconHeader { slot, proposer_index, parent_root, state_root, body_root },
            beacon_root,
            execution: LcExecution { block_hash, state_root: exec_state_root, block_number: exec_block_number },
        },
        current_committee,
        next_committee,
        updates,
    })
}

/// Decodes an RFP-021 `AnchorRecord` account state, fail-closed: every byte must be consumed.
pub fn decode_anchor_record(b: &[u8]) -> Result<AnchorRecord, String> {
    let mut r = Reader::new(b);
    let instance_id = r.b32()?;
    let evm_chain_id = r.u64()?;
    let anchor = match r.u8()? {
        0 => LcAnchor::BlockHash(r.b32()?),
        1 => LcAnchor::StateRoot(r.b32()?),
        other => return Err(format!("the light client's anchor record has unknown kind {other}")),
    };
    let beacon_slot = r.u64()?;
    let beacon_root = r.b32()?;
    let block_number = if r.bool()? { Some(r.u64()?) } else { None };
    if r.at != b.len() {
        return Err(format!(
            "the light client's anchor record has {} bytes this module can't read; it may be a newer program",
            b.len() - r.at
        ));
    }
    Ok(AnchorRecord { instance_id, evm_chain_id, anchor, beacon_slot, beacon_root, block_number })
}

/// Latest state of an RFP-021 Ethereum light client read natively from LEZ via `getAccount`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LightClientHead {
    pub program: String,
    pub instance: [u8; 32],
    pub evm_chain_id: u64,
    pub anchor_block_hash: [u8; 32],
    pub anchor_block_number: Option<u64>,
    pub beacon_slot: u64,
    pub beacon_root: [u8; 32],
    pub updates: u64,
    pub anchor_recorded: bool,
    /// Whether the store knows the next sync committee: without it the client can't pass the end of its period.
    pub next_committee_known: bool,
}

impl LightClientHead {
    /// Formats the native read in the same JSON shape as `text::parse_attest_show` so callers
    /// (`shape_registry`, etc.) work identically with or without the `lez-bridge` CLI.
    pub fn to_attest_json(&self) -> Value {
        let network = match self.evm_chain_id {
            1 => "mainnet",
            11_155_111 => "sepolia",
            17_000 => "holesky",
            560_048 => "hoodi",
            _ => "",
        };
        json!({
            "program": self.program,
            "instance": hex32_text(&self.instance),
            "chain_id": self.evm_chain_id,
            "network": network,
            "updates": self.updates,
            "min_participants": Value::Null,
            "finalized_slot": self.beacon_slot,
            "next_committee_known": self.next_committee_known,
            "finalized_root": hex32_text(&self.beacon_root),
            "latest_anchor": {
                "kind": "block_hash",
                "value": hex32_text(&self.anchor_block_hash),
                "recorded": self.anchor_recorded,
                "block_number": self.anchor_block_number,
            },
        })
    }
}

/// Reads a deployment's RFP-021 light-client store and latest block-hash anchor record from LEZ
/// using `getAccount`, counting every `getAccount` call in `lez_reads`. Refuses a store whose
/// `instance_id` or `evm_chain_id` does not match the deployment, or a state that does not decode
/// to the end exactly.
pub fn read_light_client_counted(
    rpc: &dyn LezRpc,
    d: &crate::config::Deployment,
    lez_reads: &mut u32,
) -> Result<LightClientHead, String> {
    read_light_client_counted_detailed(rpc, d, lez_reads).map_err(|e| e.message)
}

/// [`read_light_client_counted`], carrying whether a failure was transient alongside the error text.
pub fn read_light_client_counted_detailed(
    rpc: &dyn LezRpc,
    d: &crate::config::Deployment,
    lez_reads: &mut u32,
) -> Result<LightClientHead, ReadError> {
    if d.attest_program.is_empty() {
        return Err(ReadError::permanent("this deployment has no light client configured"));
    }
    let program = crate::util::lez_account(&d.attest_program)
        .map_err(|e| ReadError::permanent(format!("the deployment's light-client program id is invalid: {e}")))?;
    let program_b58 = b58(&program);
    let expected_instance = crate::util::hex32(&d.attest_instance)
        .map_err(|e| ReadError::permanent(format!("the deployment's light-client instance id is invalid: {e}")))?;
    let store_id = b58(&attest_store_pda(&program, &expected_instance));
    *lez_reads += 1;
    let store_acct = account(rpc, &store_id)
        .map_err(ReadError::from_problem)?
        .ok_or_else(|| ReadError::permanent("there is no light-client store on this network yet"))?;
    let store_bytes = actor_state(&store_acct, &program_b58)
        .ok_or_else(|| ReadError::permanent("the light client's store state isn't readable"))?;
    if store_bytes.is_empty() {
        return Err(ReadError::permanent("the light client's store has no state yet"));
    }
    let summary = decode_lc_summary(&store_bytes).map_err(ReadError::permanent)?;
    if summary.instance_id != expected_instance {
        return Err(ReadError::permanent(format!(
            "the light client's store belongs to instance {}, not this bridge's {}",
            hex32_text(&summary.instance_id),
            hex32_text(&expected_instance),
        )));
    }
    if summary.evm_chain_id != d.chain_id {
        return Err(ReadError::permanent(format!(
            "the light client's store is for Ethereum chain {}, not this bridge's chain {}",
            summary.evm_chain_id, d.chain_id,
        )));
    }
    let anchor_hash = summary.finalized.execution.block_hash;
    let anchor_id = b58(&attest_anchor_pda(&program, &expected_instance, ANCHOR_KIND_BLOCK_HASH, &anchor_hash));
    *lez_reads += 1;
    let anchor_acct = account(rpc, &anchor_id).map_err(ReadError::from_problem)?;
    let anchor_bytes = anchor_acct
        .as_ref()
        .and_then(|a| actor_state(a, &program_b58))
        .filter(|s| !s.is_empty());
    let (anchor_recorded, anchor_block_number) = match anchor_bytes {
        Some(ab) => {
            let rec = decode_anchor_record(&ab).map_err(ReadError::permanent)?;
            if rec.instance_id != expected_instance {
                return Err(ReadError::permanent(format!(
                    "the light client's anchor record belongs to instance {}, not this bridge's {}",
                    hex32_text(&rec.instance_id),
                    hex32_text(&expected_instance),
                )));
            }
            if rec.evm_chain_id != d.chain_id {
                return Err(ReadError::permanent(format!(
                    "the light client's anchor record is for Ethereum chain {}, not this bridge's chain {}",
                    rec.evm_chain_id, d.chain_id,
                )));
            }
            if rec.anchor != LcAnchor::BlockHash(anchor_hash) {
                return Err(ReadError::permanent("the light client's anchor record does not match the store's latest block hash"));
            }
            (true, summary.finalized.execution.block_number.or(rec.block_number))
        }
        None => (false, summary.finalized.execution.block_number),
    };
    Ok(LightClientHead {
        program: program_b58,
        instance: summary.instance_id,
        evm_chain_id: summary.evm_chain_id,
        anchor_block_hash: anchor_hash,
        anchor_block_number,
        beacon_slot: summary.finalized.beacon.slot,
        beacon_root: summary.finalized.beacon_root,
        updates: summary.updates,
        anchor_recorded,
        next_committee_known: summary.next_committee.is_some(),
    })
}

/// [`read_light_client_counted`] when the caller does not track LEZ read counts.
pub fn read_light_client(rpc: &dyn LezRpc, d: &crate::config::Deployment) -> Result<LightClientHead, String> {
    let mut reads = 0u32;
    read_light_client_counted(rpc, d, &mut reads)
}

/// [`read_light_client_counted_detailed`] when the caller does not track LEZ read counts.
pub fn read_light_client_detailed(rpc: &dyn LezRpc, d: &crate::config::Deployment) -> Result<LightClientHead, ReadError> {
    let mut reads = 0u32;
    read_light_client_counted_detailed(rpc, d, &mut reads)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real accounts of the public Logos testnet (v8's config and its light client's store, read
    /// 2026-12-27): the layouts this module reads are the deployed programs' own, and the read-only
    /// deployment file of the live check names the same bridge.
    #[test]
    fn the_public_testnets_v8_accounts_decode() {
        let v: Value = serde_json::from_str(include_str!("../testdata/bridge-accounts-v8.json")).unwrap();
        let bytes = |k: &str| crate::util::hex_bytes(v[k].as_str().unwrap()).unwrap();
        let c = decode_config(&bytes("config_hex")).unwrap();
        assert_eq!((crate::util::hex0x(&c.cfg_id), crate::util::hex0x(&c.vault)), (v["expect"]["cfg_id"].as_str().unwrap().to_owned(), v["expect"]["vault"].as_str().unwrap().to_owned()));
        let source = c.attest_source.as_ref().unwrap();
        assert_eq!((b58(&source.attest_program), crate::util::hex0x(&source.attest_instance)), (v["attest_program"].as_str().unwrap().to_owned(), v["expect"]["instance"].as_str().unwrap().to_owned()));
        assert!(!c.mint_frozen && !c.burn_frozen && !c.wound_down);
        assert_eq!((c.tokens[1].decimals, c.tokens[1].claimed_value, c.tokens[1].burned_value), (18, 10u128.pow(16), 10u128.pow(16)), "one deposit claimed and burned back");
        let lc = decode_lc_summary(&bytes("store_hex")).unwrap();
        assert_eq!((Value::from(lc.finalized.beacon.slot), Value::from(lc.updates)), (v["expect"]["slot"].clone(), v["expect"]["updates"].clone()));
    }

    #[test]
    fn the_config_address_is_the_documented_one() {
        let bridge: [u8; 32] = bs58::decode("JECKBkvoc2e3dC18Wm6zZJEC2BGMwUwLsdZiQzYTnUx7").into_vec().unwrap().try_into().unwrap();
        assert_eq!(b58(&pda(&bridge, &CONFIG_SEED)), "HugSoWM7Hp1eXMqknfCewWNMoraweLG3HkezfNGtqKf3");
    }

    #[test]
    fn the_rc1_config_from_wallet_read_decodes_exactly() {
        // The real Config bytes printed in public-demo/WALLET-READ.md §3 (rc1, block ~512).
        let raw: Vec<u8> = serde_json::from_str(include_str!("../testdata/lez/config-rc1.json")).unwrap();
        let c = decode_config(&raw).unwrap();
        assert_eq!(hex32_text(&c.cfg_id), "0x7f1ab05e910781ef1c6bd7747b8221372377dc785bc09e303e687d2d4f284b11");
        assert_eq!(c.evm_chain_id, 11_155_111);
        assert_eq!(b58(&c.token_program), "FiooSkDaMZWNq4bFFpVXnDm2d2uoTB5S3cZ7kWhfUW4K");
        assert_eq!(c.tokens.len(), 2);
        assert_eq!(c.tokens[0].decimals, 6);
        assert_eq!(c.tokens[0].denoms, vec![100_000_000, 1_000_000_000, 10_000_000_000]);
        assert_eq!(c.root_source, 0);
        assert!(!c.mint_frozen);
        assert!(!c.burn_frozen);
        assert!(!c.tokens[0].burn_frozen);
        assert_eq!(c.tokens[0].claimed_value, 100_000_000);
        assert_eq!(c.tokens[0].burned_value, 0);
        assert_eq!(c.sponsor_amount, 25_000_000);
        // One byte more or less is refused, never guessed.
        assert!(decode_config(&raw[..raw.len() - 1]).is_err());
        let mut long = raw.clone();
        long.push(0);
        assert!(decode_config(&long).is_err());
        // A bridge that has wound down writes one more byte: still read, so burns go on.
        let mut wound = raw.clone();
        wound.push(1);
        assert!(!c.wound_down && decode_config(&wound).unwrap().wound_down);
        wound.push(1);
        assert!(decode_config(&wound).is_err());
    }

    #[test]
    fn the_config_reads_as_the_cli_shows_it() {
        struct One(Value);
        impl LezRpc for One {
            fn call(&self, _m: &str, _p: Value) -> Result<Value, Problem> {
                Ok(self.0.clone())
            }
            fn describe(&self) -> String {
                "one".into()
            }
        }
        let raw: Vec<u8> = serde_json::from_str(include_str!("../testdata/lez/config-rc1.json")).unwrap();
        let acct = json!({ "nonce": 0, "data": { "actor_states": { "11111111111111111111111111111111": [0, 232, 118, 72, 23, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "JECKBkvoc2e3dC18Wm6zZJEC2BGMwUwLsdZiQzYTnUx7": raw } } });
        let bridge: [u8; 32] = bs58::decode("JECKBkvoc2e3dC18Wm6zZJEC2BGMwUwLsdZiQzYTnUx7").into_vec().unwrap().try_into().unwrap();
        let v = show_json(&One(acct), &bridge).unwrap();
        assert_eq!(v["cfg_id"], "0x7f1ab05e910781ef1c6bd7747b8221372377dc785bc09e303e687d2d4f284b11");
        assert_eq!(v["token_program"], "FiooSkDaMZWNq4bFFpVXnDm2d2uoTB5S3cZ7kWhfUW4K");
        assert_eq!(v["tokens"][0]["denoms"], json!(["100000000", "1000000000", "10000000000"]));
        assert_eq!(v["tokens"][0]["claimed_value"], "100000000");
        assert_eq!(v["root_source"]["kind"], "stand-in");
        assert_eq!(v["sponsor_amount"], "25000000");
        assert_eq!(v["float"], "100000000000");
        assert!(show_json(&One(Value::Null), &bridge).is_err());
    }

    #[test]
    fn balances_read_as_documented() {
        // WALLET-READ.md §4: a holder with 23,786,858 native and 0.1 wrapped ETH.
        let acct: Value = serde_json::from_str(r#"{"nonce":1,"data":{"actor_states":{"11111111111111111111111111111111":[106,245,106,1,0,0,0,0,0,0,0,0,0,0,0,0],"FiooSkDaMZWNq4bFFpVXnDm2d2uoTB5S3cZ7kWhfUW4K":[0,1,0,0,0,187,27,44,140,135,242,183,237,110,240,65,47,140,189,131,45,189,53,184,40,21,242,161,235,148,233,111,27,62,7,29,242,0,0,138,93,120,69,99,1,0,0,0,0,0,0,0,0]}}}"#).unwrap();
        assert_eq!(native_balance(Some(&acct)), 23_786_858);
        let def: [u8; 32] = bs58::decode("DbPGo6FeRLp7NaUWxQGC1WXpJkSQe1jbAqYVMQkCuuPw").into_vec().unwrap().try_into().unwrap();
        assert_eq!(token_balance(Some(&acct), "FiooSkDaMZWNq4bFFpVXnDm2d2uoTB5S3cZ7kWhfUW4K", &def).unwrap(), 100_000_000_000_000_000);
        assert_eq!(token_balance(None, "x", &def).unwrap(), 0);
        assert_eq!(native_balance(None), 0);
        assert_eq!(base64("AQID").unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn v040_sequencer_stake_system_program_differs_from_rc3_builtin_and_decodes_channel_id() {
        let v040 = system_program_id(b"sequencer_stake");
        let rc3 = sha256(&[b"/LEE-BuiltinProgram/v1/AccountId", b"sequencer_stake"]);
        assert_ne!(v040, rc3);
        // What LEZ v0.4.0's own `sequencer_stake_core` derives (pinned by the CLI's `stake_id_tests`).
        assert_eq!(b58(&v040), "Eh9qoActBRwoXhy6A2taVbanTVTCRnggNP9yfJSBkE9x");
        assert_eq!(b58(&pda(&v040, b"/LEZ/v0.3/MinSequencerStake/0000")), "E5x2P7fFYPgGLt6STTHx1zks92go2r9Eeyv76BsVcGqj");
        let mut raw = vec![1u8]; // Some(ChannelParams)
        raw.extend_from_slice(&[0u8; 40]); // u128 + u32 + u32 + u64 + u64
        raw.push(1u8); // Some(channel_id)
        raw.extend_from_slice(&[0x42u8; 32]);
        assert_eq!(decode_channel_id(&raw).unwrap(), Some([0x42u8; 32]));
    }

    #[test]
    fn retry_after_header_is_clamped_to_1_through_60_and_invalid_stays_none() {
        assert_eq!(parse_retry_after(Some("18446744073709551615")), Some(60));
        assert_eq!(parse_retry_after(Some("0")), Some(1));
        assert_eq!(parse_retry_after(Some("-1")), None);
        assert_eq!(parse_retry_after(Some("abc")), None);
        assert_eq!(parse_retry_after(Some(" 5 ")), Some(5));
        assert_eq!(parse_retry_after(Some("60")), Some(60));
        assert_eq!(parse_retry_after(Some("61")), Some(60));
        assert_eq!(parse_retry_after(None), None);
    }

    #[test]
    fn soak_light_client_pda_derivation_decoding_and_refusals() {
        const PROGRAM: &str = "7mtK1XJLdC1621o4FxVE7PZYEgjz1Z5dZsEZyWSUr8n5";
        const INSTANCE: &str = "0xbfc4a847d22783e751dec1160abb08eefac83b6b708b2659bce5bd9943d4c147";
        const EXPECTED_STORE_ADDR: &str = "4xX3vdYZx26prRhjKRSTf1tXTmmD73vPxdHvss4YaBes";
        const EXPECTED_ANCHOR_ADDR: &str = "6K7iWrg3Br7Wj5dR5eqZKrJzDkmMeasUSV35qEYjhkTV";
        const EXPECTED_BLOCK_HASH: &str = "0x997f3b1dda47eea1cde0e0283de9c304ced4b2737af5cd1dd49f3a18ed23529f";

        let store_rpc: Value = serde_json::from_str(include_str!("../testdata/lc-soak/store-4xX3vd.json")).unwrap();
        let anchor_rpc: Value = serde_json::from_str(include_str!("../testdata/lc-soak/anchor-6K7iWr.json")).unwrap();
        let store_acct = store_rpc["result"].clone();
        let anchor_acct = anchor_rpc["result"].clone();

        let program_bytes = crate::util::lez_account(PROGRAM).unwrap();
        let instance_bytes = crate::util::hex32(INSTANCE).unwrap();
        let block_hash_bytes = crate::util::hex32(EXPECTED_BLOCK_HASH).unwrap();

        // Exact PDA derivations for store and block-hash anchor.
        assert_eq!(b58(&attest_store_pda(&program_bytes, &instance_bytes)), EXPECTED_STORE_ADDR);
        assert_eq!(
            b58(&attest_anchor_pda(&program_bytes, &instance_bytes, ANCHOR_KIND_BLOCK_HASH, &block_hash_bytes)),
            EXPECTED_ANCHOR_ADDR
        );

        // Exact LcSummary decode (291 bytes on Sepolia).
        let store_bytes = actor_state(&store_acct, PROGRAM).unwrap();
        assert_eq!(store_bytes.len(), 291);
        let summary = decode_lc_summary(&store_bytes).unwrap();
        assert_eq!(summary.instance_id, instance_bytes);
        assert_eq!(summary.evm_chain_id, 11_155_111);
        assert_eq!(summary.finalized.beacon.slot, 11_858_080);
        assert_eq!(summary.finalized.beacon.proposer_index, 2_064);
        assert!(hex32_text(&summary.finalized.beacon_root).starts_with("0xca1c200b"));
        assert_eq!(hex32_text(&summary.finalized.execution.block_hash), EXPECTED_BLOCK_HASH);
        assert_eq!(summary.finalized.execution.state_root, None);
        assert_eq!(summary.finalized.execution.block_number, None);
        assert!(hex32_text(&summary.current_committee).starts_with("0xb00eeb78"));
        assert!(hex32_text(&summary.next_committee.unwrap()).starts_with("0x6d9e42ab"));
        assert_eq!(summary.updates, 180);

        // Exact AnchorRecord decode.
        let anchor_bytes = actor_state(&anchor_acct, PROGRAM).unwrap();
        let rec = decode_anchor_record(&anchor_bytes).unwrap();
        assert_eq!(rec.instance_id, instance_bytes);
        assert_eq!(rec.evm_chain_id, 11_155_111);
        assert_eq!(rec.anchor, LcAnchor::BlockHash(block_hash_bytes));
        assert_eq!(rec.beacon_slot, 11_858_080);
        assert_eq!(rec.beacon_root, summary.finalized.beacon_root);
        assert_eq!(rec.block_number, None);

        // Full read_light_client_counted against a recorded LezRpc.
        struct MapRpc(std::collections::HashMap<String, Value>);
        impl LezRpc for MapRpc {
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getAccount");
                let id = params.get(0).and_then(Value::as_str).unwrap_or("");
                Ok(self.0.get(id).cloned().unwrap_or(Value::Null))
            }
            fn describe(&self) -> String {
                "lc-soak".into()
            }
        }

        let mut dep = crate::config::default_deployment();
        dep.chain_id = 11_155_111;
        dep.attest_program = PROGRAM.to_owned();
        dep.attest_instance = INSTANCE.to_owned();

        let mut map = std::collections::HashMap::new();
        map.insert(EXPECTED_STORE_ADDR.to_owned(), store_acct.clone());
        map.insert(EXPECTED_ANCHOR_ADDR.to_owned(), anchor_acct.clone());
        let mut reads = 0u32;
        let head = read_light_client_counted(&MapRpc(map), &dep, &mut reads).unwrap();
        assert_eq!(reads, 2);
        assert_eq!(head.anchor_block_hash, block_hash_bytes);
        assert_eq!(head.anchor_block_number, None);
        assert_eq!(head.beacon_slot, 11_858_080);
        assert_eq!(head.updates, 180);
        assert!(head.anchor_recorded);

        // When the anchor account is absent, anchor_recorded is false (still 2 reads).
        let mut unrecorded_map = std::collections::HashMap::new();
        unrecorded_map.insert(EXPECTED_STORE_ADDR.to_owned(), store_acct.clone());
        let mut reads2 = 0u32;
        let head2 = read_light_client_counted(&MapRpc(unrecorded_map), &dep, &mut reads2).unwrap();
        assert_eq!(reads2, 2);
        assert!(!head2.anchor_recorded);

        // Truncated state and trailing bytes are refused.
        assert!(decode_lc_summary(&store_bytes[..store_bytes.len() - 1]).is_err());
        let mut long_store = store_bytes.clone();
        long_store.push(0);
        assert!(decode_lc_summary(&long_store).is_err());
        assert!(decode_anchor_record(&anchor_bytes[..anchor_bytes.len() - 1]).is_err());
        let mut long_anchor = anchor_bytes.clone();
        long_anchor.push(0);
        assert!(decode_anchor_record(&long_anchor).is_err());

        let mut trunc_map = std::collections::HashMap::new();
        trunc_map.insert(
            EXPECTED_STORE_ADDR.to_owned(),
            json!({ "nonce": 0, "data": { "actor_states": { PROGRAM: &store_bytes[..store_bytes.len() - 5] } } }),
        );
        let trunc_err = read_light_client(&MapRpc(trunc_map), &dep).unwrap_err();
        assert!(trunc_err.contains("shorter"), "{trunc_err}");

        // Wrong instance_id in the store is refused (plain text, no crash).
        let mut bad_instance = store_bytes.clone();
        bad_instance[0] ^= 0xff;
        let mut bad_inst_map = std::collections::HashMap::new();
        bad_inst_map.insert(
            EXPECTED_STORE_ADDR.to_owned(),
            json!({ "nonce": 0, "data": { "actor_states": { PROGRAM: bad_instance } } }),
        );
        let inst_err = read_light_client(&MapRpc(bad_inst_map), &dep).unwrap_err();
        assert!(inst_err.contains("instance"), "{inst_err}");

        // Wrong evm_chain_id in the store is refused (plain text, no crash).
        let mut bad_chain = store_bytes.clone();
        bad_chain[32..40].copy_from_slice(&1u64.to_le_bytes());
        let mut bad_chain_map = std::collections::HashMap::new();
        bad_chain_map.insert(
            EXPECTED_STORE_ADDR.to_owned(),
            json!({ "nonce": 0, "data": { "actor_states": { PROGRAM: bad_chain } } }),
        );
        let chain_err = read_light_client(&MapRpc(bad_chain_map), &dep).unwrap_err();
        assert!(chain_err.contains("chain"), "{chain_err}");
    }

    #[test]
    fn transient_classification_distinguishes_timeouts_and_502_503_504_from_real_failures() {
        let url = "https://lez.nameswallet.app/";

        // Transport errors (timeout, connection failure) are transient with existing code & message.
        let timed_out = http_transport_problem(url, "timed out reading response");
        assert_eq!(timed_out.code, "unreachable");
        assert_eq!(timed_out.message, "could not reach https://lez.nameswallet.app/ (timed out reading response)");
        assert!(timed_out.is_transient());

        // HTTP 502, 503, 504 and Cloudflare origin errors 520..=527, 530 are transient while
        // keeping existing codes and messages.
        for code in [502u16, 503, 504] {
            let p = http_status_problem(url, "getBlockRange", code, None, "");
            assert_eq!(p.code, "unreachable", "HTTP {code}");
            assert_eq!(p.message, format!("{url} answered HTTP {code} to getBlockRange"));
            assert!(p.is_transient(), "HTTP {code} should be transient");
        }
        for code in [520u16, 521, 522, 523, 524, 525, 526, 527, 530] {
            let p = http_status_problem(url, "getAccount", code, None, "");
            assert_eq!(p.code, "unreachable", "HTTP {code}");
            assert_eq!(p.message, format!("{url} answered HTTP {code} to getAccount"));
            assert!(p.is_transient(), "HTTP {code} should be transient");
            let expect_not_sent = matches!(code, 521 | 522 | 523 | 525 | 526 | 530);
            assert_eq!(p.is_not_sent(), expect_not_sent, "HTTP {code} not_sent classification");
        }
        let relay_busy = http_status_problem(url, "bridge_relayClaim", 503, Some(10), r#"{"error":{"message":"relay busy; retry later"}}"#);
        assert_eq!(relay_busy.code, "relay_busy");
        assert_eq!(relay_busy.retry_after, Some(10));
        assert!(relay_busy.is_transient());
        assert!(relay_busy.is_not_sent());

        let settle_busy = http_status_problem(url, "bridge_settle", 503, Some(15), r#"{"error":{"message":"settlement busy; retry later"}}"#);
        assert_eq!(settle_busy.code, "relay_busy");
        assert_eq!(settle_busy.retry_after, Some(15));
        assert!(settle_busy.is_transient());
        assert!(settle_busy.is_not_sent());

        let faucet_busy = http_status_problem(url, "bridge_faucet", 503, Some(7), r#"{"error":{"message":"faucet busy; retry later"}}"#);
        assert_eq!(faucet_busy.code, "relay_busy");
        assert_eq!(faucet_busy.retry_after, Some(7));
        assert!(faucet_busy.is_transient());
        assert!(faucet_busy.is_not_sent());

        // Proxy pre-forward "server busy" (new and old wording) and empty 503 are not_sent;
        // non-empty HTML 503 stays ambiguous.
        let server_busy_new = http_status_problem(url, "bridge_relayClaim", 503, Some(5), r#"{"error":{"message":"server busy; retry later; nothing was sent"}}"#);
        assert_eq!(server_busy_new.code, "relay_busy");
        assert_eq!(server_busy_new.retry_after, Some(5));
        assert!(server_busy_new.is_transient());
        assert!(server_busy_new.is_not_sent());

        let server_busy_old = http_status_problem(url, "bridge_relayClaim", 503, None, r#"{"error":{"message":"server busy; retry later"}}"#);
        assert_eq!(server_busy_old.code, "relay_busy");
        assert!(server_busy_old.is_transient());
        assert!(server_busy_old.is_not_sent());

        let empty_503 = http_status_problem(url, "bridge_relayClaim", 503, Some(5), "");
        assert_eq!(empty_503.code, "unreachable");
        assert_eq!(empty_503.retry_after, Some(5));
        assert!(empty_503.is_transient());
        assert!(empty_503.is_not_sent());

        let html_503 = http_status_problem(url, "bridge_relayClaim", 503, None, "<html>503 Service Unavailable</html>");
        assert!(html_503.is_transient());
        assert!(!html_503.is_not_sent(), "non-empty HTML 503 stays ambiguous");

        // Bare 502 "relay unavailable" is ambiguous (may have been sent); only "nothing was sent" is not_sent.
        let relay_down = http_status_problem(url, "bridge_relayClaim", 502, None, r#"{"error":{"message":"relay unavailable"}}"#);
        assert_eq!(relay_down.code, "relay_unavailable");
        assert!(relay_down.is_transient());
        assert!(!relay_down.is_not_sent());

        let relay_not_sent = http_status_problem(url, "bridge_relayClaim", 502, None, r#"{"error":{"message":"relay unavailable; nothing was sent"}}"#);
        assert_eq!(relay_not_sent.code, "relay_unavailable");
        assert!(relay_not_sent.is_transient());
        assert!(relay_not_sent.is_not_sent());

        // HTTP 400, 404, 500, 528 and 529 stay real failures.
        for code in [400u16, 404, 500, 528, 529] {
            let p = http_status_problem(url, "getBlockRange", code, None, "");
            assert_eq!(p.code, "unreachable", "HTTP {code}");
            assert_eq!(p.message, format!("{url} answered HTTP {code} to getBlockRange"));
            assert!(!p.is_transient(), "HTTP {code} must stay a real failure");
        }

        // HTTP 429 keeps rate_limited and retry_after (handled on its own path).
        let rl = http_status_problem(url, "getBlockRange", 429, Some(5), r#"{"error":{"message":"slow down"}}"#);
        assert_eq!(rl.code, "rate_limited");
        assert_eq!(rl.retry_after, Some(5));
        assert!(!rl.is_transient());

        // Non-JSON reply stays a real failure; socket timeout while reading body is transient.
        let bad_json = http_body_problem(url, &std::io::Error::new(std::io::ErrorKind::InvalidData, "expected value"));
        assert_eq!(bad_json.code, "unreachable");
        assert!(bad_json.message.contains("isn't JSON"));
        assert!(!bad_json.is_transient());

        let empty_json = http_body_problem(url, &std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "EOF"));
        assert!(!empty_json.is_transient());

        let body_timeout = http_body_problem(url, &std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"));
        assert!(body_timeout.is_transient());

        // JSON-RPC error answer (`refused`) stays a real failure.
        let refused = rpc_response_result(url, "getBlockRange", json!({"error": {"message": "invalid range"}})).unwrap_err();
        assert_eq!(refused.code, "refused");
        assert_eq!(refused.message, "https://lez.nameswallet.app/ refused getBlockRange: invalid range");
        assert!(!refused.is_transient());
    }

    #[test]
    fn http_timeouts_give_get_block_range_30s_other_reads_20s_and_relay_sends_150s() {
        let http = Http::new("https://lez.nameswallet.app/");
        assert_eq!(http.timeout_for("getBlockRange"), Duration::from_secs(30));
        assert_eq!(http.timeout_for("getLastBlockId"), Duration::from_secs(20));
        assert_eq!(http.timeout_for("getAccount"), Duration::from_secs(20));
        assert_eq!(http.timeout_for("bridge_relayInfo"), Duration::from_secs(20));
        assert_eq!(http.timeout_for("bridge_relayClaim"), Duration::from_secs(150));
        assert_eq!(http.timeout_for("bridge_relayBurn"), Duration::from_secs(150));
        assert_eq!(http.timeout_for("bridge_settle"), Duration::from_secs(150));
    }

    #[test]
    fn scan_blocks_halves_on_timeout_and_finds_burn_in_second_half() {
        crate::wallet::stand_in::reset();
        let needle = [0xabu8; 32];
        struct HalfRpc {
            needle: [u8; 32],
            target_block: u64,
            asked: std::sync::Mutex<Vec<(u64, u64)>>,
        }
        impl LezRpc for HalfRpc {
            fn describe(&self) -> String { "half-rpc".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                self.asked.lock().unwrap().push((a, b));
                if b - a + 1 > 50 {
                    return Err(http_transport_problem("https://lez.nameswallet.app/", "timed out"));
                }
                let list: Vec<Value> = (a..=b)
                    .map(|i| {
                        if i == self.target_block {
                            Value::from(self.needle.iter().map(|x| json!(x)).collect::<Vec<_>>())
                        } else {
                            json!([1, 2, 3])
                        }
                    })
                    .collect();
                Ok(Value::from(list))
            }
        }
        let dir = std::env::temp_dir().join(format!("lez-scan-half-{}", std::process::id()));
        let rpc = HalfRpc { needle, target_block: 175, asked: Default::default() };
        let res = scan_blocks(&rpc, &dir, &needle, 101, 200, MAX_RANGE);
        assert_eq!((res.found, res.last, res.problem, res.range_size, res.all_fast), (Some(175), 175, None, 50, false));
        assert_eq!(*rpc.asked.lock().unwrap(), vec![(101, 200), (101, 150), (151, 200)]);
        assert!(crate::wallet::stand_in::slept().is_empty(), "transient failures must never sleep");
    }

    #[test]
    fn scan_blocks_returns_problem_after_three_timeouts_at_25_with_last_kept() {
        crate::wallet::stand_in::reset();
        let needle = [0xcdu8; 32];
        struct StallAt25Rpc {
            asked: std::sync::Mutex<Vec<(u64, u64)>>,
        }
        impl LezRpc for StallAt25Rpc {
            fn describe(&self) -> String { "stall-25".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                self.asked.lock().unwrap().push((a, b));
                // First range 101..=150 succeeds after halving from 100; everything from 151 onward times out.
                if a == 101 && b == 150 {
                    return Ok(Value::from((a..=b).map(|_| json!([1, 2, 3])).collect::<Vec<_>>()));
                }
                Err(http_transport_problem("https://lez.nameswallet.app/", "timed out"))
            }
        }
        let dir = std::env::temp_dir().join(format!("lez-scan-stall25-{}", std::process::id()));
        let rpc = StallAt25Rpc { asked: Default::default() };
        let res = scan_blocks(&rpc, &dir, &needle, 101, 300, MAX_RANGE);
        assert_eq!(res.found, None);
        assert_eq!(res.last, 150, "last block read before stall must be kept");
        let p = res.problem.expect("must return problem after third transient failure at 25");
        assert!(p.is_transient(), "{p:?}");
        assert_eq!(res.range_size, MIN_SCAN_RANGE);
        assert!(!res.all_fast);
        assert_eq!(
            *rpc.asked.lock().unwrap(),
            vec![(101, 200), (101, 150), (151, 200), (151, 175), (151, 175), (151, 175)]
        );
        assert!(crate::wallet::stand_in::slept().is_empty(), "transient failures must never sleep");

        // Also check a 25-block range directly: retries immediately with no sleep, returns on 3rd timeout.
        crate::wallet::stand_in::reset();
        let dir2 = std::env::temp_dir().join(format!("lez-scan-stall25-direct-{}", std::process::id()));
        let rpc2 = StallAt25Rpc { asked: Default::default() };
        let res2 = scan_blocks(&rpc2, &dir2, &needle, 201, 225, MIN_SCAN_RANGE);
        assert_eq!((res2.found, res2.last, res2.range_size), (None, 200, MIN_SCAN_RANGE));
        assert!(res2.problem.expect("problem").is_transient());
        assert_eq!(*rpc2.asked.lock().unwrap(), vec![(201, 225), (201, 225), (201, 225)]);
        assert!(crate::wallet::stand_in::slept().is_empty(), "transient failures must never sleep");
    }

    #[test]
    fn scan_blocks_stops_when_budget_is_spent_without_sleeping() {
        let needle = [0x99u8; 32];
        struct TimedFailRpc {
            delay_ms: u64,
            asked: std::sync::Mutex<Vec<(u64, u64)>>,
            started_at: std::sync::Mutex<Vec<u64>>,
        }
        impl LezRpc for TimedFailRpc {
            fn describe(&self) -> String { "timed-fail".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                self.started_at.lock().unwrap().push(crate::wallet::clock::now_ms());
                crate::wallet::stand_in::advance_ms(self.delay_ms);
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                self.asked.lock().unwrap().push((a, b));
                Err(http_transport_problem("https://lez.nameswallet.app/", "timed out"))
            }
        }

        // 17.5 s per timeout: 100 -> 50 -> budget spent at exactly 35 s with range_size 25, 0 sleeps.
        crate::wallet::stand_in::reset();
        let dir1 = std::env::temp_dir().join(format!("lez-scan-budget1-{}", std::process::id()));
        let rpc1 = TimedFailRpc { delay_ms: 17_500, asked: Default::default(), started_at: Default::default() };
        let res1 = scan_blocks(&rpc1, &dir1, &needle, 101, 300, MAX_RANGE);
        assert_eq!((res1.found, res1.last, res1.range_size, res1.all_fast), (None, 100, MIN_SCAN_RANGE, false));
        assert!(res1.problem.expect("transient problem").is_transient());
        assert_eq!(*rpc1.asked.lock().unwrap(), vec![(101, 200), (101, 150)]);
        assert_eq!(crate::wallet::clock::now_ms(), SCAN_BUDGET_MS);
        assert!(crate::wallet::stand_in::slept().is_empty());

        // 30 s per timeout (real getBlockRange timeout): second attempt starts at 30 s < 35 s,
        // third attempt never starts because 60 s >= 35 s; range_size ends at 25, 0 sleeps.
        crate::wallet::stand_in::reset();
        let dir2 = std::env::temp_dir().join(format!("lez-scan-budget2-{}", std::process::id()));
        let rpc2 = TimedFailRpc { delay_ms: 30_000, asked: Default::default(), started_at: Default::default() };
        let res2 = scan_blocks(&rpc2, &dir2, &needle, 101, 300, MAX_RANGE);
        assert_eq!((res2.found, res2.last, res2.range_size), (None, 100, MIN_SCAN_RANGE));
        assert!(res2.problem.expect("transient problem").is_transient());
        assert_eq!(*rpc2.asked.lock().unwrap(), vec![(101, 200), (101, 150)]);
        assert!(rpc2.started_at.lock().unwrap().iter().all(|&t| t < SCAN_BUDGET_MS));
        assert!(crate::wallet::stand_in::slept().is_empty());

        // 35 s on first timeout: stops after 1 attempt with range_size halved to 50 (< 100).
        crate::wallet::stand_in::reset();
        let dir3 = std::env::temp_dir().join(format!("lez-scan-budget3-{}", std::process::id()));
        let rpc3 = TimedFailRpc { delay_ms: 35_000, asked: Default::default(), started_at: Default::default() };
        let res3 = scan_blocks(&rpc3, &dir3, &needle, 101, 300, MAX_RANGE);
        assert_eq!((res3.found, res3.last, res3.range_size), (None, 100, 50));
        assert!(res3.problem.expect("transient problem").is_transient());
        assert_eq!(*rpc3.asked.lock().unwrap(), vec![(101, 200)]);
        assert_eq!(crate::wallet::clock::now_ms(), SCAN_BUDGET_MS);
        assert!(crate::wallet::stand_in::slept().is_empty());

        // Slow-but-succeeding reads (18 s each): stops before starting a 3rd read once budget is spent.
        crate::wallet::stand_in::reset();
        struct SlowOkRpc {
            delay_ms: u64,
            asked: std::sync::Mutex<Vec<(u64, u64)>>,
        }
        impl LezRpc for SlowOkRpc {
            fn describe(&self) -> String { "slow-ok".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                crate::wallet::stand_in::advance_ms(self.delay_ms);
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                self.asked.lock().unwrap().push((a, b));
                Ok(Value::from((a..=b).map(|_| json!([1, 2, 3])).collect::<Vec<_>>()))
            }
        }
        let dir4 = std::env::temp_dir().join(format!("lez-scan-budget4-{}", std::process::id()));
        let rpc4 = SlowOkRpc { delay_ms: 18_000, asked: Default::default() };
        let res4 = scan_blocks(&rpc4, &dir4, &needle, 101, 500, MAX_RANGE);
        assert_eq!((res4.found, res4.last, res4.range_size, res4.all_fast), (None, 300, MAX_RANGE, false));
        assert!(res4.problem.expect("budget problem").is_transient());
        assert_eq!(*rpc4.asked.lock().unwrap(), vec![(101, 200), (201, 300)]);
        assert!(crate::wallet::stand_in::slept().is_empty());
    }

    #[test]
    fn scan_blocks_http_400_is_real_failure_at_once() {
        crate::wallet::stand_in::reset();
        let needle = [0xefu8; 32];
        struct BadReqRpc(std::sync::Mutex<Vec<(u64, u64)>>);
        impl LezRpc for BadReqRpc {
            fn describe(&self) -> String { "bad-req".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                self.0.lock().unwrap().push((a, b));
                Err(http_status_problem("https://lez.nameswallet.app/", method, 400, None, r#"{"error":{"message":"bad range"}}"#))
            }
        }
        let dir = std::env::temp_dir().join(format!("lez-scan-http400-{}", std::process::id()));
        let rpc = BadReqRpc(Default::default());
        let res = scan_blocks(&rpc, &dir, &needle, 101, 200, MAX_RANGE);
        assert_eq!((res.found, res.last, res.range_size), (None, 100, MAX_RANGE));
        let p = res.problem.expect("HTTP 400 must fail");
        assert!(!p.is_transient(), "{p:?}");
        assert!(p.message.contains("HTTP 400"), "{p:?}");
        assert_eq!(*rpc.0.lock().unwrap(), vec![(101, 200)]);
        assert!(crate::wallet::stand_in::slept().is_empty());
    }

    #[test]
    fn scan_blocks_validates_empty_short_oversized_and_unreadable_replies() {
        let needle = [0x77u8; 32];
        let needle_json = Value::from(needle.iter().map(|x| json!(x)).collect::<Vec<_>>());

        struct ScriptedRpc {
            replies: std::sync::Mutex<std::collections::VecDeque<Value>>,
            asked: std::sync::Mutex<Vec<(u64, u64)>>,
        }
        impl LezRpc for ScriptedRpc {
            fn describe(&self) -> String { "scripted".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                self.asked.lock().unwrap().push((a, b));
                Ok(self.replies.lock().unwrap().pop_front().expect("scripted reply"))
            }
        }

        // 1. Empty list for a non-empty range is a problem and leaves `last` unchanged.
        crate::wallet::stand_in::reset();
        let dir1 = std::env::temp_dir().join(format!("lez-scan-empty-{}", std::process::id()));
        let rpc1 = ScriptedRpc {
            replies: std::sync::Mutex::new(std::collections::VecDeque::from([json!([])])),
            asked: Default::default(),
        };
        let res1 = scan_blocks(&rpc1, &dir1, &needle, 101, 110, MAX_RANGE);
        assert_eq!((res1.found, res1.last, res1.all_fast), (None, 100, false));
        let p1 = res1.problem.expect("empty list must be a problem");
        assert!(!p1.is_transient(), "{p1:?}");
        assert!(p1.message.contains("0 of 10"), "{p1:?}");

        // 2. Unreadable entry at index 0 leaves `last` unchanged; unreadable entry mid-range
        //    advances `last` only over the contiguous readable prefix.
        crate::wallet::stand_in::reset();
        let dir2 = std::env::temp_dir().join(format!("lez-scan-unreadable-{}", std::process::id()));
        let rpc2 = ScriptedRpc {
            replies: std::sync::Mutex::new(std::collections::VecDeque::from([
                json!([{"bad": true}, [1, 2], [3, 4]]),
                json!([[1], [2], [3], "!!!not-base64!!!", [5]]),
            ])),
            asked: Default::default(),
        };
        let res2a = scan_blocks(&rpc2, &dir2, &needle, 201, 203, MAX_RANGE);
        assert_eq!((res2a.found, res2a.last, res2a.all_fast), (None, 200, false));
        let p2a = res2a.problem.expect("unreadable first entry must be a problem");
        assert!(p2a.message.contains("block 201"), "{p2a:?}");

        let res2b = scan_blocks(&rpc2, &dir2, &needle, 201, 205, MAX_RANGE);
        assert_eq!((res2b.found, res2b.last, res2b.all_fast), (None, 203, false));
        let p2b = res2b.problem.expect("unreadable mid entry must be a problem");
        assert!(p2b.message.contains("block 204"), "{p2b:?}");

        // 3. Oversized reply: takes at most the blocks asked; a needle past `want` is ignored
        //    and `last` advances only to `b`.
        crate::wallet::stand_in::reset();
        let dir3 = std::env::temp_dir().join(format!("lez-scan-oversized-{}", std::process::id()));
        let rpc3 = ScriptedRpc {
            replies: std::sync::Mutex::new(std::collections::VecDeque::from([
                json!([[1], [2], [3], needle_json.clone(), needle_json.clone()]),
            ])),
            asked: Default::default(),
        };
        let res3 = scan_blocks(&rpc3, &dir3, &needle, 301, 303, MAX_RANGE);
        assert_eq!((res3.found, res3.last, res3.problem), (None, 303, None));

        // 4. Short reply: advances `last` only over the blocks returned, returns a problem,
        //    and the next read starts from `last + 1` and finds a burn left out by the short reply.
        crate::wallet::stand_in::reset();
        let dir4 = std::env::temp_dir().join(format!("lez-scan-short-{}", std::process::id()));
        let mut second_range: Vec<Value> = (104..=110).map(|_| json!([1, 2])).collect();
        second_range[4] = needle_json.clone(); // block 108 (104 + 4)
        let rpc4 = ScriptedRpc {
            replies: std::sync::Mutex::new(std::collections::VecDeque::from([
                json!([[1], [2], [3]]), // only 3 of 10 blocks (101..=103)
                Value::Array(second_range),
            ])),
            asked: Default::default(),
        };
        let res4a = scan_blocks(&rpc4, &dir4, &needle, 101, 110, MAX_RANGE);
        assert_eq!((res4a.found, res4a.last, res4a.all_fast), (None, 103, false));
        let p4a = res4a.problem.expect("short reply must be a problem");
        assert!(p4a.is_transient(), "a short reply is retried from the prefix: {p4a:?}");
        assert!(p4a.message.contains("3 of 10"), "{p4a:?}");

        // Next read starts at res4a.last + 1 (104) and finds the burn at block 108.
        let res4b = scan_blocks(&rpc4, &dir4, &needle, res4a.last + 1, 110, MAX_RANGE);
        assert_eq!((res4b.found, res4b.last, res4b.problem), (Some(108), 108, None));
        assert_eq!(*rpc4.asked.lock().unwrap(), vec![(101, 110), (104, 110)]);
    }

    #[test]
    fn block_heights_near_u64_max_are_refused_and_scan_blocks_stops_cleanly_at_u64_max() {
        // parse_tip_height boundary: MAX_BLOCK_HEIGHT - 1 passes; MAX_BLOCK_HEIGHT and u64::MAX fail as real errors.
        assert_eq!(parse_tip_height(&json!(MAX_BLOCK_HEIGHT - 1)).unwrap(), MAX_BLOCK_HEIGHT - 1);
        for bad in [MAX_BLOCK_HEIGHT, u64::MAX] {
            let p = parse_tip_height(&json!(bad)).unwrap_err();
            assert!(!p.is_transient(), "out-of-range tip {bad} must not be transient: {p:?}");
            assert!(p.message.contains("out-of-range"), "{p:?}");
        }
        let null_err = parse_tip_height(&Value::Null).unwrap_err();
        assert!(!null_err.is_transient());

        // scan_blocks right up to u64::MAX stops cleanly without overflow or infinite loop.
        crate::wallet::stand_in::reset();
        let needle = [0x44u8; 32];
        struct MaxRangeRpc {
            needle_at: Option<u64>,
            needle: [u8; 32],
            asked: std::sync::Mutex<Vec<(u64, u64)>>,
        }
        impl LezRpc for MaxRangeRpc {
            fn describe(&self) -> String { "max-range".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                self.asked.lock().unwrap().push((a, b));
                let list: Vec<Value> = (a..=b)
                    .map(|i| {
                        if self.needle_at == Some(i) {
                            Value::from(self.needle.iter().map(|x| json!(x)).collect::<Vec<_>>())
                        } else {
                            json!([1, 2])
                        }
                    })
                    .collect();
                Ok(Value::Array(list))
            }
        }
        let dir = std::env::temp_dir().join(format!("lez-scan-max-{}", std::process::id()));
        let rpc1 = MaxRangeRpc { needle_at: None, needle, asked: Default::default() };
        let res1 = scan_blocks(&rpc1, &dir, &needle, u64::MAX - 5, u64::MAX, MAX_RANGE);
        assert_eq!((res1.found, res1.last, res1.problem), (None, u64::MAX, None));
        assert_eq!(*rpc1.asked.lock().unwrap(), vec![(u64::MAX - 5, u64::MAX)]);

        let rpc2 = MaxRangeRpc { needle_at: Some(u64::MAX), needle, asked: Default::default() };
        let res2 = scan_blocks(&rpc2, &dir, &needle, u64::MAX, u64::MAX, MAX_RANGE);
        assert_eq!((res2.found, res2.last, res2.problem), (Some(u64::MAX), u64::MAX, None));
        assert_eq!(*rpc2.asked.lock().unwrap(), vec![(u64::MAX, u64::MAX)]);
    }

    #[test]
    fn scan_blocks_slow_429_respects_scan_budget_and_call_time() {
        let needle = [0x55u8; 32];
        struct Slow429Rpc {
            delay_ms: u64,
            retry_after: u64,
            first_range_ok_delay_ms: Option<u64>,
            calls: std::sync::Mutex<u64>,
        }
        impl LezRpc for Slow429Rpc {
            fn describe(&self) -> String { "slow-429".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                let mut c = self.calls.lock().unwrap();
                *c += 1;
                if *c == 1 {
                    if let Some(ok_delay) = self.first_range_ok_delay_ms {
                        crate::wallet::stand_in::advance_ms(ok_delay);
                        let a = params[0].as_u64().unwrap();
                        let b = params[1].as_u64().unwrap();
                        return Ok(Value::Array((a..=b).map(|_| json!([1, 2])).collect()));
                    }
                }
                crate::wallet::stand_in::advance_ms(self.delay_ms);
                Err(http_status_problem(
                    "https://lez.nameswallet.app/",
                    method,
                    429,
                    Some(self.retry_after),
                    r#"{"error":{"message":"slow down"}}"#,
                ))
            }
        }

        // 1. 29 s per 429 with Retry-After: 1 stops after 1 call (never spins 20 times),
        //    tested on both the stand-in path and the live pacer path.
        crate::wallet::stand_in::reset();
        crate::wallet::stand_in::answer("noop", json!({}));
        let dir1 = std::env::temp_dir().join(format!("lez-scan-slow429-1-{}", std::process::id()));
        let rpc1 = Slow429Rpc { delay_ms: 29_000, retry_after: 1, first_range_ok_delay_ms: None, calls: Default::default() };
        let res1 = scan_blocks(&rpc1, &dir1, &needle, 101, 200, MAX_RANGE);
        assert_eq!((res1.found, res1.last, res1.reads), (None, 100, 1));
        assert_eq!(res1.problem.as_ref().map(|p| p.code), Some("rate_limited"));
        assert!(crate::wallet::clock::now_ms() <= SCAN_BUDGET_MS);
        assert!(crate::wallet::stand_in::slept().is_empty());

        // Same 29 s slow 429 on the live pacer path (stand_in::has_answers() == false).
        crate::wallet::stand_in::reset();
        let dir1b = std::env::temp_dir().join(format!("lez-scan-slow429-1b-{}", std::process::id()));
        let rpc1b = Slow429Rpc { delay_ms: 29_000, retry_after: 1, first_range_ok_delay_ms: None, calls: Default::default() };
        let res1b = scan_blocks(&rpc1b, &dir1b, &needle, 101, 200, MAX_RANGE);
        assert_eq!((res1b.found, res1b.last, res1b.reads), (None, 100, 1));
        assert_eq!(res1b.problem.as_ref().map(|p| p.code), Some("rate_limited"));
        assert!(crate::wallet::clock::now_ms() <= SCAN_BUDGET_MS);

        // 2. 12 s per 429 with Retry-After: 1: 1st call spends 12 s + 1 s sleep (13 s), 2nd call
        //    spends 12 s (25 s total) exhausting remaining_rl_ms -> stops after 2 calls.
        crate::wallet::stand_in::reset();
        crate::wallet::stand_in::answer("noop", json!({}));
        let dir2 = std::env::temp_dir().join(format!("lez-scan-slow429-2-{}", std::process::id()));
        let rpc2 = Slow429Rpc { delay_ms: 12_000, retry_after: 1, first_range_ok_delay_ms: None, calls: Default::default() };
        let res2 = scan_blocks(&rpc2, &dir2, &needle, 101, 200, MAX_RANGE);
        assert_eq!((res2.found, res2.last, res2.reads), (None, 100, 2));
        assert_eq!(res2.problem.as_ref().map(|p| p.code), Some("rate_limited"));
        assert_eq!(crate::wallet::clock::now_ms(), 25_000);
        assert_eq!(crate::wallet::stand_in::slept(), vec![1_000]);

        // 3. Range 1 succeeds after 30 s; range 2 gets a 429 with Retry-After: 10 after 1 s:
        //    remaining scan budget is 4 s < 10 s, so it returns rate_limited without sleeping.
        crate::wallet::stand_in::reset();
        crate::wallet::stand_in::answer("noop", json!({}));
        let dir3 = std::env::temp_dir().join(format!("lez-scan-slow429-3-{}", std::process::id()));
        let rpc3 = Slow429Rpc { delay_ms: 1_000, retry_after: 10, first_range_ok_delay_ms: Some(30_000), calls: Default::default() };
        let res3 = scan_blocks(&rpc3, &dir3, &needle, 101, 300, MAX_RANGE);
        assert_eq!((res3.found, res3.last, res3.reads), (None, 200, 2));
        assert_eq!(res3.problem.as_ref().map(|p| p.code), Some("rate_limited"));
        assert_eq!(crate::wallet::clock::now_ms(), 31_000);
        assert!(crate::wallet::stand_in::slept().is_empty());
    }

    #[test]
    fn http_reply_limits_reject_oversized_bodies_as_non_transient_and_scan_blocks_skips_oversized_block() {
        assert_eq!(http_reply_limit("getBlockRange"), 32 * 1024 * 1024);
        assert_eq!(http_reply_limit("getAccount"), 4 * 1024 * 1024);
        assert_eq!(http_reply_limit("getLastBlockId"), 4 * 1024 * 1024);

        // Reply larger than the limit is a real, non-transient problem with a plain message.
        let oversized = vec![b' '; crate::util::MAX_RPC_REPLY_BYTES + 1];
        let prob = read_http_json_reply(
            "https://lez.example/",
            "getAccount",
            std::io::Cursor::new(oversized.clone()),
            http_reply_limit("getAccount"),
        )
        .unwrap_err();
        assert_eq!(prob.code, "reply_too_large");
        assert!(!prob.is_transient(), "oversized reply must not be transient: {prob:?}");
        assert!(prob.message.contains("larger than 4 MB"), "{prob:?}");

        // Same for an oversized HTTP status error body.
        let err_prob = read_http_error_body(
            "https://lez.example/",
            "getAccount",
            std::io::Cursor::new(oversized),
            crate::util::MAX_RPC_REPLY_BYTES,
        )
        .unwrap_err();
        assert_eq!(err_prob.code, "reply_too_large");
        assert!(!err_prob.is_transient());
        assert!(err_prob.message.contains("larger than 4 MB"), "{err_prob:?}");

        // getBlockRange accepts a body larger than 4 MB (up to 32 MB), and rejects > 32 MB.
        let mut five_mb = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"".to_vec();
        five_mb.resize(5 * 1024 * 1024, b'a');
        five_mb.extend_from_slice(b"\"}");
        assert!(
            read_http_json_reply(
                "https://lez.example/",
                "getBlockRange",
                std::io::Cursor::new(five_mb),
                http_reply_limit("getBlockRange"),
            )
            .is_ok(),
            "getBlockRange should accept replies up to 32 MB"
        );
        let over_32mb = vec![b' '; crate::util::MAX_BLOCK_RANGE_REPLY_BYTES + 1];
        let p32 = read_http_json_reply(
            "https://lez.example/",
            "getBlockRange",
            std::io::Cursor::new(over_32mb),
            http_reply_limit("getBlockRange"),
        )
        .unwrap_err();
        assert_eq!(p32.code, "reply_too_large");
        assert!(p32.is_transient(), "an oversized getBlockRange reply halves the range");
        assert!(p32.message.contains("larger than 32 MB"), "{p32:?}");

        // scan_blocks skips a single block over 4 MB with a non-transient problem while keeping earlier blocks.
        struct HugeBlockRpc(Value);
        impl LezRpc for HugeBlockRpc {
            fn describe(&self) -> String { "huge-block-rpc".into() }
            fn call(&self, method: &str, _: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                Ok(self.0.clone())
            }
        }
        // 4 MB + 3 bytes encoded as base64 (`'A'` repeats -> all zero bytes, 4 chars = 3 bytes).
        let huge_b64 = "A".repeat(((crate::util::MAX_SINGLE_BLOCK_BYTES / 3) + 2) * 4);
        let needle = [0xeeu8; 32];
        let rpc = HugeBlockRpc(json!([[], huge_b64, needle.to_vec()]));
        crate::wallet::stand_in::reset();
        crate::wallet::stand_in::answer("noop", json!({}));
        let dir = std::env::temp_dir().join(format!("lez-scan-huge-blk-{}", std::process::id()));
        let res = scan_blocks(&rpc, &dir, &needle, 10, 12, MAX_RANGE);
        assert_eq!(res.found, None);
        assert_eq!(res.last, 10, "block 10 was read; oversized block 11 must be skipped with a problem");
        let p = res.problem.expect("expected problem on >4 MB block");
        assert_eq!(p.code, "block_too_large");
        assert!(!p.is_transient());
        assert!(p.message.contains("block 11") && p.message.contains(&format!("larger than {} MB", crate::util::MAX_SINGLE_BLOCK_BYTES / (1024 * 1024))), "{p:?}");
    }

    #[test]
    fn read_light_client_looks_up_actor_states_by_canonical_b58() {
        let mut d = crate::config::default_deployment();
        let canonical = "11111111111111111111111111111116";
        d.attest_program = format!("  Public/{canonical}  ");
        let inst = [0x88u8; 32];
        d.attest_instance = format!("0x{}", crate::util::to_hex(&inst));
        let prog = crate::util::lez_account(&d.attest_program).unwrap();
        assert_eq!(b58(&prog), canonical);

        let anchor_hash = [0x5au8; 32];
        let mut store_bytes = Vec::new();
        store_bytes.extend_from_slice(&inst);
        store_bytes.extend_from_slice(&d.chain_id.to_le_bytes());
        store_bytes.extend_from_slice(&1000u64.to_le_bytes());
        store_bytes.extend_from_slice(&12u64.to_le_bytes());
        store_bytes.extend_from_slice(&[0x11; 32]);
        store_bytes.extend_from_slice(&[0x22; 32]);
        store_bytes.extend_from_slice(&[0x33; 32]);
        store_bytes.extend_from_slice(&[0x44; 32]);
        store_bytes.extend_from_slice(&anchor_hash);
        store_bytes.push(0); // state_root = None
        store_bytes.push(1); // block_number = Some(12345)
        store_bytes.extend_from_slice(&12_345u64.to_le_bytes());
        store_bytes.extend_from_slice(&[0x55; 32]);
        store_bytes.push(0); // next_committee = None
        store_bytes.extend_from_slice(&7u64.to_le_bytes());

        let mut anchor_bytes = Vec::new();
        anchor_bytes.extend_from_slice(&inst);
        anchor_bytes.extend_from_slice(&d.chain_id.to_le_bytes());
        anchor_bytes.push(0); // BlockHash
        anchor_bytes.extend_from_slice(&anchor_hash);
        anchor_bytes.extend_from_slice(&1000u64.to_le_bytes());
        anchor_bytes.extend_from_slice(&[0x44; 32]);
        anchor_bytes.push(0); // block_number = None

        let store_id = b58(&attest_store_pda(&prog, &inst));
        let anchor_id = b58(&attest_anchor_pda(&prog, &inst, ANCHOR_KIND_BLOCK_HASH, &anchor_hash));

        struct CanonicalLcRpc {
            canonical: String,
            store_id: String,
            store_bytes: Vec<u8>,
            anchor_id: String,
            anchor_bytes: Vec<u8>,
        }
        impl LezRpc for CanonicalLcRpc {
            fn describe(&self) -> String { "canonical-lc".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getAccount");
                let id = params[0].as_str().unwrap_or_default();
                let bytes = if id == self.store_id {
                    &self.store_bytes
                } else if id == self.anchor_id {
                    &self.anchor_bytes
                } else {
                    return Ok(Value::Null);
                };
                Ok(json!({ "data": { "actor_states": { &self.canonical: bytes } } }))
            }
        }

        let rpc = CanonicalLcRpc {
            canonical: canonical.to_owned(),
            store_id,
            store_bytes,
            anchor_id,
            anchor_bytes,
        };
        let mut reads = 0u32;
        let head = read_light_client_counted_detailed(&rpc, &d, &mut reads).unwrap();
        assert_eq!(reads, 2);
        assert_eq!(head.program, canonical);
        assert!(head.anchor_recorded);
        assert_eq!(head.anchor_block_hash, anchor_hash);
        assert_eq!(head.anchor_block_number, Some(12_345));
    }

    #[test]
    fn http_status_and_rpc_error_truncate_said_to_400_chars() {
        let long_ascii = format!("{}TAIL", "x".repeat(400));
        let long_utf8 = format!("{}TAIL", "€".repeat(400));

        // http_status_problem (HTTP 500) cuts said to 400 chars (ASCII and multi-byte UTF-8).
        let body_ascii = json!({ "error": { "message": long_ascii } }).to_string();
        let p500 = http_status_problem("https://lez.example/", "getAccount", 500, None, &body_ascii);
        assert!(!p500.message.contains("TAIL"), "said must be cut at 400 chars: {}", p500.message);
        let prefix = "https://lez.example/ answered HTTP 500 to getAccount: ";
        let kept = p500.message.strip_prefix(prefix).unwrap();
        assert_eq!(kept.chars().count(), 400);

        let body_utf8 = json!({ "error": { "message": long_utf8 } }).to_string();
        let p429 = http_status_problem("https://lez.example/", "getAccount", 429, Some(2), &body_utf8);
        assert!(!p429.message.contains("TAIL"));
        assert!(p429.message.contains(&"€".repeat(400)));

        // rpc_response_result cuts error.message to 400 chars.
        let rpc_err = rpc_response_result(
            "https://lez.example/",
            "getAccount",
            json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32000, "message": long_utf8 } }),
        )
        .unwrap_err();
        assert_eq!(rpc_err.code, "refused");
        assert!(!rpc_err.message.contains("TAIL"));
        let rpc_kept = rpc_err.message.strip_prefix("https://lez.example/ refused getAccount: ").unwrap();
        assert_eq!(rpc_kept.chars().count(), 400);
    }

    #[test]
    fn r35_item7_null_block_is_missing_on_state_bytes_and_scan_blocks() {
        crate::wallet::stand_in::reset();
        // state_bytes(Null) must be None (never empty bytes).
        assert!(state_bytes(&Value::Null).is_none(), "state_bytes(Null) must return None");
        // actor_state still treats an absent actor entry as empty bytes.
        let acct = json!({ "data": { "actor_states": {} } });
        assert_eq!(actor_state(&acct, NATIVE), Some(Vec::new()));

        struct NullRangeRpc {
            reply: Value,
        }
        impl LezRpc for NullRangeRpc {
            fn describe(&self) -> String { "null-range-rpc".into() }
            fn call(&self, method: &str, _params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                Ok(self.reply.clone())
            }
        }

        let dir = std::env::temp_dir().join(format!("lez-r35-null-scan-{}", std::process::id()));
        let needle = [0x99u8; 32];

        // 1. [null] at block 10: must NOT advance `last` past 9 and must return a problem.
        let rpc1 = NullRangeRpc { reply: json!([null]) };
        let res1 = scan_blocks(&rpc1, &dir, &needle, 10, 10, 10);
        assert!(res1.found.is_none());
        assert_eq!(res1.last, 9, "must not move past null block 10: {res1:?}");
        assert!(res1.problem.is_some(), "null block must return a problem: {res1:?}");

        // 2. [blk10, null, blk12]: scans blk10, stops before null blk11 (last=10), returns a problem.
        let rpc2 = NullRangeRpc { reply: json!([[1, 2, 3], null, needle.to_vec()]) };
        let res2 = scan_blocks(&rpc2, &dir, &needle, 10, 12, 10);
        assert!(res2.found.is_none(), "must not scan past null block 11");
        assert_eq!(res2.last, 10, "must keep prefix up to 10 and stop before null 11: {res2:?}");
        assert!(res2.problem.is_some(), "null block 11 must return a problem: {res2:?}");
    }

    #[test]
    fn tx_receipt_reads_success_null_and_rejects_malformed() {
        struct ReceiptRpc(Value);
        impl LezRpc for ReceiptRpc {
            fn describe(&self) -> String { "receipt-rpc".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getTransactionReceipt");
                assert_eq!(params, json!(["abcd"]));
                Ok(self.0.clone())
            }
        }

        assert_eq!(tx_receipt(&ReceiptRpc(Value::Null), "abcd").unwrap(), None);
        assert_eq!(
            tx_receipt(
                &ReceiptRpc(json!({
                    "success": true,
                    "fee": { "gas_exec": 10, "gas_stor": 2, "fee_base": 8, "tip": 0, "refund": 1 }
                })),
                "abcd"
            )
            .unwrap(),
            Some(true)
        );
        // Fee fields are ignored (not parsed).
        assert_eq!(
            tx_receipt(&ReceiptRpc(json!({ "success": false, "fee": "unparsed" })), "abcd").unwrap(),
            Some(false)
        );
        for bad in [
            json!({}),
            json!({ "success": "true" }),
            json!({ "success": null }),
            json!({ "success": 1 }),
            json!(true),
            json!(["true"]),
            json!("ok"),
        ] {
            let err = tx_receipt(&ReceiptRpc(bad.clone()), "abcd").unwrap_err();
            assert_eq!(err.code, "unreachable", "malformed receipt {bad} must return Problem");
        }
    }

    #[test]
    fn tx_receipt_cached_classifies_refusals_caches_one_hour_and_never_caches_null_receipt_malformed_or_503() {
        reset_receipt_unsupported();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);

        struct FakeReceiptEndpoint {
            url: String,
            reply: std::sync::Mutex<Result<Value, Problem>>,
            calls: std::sync::atomic::AtomicU32,
        }
        impl LezRpc for FakeReceiptEndpoint {
            fn describe(&self) -> String {
                self.url.clone()
            }
            fn call(&self, method: &str, _params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getTransactionReceipt");
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.reply.lock().unwrap().clone()
            }
        }

        // 1. Classification of real "not served" vs other errors and transient/outage problems.
        let p403_32601 = http_status_problem(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            403,
            None,
            r#"{"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "method not served here"}}"#,
        );
        let p403_json_no_code = http_status_problem(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            403,
            None,
            r#"{"error": "forbidden"}"#,
        );
        let p403_html = http_status_problem(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            403,
            None,
            "<html><title>403 Forbidden</title>Cloudflare</html>",
        );
        let p404_json = http_status_problem(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            404,
            None,
            r#"{"error": "not found"}"#,
        );
        let p404_plain = http_status_problem("https://rc3-classify.test/", "getTransactionReceipt", 404, None, "not found");
        let p405_json = http_status_problem(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            405,
            None,
            r#"{"error": {"code": -32000, "message": "method not allowed"}}"#,
        );
        let p405_plain = http_status_problem("https://rc3-classify.test/", "getTransactionReceipt", 405, None, "method not allowed");
        let p200_32601 = rpc_response_result(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "Method not found"}}),
        )
        .unwrap_err();
        let p200_32602 = rpc_response_result(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602, "message": "Invalid params"}}),
        )
        .unwrap_err();
        let p200_32603 = rpc_response_result(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32603, "message": "Internal error"}}),
        )
        .unwrap_err();
        let p200_no_code = rpc_response_result(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            json!({"jsonrpc": "2.0", "id": 1, "error": {"message": "no code"}}),
        )
        .unwrap_err();
        let p400_32602 = http_status_problem(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            400,
            None,
            r#"{"jsonrpc": "2.0", "id": 1, "error": {"code": -32602, "message": "bad request"}}"#,
        );
        let p400_32601 = http_status_problem(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            400,
            None,
            r#"{"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "method not found"}}"#,
        );
        let p401_json = http_status_problem(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            401,
            None,
            r#"{"jsonrpc": "2.0", "id": 1, "error": {"code": -32001, "message": "unauthorized"}}"#,
        );
        let p408_json = http_status_problem(
            "https://rc3-classify.test/",
            "getTransactionReceipt",
            408,
            None,
            r#"{"error": "request timeout"}"#,
        );
        let p503 = http_status_problem("https://rc3-classify.test/", "getTransactionReceipt", 503, Some(5), "");
        let p429 = http_status_problem("https://rc3-classify.test/", "getTransactionReceipt", 429, Some(5), "slow down");
        let p_timeout = http_transport_problem("https://rc3-classify.test/", "timed out");

        // rpc_code is kept on Problem (None when absent).
        assert_eq!(p403_32601.rpc_code, Some(-32601));
        assert_eq!(p403_json_no_code.rpc_code, None);
        assert_eq!(p200_32601.rpc_code, Some(-32601));
        assert_eq!(p200_32602.rpc_code, Some(-32602));
        assert_eq!(p200_32603.rpc_code, Some(-32603));
        assert_eq!(p200_no_code.rpc_code, None);
        assert_eq!(p400_32602.rpc_code, Some(-32602));
        assert_eq!(p401_json.rpc_code, Some(-32001));
        assert_eq!(p503.rpc_code, None);

        // Real "not served": -32601 (any HTTP status) or HTTP 403/404/405 with JSON body.
        assert!(is_receipt_not_served(&p403_32601));
        assert!(is_receipt_not_served(&p403_json_no_code));
        assert!(is_receipt_not_served(&p404_json));
        assert!(is_receipt_not_served(&p405_json));
        assert!(is_receipt_not_served(&p200_32601));
        assert!(is_receipt_not_served(&p400_32601));

        // Not "not served": non-JSON 403/404/405, other JSON-RPC codes, 400/401/408, 429, 5xx, timeout.
        assert!(!is_receipt_not_served(&p403_html), "Cloudflare HTML 403 must not count as not served");
        assert!(!is_receipt_not_served(&p404_plain), "plain-text 404 must not count as not served");
        assert!(!is_receipt_not_served(&p405_plain), "plain-text 405 must not count as not served");
        assert!(!is_receipt_not_served(&p200_32602));
        assert!(!is_receipt_not_served(&p200_32603));
        assert!(!is_receipt_not_served(&p200_no_code));
        assert!(!is_receipt_not_served(&p400_32602));
        assert!(!is_receipt_not_served(&p401_json));
        assert!(!is_receipt_not_served(&p408_json));
        assert!(!is_receipt_not_served(&p503));
        assert!(!is_receipt_not_served(&p429));
        assert!(!is_receipt_not_served(&p_timeout));

        // 2. 403 refusal is remembered per endpoint URL for 1 hour; skipped during the hour; retried after.
        let url_403 = "https://rc3-cache-test-403.example/";
        let ep = FakeReceiptEndpoint {
            url: url_403.into(),
            reply: std::sync::Mutex::new(Err(p403_32601)),
            calls: std::sync::atomic::AtomicU32::new(0),
        };
        assert_eq!(tx_receipt_cached(&ep, "aa").unwrap(), (TxReceipt::NotServed, true));
        assert_eq!(ep.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        clock.advance_ms(RECEIPT_UNSUPPORTED_TTL_MS - 1);
        assert_eq!(tx_receipt_cached(&ep, "aa").unwrap(), (TxReceipt::NotServed, false));
        assert_eq!(ep.calls.load(std::sync::atomic::Ordering::SeqCst), 1, "must skip RPC within 1 hour");

        clock.advance_ms(1);
        *ep.reply.lock().unwrap() = Ok(Value::Null);
        assert_eq!(tx_receipt_cached(&ep, "aa").unwrap(), (TxReceipt::Missing, true));
        assert_eq!(ep.calls.load(std::sync::atomic::Ordering::SeqCst), 2, "must ask again once 1 hour passes");
        assert!(!receipt_is_known_unsupported(url_403, clock.now_ms()), "null must never be remembered as not served");

        // 3. Non-not-served client errors (-32602, -32603, 400, 401, HTML 403) are handled like null
        //    for this poll WITHOUT being remembered; 503/429/timeout still return Err and remember nothing.
        let url_other = "https://rc3-cache-test-other.example/";
        let ep2 = FakeReceiptEndpoint {
            url: url_other.into(),
            reply: std::sync::Mutex::new(Ok(json!({ "fee": { "gas_exec": 1 } }))),
            calls: std::sync::atomic::AtomicU32::new(0),
        };
        assert_eq!(tx_receipt_cached(&ep2, "bb").unwrap(), (TxReceipt::Malformed, true));
        assert!(!receipt_is_known_unsupported(url_other, clock.now_ms()));

        for err in [p200_32602, p200_32603, p400_32602, p401_json, p403_html] {
            *ep2.reply.lock().unwrap() = Err(err);
            assert_eq!(tx_receipt_cached(&ep2, "bb").unwrap(), (TxReceipt::Missing, true));
            assert!(!receipt_is_known_unsupported(url_other, clock.now_ms()));
        }

        for outage in [p503, p429, p_timeout] {
            *ep2.reply.lock().unwrap() = Err(outage);
            assert!(tx_receipt_cached(&ep2, "bb").is_err());
            assert!(!receipt_is_known_unsupported(url_other, clock.now_ms()));
        }

        *ep2.reply.lock().unwrap() = Ok(json!({ "success": true }));
        assert_eq!(tx_receipt_cached(&ep2, "bb").unwrap(), (TxReceipt::Applied, true));
        assert!(!receipt_is_known_unsupported(url_other, clock.now_ms()));
    }

    #[test]
    fn receipt_unsupported_entry_expires_when_clock_goes_back_and_reset_clears_memo() {
        reset_receipt_unsupported();
        let t0 = 1_700_000_000_000u64;
        let clock = crate::retry::clock::FakeClock::new(t0);
        let url = "https://r45-clock-back.test/";
        remember_receipt_unsupported(url, t0);
        assert!(receipt_is_known_unsupported(url, t0));
        assert!(receipt_is_known_unsupported(url, t0 + RECEIPT_UNSUPPORTED_TTL_MS - 1));
        assert!(!receipt_is_known_unsupported(url, t0 + RECEIPT_UNSUPPORTED_TTL_MS));
        // Wall clock moves backwards past the entry's timestamp: must count as expired.
        assert!(!receipt_is_known_unsupported(url, t0 - 1));
        assert!(!receipt_is_known_unsupported(url, t0 - 60_000));

        // Via tx_receipt_cached: rewinding the clock causes getTransactionReceipt to be called again.
        struct CountingRpc {
            url: String,
            calls: std::sync::atomic::AtomicU32,
        }
        impl LezRpc for CountingRpc {
            fn describe(&self) -> String {
                self.url.clone()
            }
            fn call(&self, method: &str, _params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getTransactionReceipt");
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(json!({ "success": true }))
            }
        }
        let rpc = CountingRpc {
            url: url.into(),
            calls: std::sync::atomic::AtomicU32::new(0),
        };
        assert_eq!(tx_receipt_cached(&rpc, "aa").unwrap(), (TxReceipt::NotServed, false));
        assert_eq!(rpc.calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        clock.set_ms(t0 - 1);
        assert_eq!(tx_receipt_cached(&rpc, "aa").unwrap(), (TxReceipt::Applied, true));
        assert_eq!(rpc.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // reset_receipt_unsupported clears all remembered endpoints for the test thread.
        remember_receipt_unsupported(url, t0);
        assert!(receipt_is_known_unsupported(url, t0));
        reset_receipt_unsupported();
        assert!(!receipt_is_known_unsupported(url, t0));
    }

    #[test]
    fn transient_32601_is_never_not_served_while_501_403_200_32601_are() {
        reset_receipt_unsupported();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let body_32601 =
            r#"{"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "method not found"}}"#;

        // Every transient HTTP status carrying JSON -32601 must NOT be classified as "not served".
        for status in [502u16, 503, 504, 520, 522, 530] {
            let p = http_status_problem(
                "https://r47-transient-32601.test/",
                "getTransactionReceipt",
                status,
                None,
                body_32601,
            );
            assert!(p.is_transient(), "HTTP {status} must be transient");
            assert_eq!(p.rpc_code, Some(JSONRPC_METHOD_NOT_FOUND));
            assert!(
                !is_receipt_not_served(&p),
                "transient HTTP {status} with -32601 must never count as not served"
            );
        }

        // Regression guards: non-transient HTTP 501, 403, and 200 with -32601 MUST count as "not served".
        let p501_32601 = http_status_problem(
            "https://r47-501-32601.test/",
            "getTransactionReceipt",
            501,
            None,
            body_32601,
        );
        assert!(!p501_32601.is_transient(), "HTTP 501 must not be transient");
        assert!(is_receipt_not_served(&p501_32601), "HTTP 501 with -32601 must count as not served");

        let p403_32601 = http_status_problem(
            "https://r47-403-32601.test/",
            "getTransactionReceipt",
            403,
            None,
            body_32601,
        );
        assert!(is_receipt_not_served(&p403_32601), "HTTP 403 JSON -32601 must count as not served");

        let p200_32601 = rpc_response_result(
            "https://r47-200-32601.test/",
            "getTransactionReceipt",
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "Method not found"}}),
        )
        .unwrap_err();
        assert!(is_receipt_not_served(&p200_32601), "HTTP 200 JSON -32601 must count as not served");

        struct OneShotRpc {
            url: String,
            reply: std::sync::Mutex<Result<Value, Problem>>,
            calls: std::sync::atomic::AtomicU32,
        }
        impl LezRpc for OneShotRpc {
            fn describe(&self) -> String {
                self.url.clone()
            }
            fn call(&self, method: &str, _params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getTransactionReceipt");
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.reply.lock().unwrap().clone()
            }
        }

        // Via tx_receipt_cached: 503 and 502 with -32601 return Err (outage/transient) and are not remembered.
        for status in [503u16, 502] {
            let url = format!("https://r47-cached-{status}-32601.test/");
            let p = http_status_problem(&url, "getTransactionReceipt", status, None, body_32601);
            let rpc = OneShotRpc {
                url: url.clone(),
                reply: std::sync::Mutex::new(Err(p)),
                calls: std::sync::atomic::AtomicU32::new(0),
            };
            let err = tx_receipt_cached(&rpc, "aa").unwrap_err();
            assert!(err.is_transient(), "HTTP {status} -32601 must return transient Err");
            assert!(
                !receipt_is_known_unsupported(&url, clock.now_ms()),
                "HTTP {status} -32601 must not be remembered"
            );
            *rpc.reply.lock().unwrap() = Ok(json!({ "success": true }));
            assert_eq!(tx_receipt_cached(&rpc, "aa").unwrap(), (TxReceipt::Applied, true));
            assert_eq!(rpc.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        }

        // Via tx_receipt_cached: 501, 403, and 200 with -32601 return NotServed and ARE remembered.
        for (label, url, prob) in [
            ("501", "https://r47-cached-501-32601.test/", p501_32601),
            ("403", "https://r47-cached-403-32601.test/", p403_32601),
            ("200", "https://r47-cached-200-32601.test/", p200_32601),
        ] {
            let rpc = OneShotRpc {
                url: url.into(),
                reply: std::sync::Mutex::new(Err(prob)),
                calls: std::sync::atomic::AtomicU32::new(0),
            };
            assert_eq!(
                tx_receipt_cached(&rpc, "aa").unwrap(),
                (TxReceipt::NotServed, true),
                "{label} -32601 must return NotServed"
            );
            assert!(
                receipt_is_known_unsupported(url, clock.now_ms()),
                "{label} -32601 must be remembered"
            );
            assert_eq!(
                tx_receipt_cached(&rpc, "aa").unwrap(),
                (TxReceipt::NotServed, false),
                "{label} -32601 must skip RPC while remembered"
            );
            assert_eq!(rpc.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn r53_rpc_response_result_classifies_32008_as_reply_too_large_only() {
        let url = "https://testnet.lez.logos.co";
        let recorded = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {
                "code": -32008,
                "message": "Response is too big",
                "data": "Exceeded max limit of 10485760"
            }
        });

        let p_range = rpc_response_result(url, "getBlockRange", recorded.clone()).unwrap_err();
        assert_eq!(p_range.code, "reply_too_large", "{p_range:?}");
        assert!(p_range.is_transient(), "getBlockRange -32008 must be transient like reply_too_large_problem: {p_range:?}");
        assert_eq!(p_range.rpc_code, Some(-32008));
        assert!(p_range.json_body);

        let p_other = rpc_response_result(url, "getAccount", recorded).unwrap_err();
        assert_eq!(p_other.code, "reply_too_large", "{p_other:?}");
        assert!(!p_other.is_transient(), "other methods with -32008 must not be transient: {p_other:?}");
        assert_eq!(p_other.rpc_code, Some(-32008));
        assert!(p_other.json_body);

        let range_limit = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {
                "code": -32602,
                "message": "Range is too large: max length is 1024"
            }
        });
        let p_refused = rpc_response_result(url, "getBlockRange", range_limit).unwrap_err();
        assert_eq!(p_refused.code, "refused", "{p_refused:?}");
        assert!(!p_refused.is_transient());
        assert_eq!(p_refused.rpc_code, Some(-32602));
        assert!(p_refused.json_body);
    }

    #[test]
    fn r53_scan_blocks_halves_down_to_one_on_32008_and_fails_plainly_on_single_oversized_block() {
        struct ByteLimitedScanRpc {
            max_bytes: usize,
            blocks: std::collections::HashMap<u64, Vec<u8>>,
            default_bytes: Vec<u8>,
            calls: std::sync::Mutex<Vec<(u64, u64)>>,
        }
        impl LezRpc for ByteLimitedScanRpc {
            fn describe(&self) -> String { "https://testnet.lez.logos.co".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                self.calls.lock().unwrap().push((a, b));
                let mut total = 0usize;
                let mut out = Vec::new();
                for h in a..=b {
                    let bytes = self.blocks.get(&h).unwrap_or(&self.default_bytes);
                    total += bytes.len();
                    if total > self.max_bytes {
                        let v = json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "error": {
                                "code": -32008,
                                "message": "Response is too big",
                                "data": format!("Exceeded max limit of {}", self.max_bytes)
                            }
                        });
                        return rpc_response_result(&self.describe(), method, v);
                    }
                    out.push(Value::from(bytes.iter().map(|&x| json!(x)).collect::<Vec<_>>()));
                }
                Ok(Value::from(out))
            }
        }

        // One huge block (995 B, limit 1000 B) between small blocks (10 B each):
        // ONLY [150, 150] fits; every larger range covering 150 returns -32008.
        let needle = [0x42u8; 32];
        let mut blocks = std::collections::HashMap::new();
        blocks.insert(150, vec![0x11u8; 995]);
        let mut hit_block = vec![0u8; 4];
        hit_block.extend_from_slice(&needle);
        blocks.insert(215, hit_block);

        // 1. Absent needle: scans every block 101..=220 cleanly to tip in bounded calls.
        crate::wallet::stand_in::reset();
        let rpc = ByteLimitedScanRpc {
            max_bytes: 1_000,
            blocks: blocks.clone(),
            default_bytes: vec![0x01u8; 10],
            calls: Default::default(),
        };
        let dir1 = std::env::temp_dir().join(format!("lez-r53-scan-full-{}", std::process::id()));
        let absent = [0x99u8; 32];
        let res = scan_blocks(&rpc, &dir1, &absent, 101, 220, MAX_RANGE);
        assert_eq!(res.found, None);
        assert_eq!(res.last, 220, "must scan every block to tip: {res:?}");
        assert_eq!(res.problem, None, "no error on -32008 with readable huge block: {res:?}");
        let calls = rpc.calls.lock().unwrap().clone();
        assert!(calls.contains(&(150, 150)), "must halve all the way down to single block 150: {calls:?}");
        assert!(calls.len() <= 40, "expected bounded calls (<= 40), got {}: {calls:?}", calls.len());
        assert!(crate::wallet::stand_in::slept().is_empty());

        // 2. Present needle after the huge block: finds block 215 cleanly.
        crate::wallet::stand_in::reset();
        let rpc2 = ByteLimitedScanRpc {
            max_bytes: 1_000,
            blocks,
            default_bytes: vec![0x01u8; 10],
            calls: Default::default(),
        };
        let dir2 = std::env::temp_dir().join(format!("lez-r53-scan-find-{}", std::process::id()));
        let res2 = scan_blocks(&rpc2, &dir2, &needle, 101, 220, MAX_RANGE);
        assert_eq!(res2.found, Some(215), "{res2:?}");
        assert_eq!(res2.last, 215);
        assert_eq!(res2.problem, None);

        // 3. Single block exceeding the byte limit: fails plainly naming the block number.
        crate::wallet::stand_in::reset();
        let mut too_big_blocks = std::collections::HashMap::new();
        too_big_blocks.insert(150, vec![0x22u8; 1_050]);
        let rpc3 = ByteLimitedScanRpc {
            max_bytes: 1_000,
            blocks: too_big_blocks,
            default_bytes: vec![0x01u8; 10],
            calls: Default::default(),
        };
        let dir3 = std::env::temp_dir().join(format!("lez-r53-scan-single-big-{}", std::process::id()));
        let res3 = scan_blocks(&rpc3, &dir3, &absent, 148, 152, MAX_RANGE);
        assert_eq!(res3.last, 149, "blocks before 150 must still be read: {res3:?}");
        let p = res3.problem.expect("single oversized block must fail");
        assert_eq!(p.code, "reply_too_large", "{p:?}");
        assert!(p.message.contains("150"), "error must name block 150: {}", p.message);
        assert!(!crate::retry::has_raw_error_details(&p.message), "error must be plain: {}", p.message);
    }
}
