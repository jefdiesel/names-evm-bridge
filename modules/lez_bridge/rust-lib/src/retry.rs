// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared retry backoff and plain user-facing network outage text (RFP-022 R6).
//!
//! Polling and scanning components use this module so that:
//! - retries against a failing RPC back off (at least 2 s apart, growing, capped at 60 s),
//! - user-facing notes name which network is not answering and that the app will keep trying,
//!   without leaking raw URLs, HTTP status codes, JSON/serde errors, or transport details.

use crate::lez::Problem;
use std::collections::HashMap;
use std::sync::Mutex;

/// Growing, capped backoff intervals (seconds) for polling retries against a failing RPC.
pub const BACKOFF_S: [u64; 6] = [2, 5, 10, 20, 30, 60];
/// Minimum backoff delay in seconds.
pub const MIN_BACKOFF_S: u64 = BACKOFF_S[0];
/// Maximum (capped) backoff delay in seconds.
pub const MAX_BACKOFF_S: u64 = BACKOFF_S[BACKOFF_S.len() - 1];

/// Plain network names shown to the user during an RPC outage.
pub const LEZ_NETWORK: &str = "Logos";
pub const ETH_NETWORK: &str = "Ethereum";
pub const PAYOUT_SERVICE: &str = "The payout service";
pub const ETH_MODULE_NETWORK: &str = "Ethereum (via the Logos Ethereum module)";

/// Computes the backoff wait in milliseconds for 1-indexed failure `attempt` (`1, 2, 3, ...`),
/// growing along [`BACKOFF_S`] (`2s -> 5s -> 10s -> 20s -> 30s -> 60s`) and honoring any larger
/// server-supplied `Retry-After` clamped to `1..=60` s.
pub fn backoff_ms(attempt: u32, retry_after_s: Option<u64>) -> u64 {
    let idx = attempt.saturating_sub(1).min((BACKOFF_S.len() - 1) as u32) as usize;
    let base_s = BACKOFF_S[idx];
    let wait_s = match retry_after_s {
        Some(s) => s.clamp(1, MAX_BACKOFF_S).max(base_s),
        None => base_s,
    };
    wait_s.saturating_mul(1_000)
}

/// Plain status text naming which network is not answering and that the app will keep trying,
/// with no raw URL, HTTP status code, or parser error.
pub fn plain_outage_note(network: &str, wait_s: Option<u64>) -> String {
    match wait_s {
        Some(s) => format!(
            "{network} is not answering right now; the app will keep trying (next check in {} s).",
            s.max(1)
        ),
        None => format!("{network} is not answering right now; the app will keep trying."),
    }
}

/// Plain note for a relayed claim job during a LEZ/relay outage (never leaks raw error text).
pub fn plain_relayed_outage_note(wait_s: u64) -> String {
    format!(
        "Logos is not answering right now; the app will keep trying. Asking again in {} s (the same signed claim; nothing new to approve). You can wait for the relay, or claim self-paid from an account that holds LEZ for the fee using your claim file with the CLI (the deposit can only be claimed once).",
        wait_s.max(1)
    )
}

/// Plain note for a relayed claim job after an ambiguous relay post (timeout, 5xx, garbage, or
/// restart mid-post): waits for LEZ blocks/nonce to confirm whether the earlier send landed.
pub fn plain_relayed_ambiguous_wait_note(wait_s: u64) -> String {
    format!(
        "The bridge's relay didn't confirm the claim; waiting for Logos to show whether it landed before trying again (next check in {} s).",
        wait_s.max(1)
    )
}

/// Plain failure text when a relayed claim job (always `Public/`) reaches its ambiguous round cap
/// and the final patience check shows the nullifier unspent and no nonce moved: ends the job so
/// the person can retry or claim self-paid instead of staying stuck running.
pub fn plain_relayed_ambiguous_capped_fail() -> String {
    "The bridge's relay did not confirm this claim after several tries, and it has not appeared on Logos. You can check the claim again to retry, or claim self-paid from an account that holds LEZ for the fee (using your claim file with the CLI).".to_owned()
}

/// Plain note for a relayed claim job (always `Public/`) once ambiguous re-posts hit watch-only
/// mode (relayer reported "already relayed"): stops posting and keeps watching LEZ in case the
/// send lands.
pub fn plain_relayed_ambiguous_capped_note(wait_s: u64) -> String {
    format!(
        "The bridge's relay did not confirm this claim after several tries, so this app stopped re-posting and is still watching Logos in case an earlier send lands (next check in {} s). If it does not land, you can claim self-paid from an account that holds LEZ for the fee (using your claim file with the CLI).",
        wait_s.max(1)
    )
}

/// Plain note for a send-back burn after an ambiguous relay post: waits for LEZ blocks/nonce
/// to confirm whether the earlier send landed before trying again.
pub fn plain_burn_ambiguous_wait_note(wait_s: Option<u64>) -> String {
    match wait_s {
        Some(s) => format!(
            "The bridge's relay didn't confirm the burn; waiting for Logos to show whether it landed before trying again (next check in {} s).",
            s.max(1)
        ),
        None => "The bridge's relay didn't confirm the burn; waiting for Logos to show whether it landed before trying again.".to_owned(),
    }
}

/// Plain note for a send-back burn once ambiguous re-posts hit their cap: stops posting, keeps
/// watching LEZ in case an earlier send lands, and tells the person to try again later.
pub fn plain_burn_ambiguous_capped_note(wait_s: Option<u64>) -> String {
    match wait_s {
        Some(s) => format!(
            "The bridge's relay did not confirm this burn after several tries, so this app stopped re-posting and is still watching Logos in case an earlier send lands (next check in {} s). Try again later.",
            s.max(1)
        ),
        None => "The bridge's relay did not confirm this burn after several tries, so this app stopped re-posting and is still watching Logos in case an earlier send lands. Try again later.".to_owned(),
    }
}

/// Plain user-facing text for a non-outage LEZ [`Problem`] (such as an HTTP 4xx client answer
/// or a JSON-RPC refusal), stripping raw URLs and HTTP status codes while preserving plain
/// domain messages like `out_of_range`, `block_too_large`, or `no_relay`.
pub fn plain_lez_problem(p: &Problem) -> String {
    if p.code == "refused" || p.http_status.is_some_and(|c| (400..500).contains(&c)) {
        return "The Logos endpoint refused the request.".to_owned();
    }
    if is_lez_outage(p) || p.http_status.is_some() {
        return plain_outage_note(LEZ_NETWORK, p.retry_after);
    }
    p.message.clone()
}

/// Whether a LEZ [`Problem`] is a network/endpoint outage or unreadable reply (timeout, 429,
/// 5xx including 500/502/503/504/520..=530, garbage/non-JSON, short reply, relay busy/unavailable)
/// as opposed to a permanent client-side refusal (HTTP 4xx, JSON-RPC refusal, or out-of-range height).
/// Classified strictly by typed flags and codes, not by message text.
pub fn is_lez_outage(p: &Problem) -> bool {
    if p.is_transient() || p.unreadable_reply {
        return true;
    }
    if matches!(p.code, "rate_limited" | "relay_busy" | "relay_unavailable" | "reply_too_large") {
        return true;
    }
    if let Some(status) = p.http_status {
        return status >= 500;
    }
    p.code == "unreachable"
}

/// Narrower outage check for LEZ block-scan retries (`lez_blocks.rs`): true for transient transport
/// failures (timeout/502/503/504/520..530), HTTP 5xx (including 500), and non-JSON/garbage HTTP
/// bodies — while leaving explicit 4xx, out-of-range heights, JSON-RPC refusals, and synthetic
/// test errors fatal. Classified strictly by typed flags and codes, not by message text.
pub fn is_lez_retryable_outage(p: &Problem) -> bool {
    if p.is_transient() || p.unreadable_reply {
        return true;
    }
    if let Some(status) = p.http_status {
        return status >= 500;
    }
    false
}

/// Whether an Ethereum error string represents a transient RPC/network outage, rate limit, 5xx,
/// garbage reply, or Logos Ethereum module outage (not a contract revert, permanent pruned-RPC
/// configuration guidance like "choose another Ethereum RPC in Settings", or a permanent on-chain
/// state such as an uninitialised light client).
pub fn is_eth_outage(err: &str) -> bool {
    if crate::vault::is_transient_rpc_error(err) || crate::eth::is_eth_module_setup_error(err) {
        return true;
    }
    let s = err.to_ascii_lowercase();
    [
        "isn't json",
        "unexpected non-json",
        "unexpected reply",
        "without a list",
        "non-hex",
        "short abi answer",
        "returned null",
        "has no latest block",
        "has no finalized block",
        "has no safe block",
        "pruned",
        "missing trie node",
        "failed on eth_",
        "a log without",
        "a stateupdated log",
    ]
    .iter()
    .any(|k| s.contains(k))
}

/// Per-key growing backoff tracker (in-memory, never persisted).
#[derive(Clone, Debug, Default)]
pub struct BackoffState {
    pub failures: u32,
    pub next_try_ms: u64,
    pub network: String,
    pub last_wait_s: u64,
}

impl BackoffState {
    pub fn record_failure(&mut self, now_ms: u64, network: &str, retry_after_s: Option<u64>) -> u64 {
        self.failures = self.failures.saturating_add(1);
        let wait_ms = backoff_ms(self.failures, retry_after_s);
        self.next_try_ms = now_ms.saturating_add(wait_ms);
        self.network = network.to_owned();
        self.last_wait_s = (wait_ms / 1_000).max(1);
        wait_ms
    }

    pub fn remaining_s(&self, now_ms: u64) -> Option<u64> {
        if self.next_try_ms > now_ms {
            let rem_ms = self.next_try_ms - now_ms;
            Some(rem_ms.div_ceil(1_000).max(1))
        } else {
            None
        }
    }
}

/// Thread-safe map of per-key backoff states held on `relayed::State`.
#[derive(Default)]
pub struct BackoffMap {
    entries: Mutex<HashMap<String, BackoffState>>,
}

impl BackoffMap {
    /// If `key` is currently backed off at `now_ms`, returns `Some((network, remaining_s))`.
    pub fn active(&self, key: &str, now_ms: u64) -> Option<(String, u64)> {
        let g = self.entries.lock().ok()?;
        let st = g.get(key)?;
        let rem = st.remaining_s(now_ms)?;
        Some((st.network.clone(), rem))
    }

    /// Records a failure for `key` at `now_ms` and returns `(attempt_count, wait_s)`.
    pub fn record_failure(&self, key: &str, now_ms: u64, network: &str, retry_after_s: Option<u64>) -> (u32, u64) {
        if let Ok(mut g) = self.entries.lock() {
            let st = g.entry(key.to_owned()).or_default();
            let wait_ms = st.record_failure(now_ms, network, retry_after_s);
            return (st.failures, (wait_ms / 1_000).max(1));
        }
        (1, MIN_BACKOFF_S)
    }

    /// Clears backoff for `key` after a successful read.
    pub fn reset(&self, key: &str) {
        if let Ok(mut g) = self.entries.lock() {
            g.remove(key);
        }
    }

    /// Clears every entry whose key starts with `prefix` (e.g. on Ethereum source change).
    pub fn clear_prefix(&self, prefix: &str) {
        if let Ok(mut g) = self.entries.lock() {
            g.retain(|k, _| !k.starts_with(prefix));
        }
    }

    /// Clears all backoff entries.
    pub fn clear_all(&self) {
        if let Ok(mut g) = self.entries.lock() {
            g.clear();
        }
    }
}

/// Clock for retry backoff: wall-clock `util::now_ms()` in production, and an optional
/// thread-local fake clock in unit tests so multi-minute outages and growing backoff run fast and
/// deterministically.
pub mod clock {
    #[cfg(not(test))]
    pub fn now_ms() -> u64 {
        crate::util::now_ms()
    }

    #[cfg(test)]
    mod test_impl {
        use std::cell::Cell;

        thread_local! {
            static FAKE_NOW: Cell<Option<u64>> = const { Cell::new(None) };
        }

        pub fn now_ms() -> u64 {
            FAKE_NOW.with(|c| c.get()).unwrap_or_else(crate::util::now_ms)
        }

        /// Advances the current thread's [`FakeClock`] by `delta_ms` when one is installed.
        pub fn advance_ms(delta_ms: u64) -> Option<u64> {
            FAKE_NOW.with(|c| {
                let cur = c.get()?;
                let next = cur.saturating_add(delta_ms);
                c.set(Some(next));
                Some(next)
            })
        }

        /// RAII guard installing a deterministic clock for the current test thread.
        pub struct FakeClock {
            prev: Option<u64>,
        }

        impl FakeClock {
            pub fn new(start_ms: u64) -> Self {
                let prev = FAKE_NOW.with(|c| c.replace(Some(start_ms)));
                FakeClock { prev }
            }

            pub fn now_ms(&self) -> u64 {
                now_ms()
            }

            pub fn advance_ms(&self, delta_ms: u64) -> u64 {
                FAKE_NOW.with(|c| {
                    let next = c.get().unwrap_or(0).saturating_add(delta_ms);
                    c.set(Some(next));
                    next
                })
            }

            pub fn advance_s(&self, delta_s: u64) -> u64 {
                self.advance_ms(delta_s.saturating_mul(1_000))
            }

            pub fn set_ms(&self, ms: u64) {
                FAKE_NOW.with(|c| c.set(Some(ms)));
            }
        }

        impl Drop for FakeClock {
            fn drop(&mut self) {
                FAKE_NOW.with(|c| c.set(self.prev));
            }
        }
    }

    #[cfg(test)]
    pub use test_impl::{advance_ms, now_ms, FakeClock};
}

/// Test helper: checks that a user-facing outage message contains no raw error details
/// (URLs, HTTP status codes, JSON/serde errors, Rust/transport internals, HTML).
#[cfg(test)]
pub fn has_raw_error_details(text: &str) -> bool {
    let s = text.to_ascii_lowercase();
    [
        "http://",
        "https://",
        "status code ",
        "http 4",
        "http 5",
        "answered http",
        "serde",
        "ureq",
        "expected value",
        "eof while parsing",
        "jsonrpc",
        "<html",
        "invalid type",
        "rpc error -",
        "bad gateway",
        "internal server error",
        "missing trie node",
        "connection refused",
        "broken pipe",
    ]
    .iter()
    .any(|needle| s.contains(needle))
}
